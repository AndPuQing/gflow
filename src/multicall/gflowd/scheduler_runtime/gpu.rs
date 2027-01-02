use super::super::events::{EventBus, SchedulerEvent};
use super::*;
use gflow::core::gpu::GpuSlotReason;
use gflow::core::gpu_allocation::GpuLink;
use gflow::core::job::scheduling::Decision;
use nvml_wrapper::enum_wrappers::device::{P2pCapabilitiesIndex, P2pStatus, TopologyLevel};

/// Use the same handles for the UUID inventory and the topology snapshot.
pub(super) fn discover_gpus(
    nvml: &Nvml,
    strategy: GpuAllocationStrategy,
) -> (HashMap<GpuUuid, GPUSlot>, GpuTopology) {
    let mut slots = HashMap::new();
    let count = nvml.device_count().unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not enumerate GPUs");
        0
    });
    let devices: Vec<_> = (0..count)
        .map(|index| {
            let device = nvml.device_by_index(index).and_then(|d| Ok((d.uuid()?, d)));
            let (uuid, device) = device
                .inspect_err(|error| {
                    tracing::warn!(index, %error, "Skipping unavailable GPU");
                })
                .ok()?;
            slots.insert(
                uuid,
                GPUSlot {
                    index,
                    available: true,
                    total_memory_mb: device.memory_info().ok().map(|mi| mi.total / (1024 * 1024)),
                    reason: None,
                },
            );
            Some(device)
        })
        .collect();
    if strategy != GpuAllocationStrategy::Topology || slots.len() < 2 {
        return (slots, GpuTopology::default());
    }

    let topology = GpuTopology::discover(devices.len(), |i, j| {
        let (Some(a), Some(b)) = (&devices[i], &devices[j]) else {
            return GpuLink::Unknown;
        };
        // Common ancestry describes the PCI path, even for NVLink peers.
        if matches!(
            a.p2p_status(b, P2pCapabilitiesIndex::NvLink),
            Ok(P2pStatus::Ok)
        ) && matches!(
            b.p2p_status(a, P2pCapabilitiesIndex::NvLink),
            Ok(P2pStatus::Ok)
        ) {
            return GpuLink::NvLink;
        }
        #[cfg(target_os = "linux")]
        let level = nvml
            .topology_common_ancestor(a, b)
            .inspect_err(|error| {
                tracing::debug!(i, j, %error, "GPU topology unavailable for pair");
            })
            .ok();
        #[cfg(not(target_os = "linux"))]
        let level = None;
        match level {
            Some(TopologyLevel::Internal) => GpuLink::Internal,
            Some(TopologyLevel::Single) => GpuLink::SingleSwitch,
            Some(TopologyLevel::Multiple) => GpuLink::MultipleSwitches,
            Some(TopologyLevel::HostBridge) => GpuLink::HostBridge,
            Some(TopologyLevel::Node) => GpuLink::Node,
            Some(TopologyLevel::System) => GpuLink::System,
            None => GpuLink::Unknown,
        }
    });
    (slots, topology)
}

/// Compute PIDs NVML reports on one GPU, or why the query failed.
pub(super) type GpuProcessObservation = (GpuUuid, Result<Vec<u32>, String>);

pub(super) type GpuAdmissionObservations = HashMap<u32, GpuSlotReason>;

pub(super) struct GpuSample {
    pub utilization: u32,
    pub memory_used: u64,
    pub memory_total: u64,
}

#[cfg(test)]
pub(super) type FakeGpuSampler = Arc<dyn Fn(u32) -> Result<GpuSample> + Send + Sync>;

impl GpuSample {
    fn check(&self, limits: GpuAdmissionConfig) -> Result<(), GpuSlotReason> {
        if self.memory_total == 0 {
            return Err(GpuSlotReason::SampleFailed("zero total memory".into()));
        }
        if self.utilization >= limits.max_utilization_percent
            || u128::from(self.memory_used) * 100
                >= u128::from(self.memory_total) * u128::from(limits.max_memory_used_percent)
        {
            return Err(GpuSlotReason::Threshold(format!(
                "utilization {}% (limit {}%), memory {}/{} bytes (limit {}%)",
                self.utilization,
                limits.max_utilization_percent,
                self.memory_used,
                self.memory_total,
                limits.max_memory_used_percent,
            )));
        }
        Ok(())
    }
}

fn sample_gpu_from_nvml(nvml: &Nvml, index: u32) -> Result<GpuSample> {
    let device = nvml.device_by_index(index)?;
    let utilization = device.utilization_rates()?.gpu;
    let memory = device.memory_info()?;
    Ok(GpuSample {
        utilization,
        memory_used: memory.used,
        memory_total: memory.total,
    })
}

fn gpu_reason_to_decision(reason: &GpuSlotReason) -> Decision {
    match reason {
        GpuSlotReason::Threshold(_) => Decision::GpuThreshold,
        _ => Decision::GpuStateUnknown,
    }
}

#[derive(Clone)]
pub(super) struct GpuProcessPlan {
    nvml: Option<Arc<Nvml>>,
    slots: Vec<(GpuUuid, u32)>,
    #[cfg(test)]
    fake: Option<HashMap<GpuUuid, Vec<u32>>>,
}

impl GpuProcessPlan {
    pub(super) fn sample(self) -> Vec<GpuProcessObservation> {
        #[cfg(test)]
        if let Some(fake) = self.fake {
            return fake
                .iter()
                .map(|(uuid, pids)| (uuid.clone(), Ok(pids.clone())))
                .collect();
        }
        let Some(nvml) = self.nvml else {
            return Vec::new();
        };
        self.slots
            .into_iter()
            .map(|(uuid, index)| {
                let outcome = {
                    let device = nvml.device_by_index(index);
                    match device {
                        Ok(device) => (|| -> Result<Vec<u32>> {
                            anyhow::ensure!(device.uuid()? == uuid, "GPU identity changed");
                            Ok(device
                                .running_compute_processes()?
                                .into_iter()
                                .map(|process| process.pid)
                                .collect())
                        })(),
                        Err(error) => Err(error.into()),
                    }
                };
                (uuid, outcome.map_err(|error| error.to_string()))
            })
            .collect()
    }
}

#[derive(Clone)]
pub(super) struct GpuTargetProcessPlan {
    nvml: Option<Arc<Nvml>>,
    gpu_index: u32,
    uuid: GpuUuid,
    #[cfg(test)]
    fake: Option<HashMap<GpuUuid, Vec<u32>>>,
}

impl GpuTargetProcessPlan {
    fn sample(self) -> Result<Vec<u32>> {
        #[cfg(test)]
        if let Some(fake) = self.fake {
            return Ok(fake.get(&self.uuid).cloned().unwrap_or_default());
        }
        let nvml = self
            .nvml
            .context("NVML is unavailable; GPU process inspection is not supported")?;
        let device = nvml
            .device_by_index(self.gpu_index)
            .with_context(|| format!("Failed to inspect GPU {}", self.gpu_index))?;
        anyhow::ensure!(device.uuid()? == self.uuid, "GPU identity changed");
        let mut pids = device
            .running_compute_processes()
            .with_context(|| {
                format!(
                    "Failed to inspect running processes on GPU {}",
                    self.gpu_index
                )
            })?
            .into_iter()
            .map(|process| process.pid)
            .collect::<Vec<_>>();
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }
}

#[derive(Clone)]
pub(super) struct GpuAdmissionPlan {
    nvml: Option<Arc<Nvml>>,
    limits: Option<GpuAdmissionConfig>,
    indices: Vec<u32>,
    #[cfg(test)]
    fake_sample: Option<FakeGpuSampler>,
}

impl GpuAdmissionPlan {
    fn sample(&self, index: u32) -> Result<GpuSample> {
        #[cfg(test)]
        if let Some(sample) = &self.fake_sample {
            return sample(index);
        }
        let nvml = self.nvml.as_ref().context("NVML is unavailable")?;
        sample_gpu_from_nvml(nvml, index)
    }

    fn check_one(&self, index: u32, limits: GpuAdmissionConfig) -> Result<(), GpuSlotReason> {
        self.sample(index)
            .map_err(|error| GpuSlotReason::SampleFailed(error.to_string()))?
            .check(limits)
    }

    pub(super) fn check_job(self, job_id: u32) -> Result<(), Decision> {
        let Some(limits) = self.limits else {
            return Ok(());
        };
        for &index in &self.indices {
            if let Err(reason) = self.check_one(index, limits) {
                tracing::info!(job_id, gpu = index, %reason, "GPU admission deferred launch");
                return Err(gpu_reason_to_decision(&reason));
            }
        }
        Ok(())
    }

    pub(super) fn sample_failures(self) -> GpuAdmissionObservations {
        let Some(limits) = self.limits else {
            return HashMap::new();
        };
        self.indices
            .iter()
            .filter_map(|&index| {
                self.check_one(index, limits)
                    .err()
                    .map(|reason| (index, reason))
            })
            .collect()
    }
}

#[derive(Clone)]
pub(super) struct GpuObservationPlan {
    pub(super) seq: u64,
    processes: GpuProcessPlan,
    admission: GpuAdmissionPlan,
}

#[derive(Clone)]
pub(crate) struct GpuObservations {
    pub(super) seq: u64,
    pub(super) processes: Vec<GpuProcessObservation>,
    pub(super) admission: GpuAdmissionObservations,
}

impl GpuObservationPlan {
    pub(super) fn sample(self) -> GpuObservations {
        let GpuObservationPlan {
            seq,
            processes,
            admission,
        } = self;
        GpuObservations {
            seq,
            processes: processes.sample(),
            admission: admission.sample_failures(),
        }
    }
}

pub(super) async fn sample_observation_plan(plan: GpuObservationPlan) -> Option<GpuObservations> {
    match tokio::task::spawn_blocking(move || plan.sample()).await {
        Ok(observations) => Some(observations),
        Err(error) => {
            tracing::error!(%error, "GPU observation task failed");
            None
        }
    }
}

pub(super) async fn sample_admission_plan(
    plan: GpuAdmissionPlan,
    job_id: u32,
) -> Option<Result<(), Decision>> {
    match tokio::task::spawn_blocking(move || plan.check_job(job_id)).await {
        Ok(result) => Some(result),
        Err(error) => {
            tracing::error!(job_id, %error, "GPU admission task failed");
            None
        }
    }
}

impl SchedulerRuntime {
    pub(super) fn gpu_observation_plan(&self, include_admission: bool) -> GpuObservationPlan {
        let seq = self
            .gpu_sample_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let slots = self
            .scheduler
            .gpu_slots()
            .iter()
            .map(|(uuid, slot)| (uuid.clone(), slot.index))
            .collect::<Vec<_>>();
        let indices = slots.iter().map(|(_, index)| *index).collect::<Vec<_>>();
        GpuObservationPlan {
            seq,
            processes: GpuProcessPlan {
                nvml: self.nvml.clone(),
                slots,
                #[cfg(test)]
                fake: self.fake_gpu_processes.clone(),
            },
            admission: GpuAdmissionPlan {
                nvml: self.nvml.clone(),
                limits: include_admission.then_some(self.gpu_admission).flatten(),
                indices: if include_admission {
                    indices
                } else {
                    Vec::new()
                },
                #[cfg(test)]
                fake_sample: self.fake_gpu_sample.clone(),
            },
        }
    }

    pub(super) fn gpu_admission_plan_for_job(&self, job: &Job) -> GpuAdmissionPlan {
        GpuAdmissionPlan {
            nvml: self.nvml.clone(),
            limits: self.gpu_admission,
            indices: job
                .gpu_ids
                .clone()
                .map(|ids| ids.to_vec())
                .unwrap_or_default(),
            #[cfg(test)]
            fake_sample: self.fake_gpu_sample.clone(),
        }
    }

    fn gpu_target_process_plan(&self, gpu_index: u32) -> Result<GpuTargetProcessPlan> {
        if !self.scheduler.has_gpu_index(gpu_index) {
            anyhow::bail!(
                "Invalid GPU index {} (scheduler does not manage that GPU)",
                gpu_index
            );
        }
        let uuid = self
            .scheduler
            .gpu_slots()
            .iter()
            .find(|(_, slot)| slot.index == gpu_index)
            .map(|(uuid, _)| uuid.clone())
            .context("Missing GPU slot")?;
        Ok(GpuTargetProcessPlan {
            nvml: self.nvml.clone(),
            gpu_index,
            uuid,
            #[cfg(test)]
            fake: self.fake_gpu_processes.clone(),
        })
    }

    pub(in crate::multicall::gflowd) fn set_gpu_admission(
        &mut self,
        limits: Option<GpuAdmissionConfig>,
    ) {
        self.gpu_admission = limits;
    }

    fn gpu_sample(&self, index: u32) -> Result<GpuSample> {
        #[cfg(test)]
        if let Some(sample) = &self.fake_gpu_sample {
            return sample(index);
        }

        let nvml = self.nvml.as_ref().context("NVML is unavailable")?;
        sample_gpu_from_nvml(nvml, index)
    }

    fn check_gpu_admission(
        &self,
        index: u32,
        limits: GpuAdmissionConfig,
    ) -> Result<(), GpuSlotReason> {
        self.gpu_sample(index)
            .map_err(|error| GpuSlotReason::SampleFailed(error.to_string()))?
            .check(limits)
    }

    pub(super) fn observe_gpu_admission(&self) -> GpuAdmissionObservations {
        let Some(limits) = self.gpu_admission else {
            return HashMap::new();
        };
        self.scheduler
            .gpu_slots()
            .values()
            .filter_map(|slot| {
                self.check_gpu_admission(slot.index, limits)
                    .err()
                    .map(|reason| (slot.index, reason))
            })
            .collect()
    }

    /// Snapshot the compute processes NVML reports on each managed GPU.
    ///
    /// Always return a result for each discovered device. A failed lookup
    /// must invalidate a previously idle sample, including in personal mode.
    pub(super) fn observe_gpu_processes(&self) -> Vec<GpuProcessObservation> {
        #[cfg(test)]
        if let Some(fake) = &self.fake_gpu_processes {
            return fake
                .iter()
                .map(|(uuid, pids)| (uuid.clone(), Ok(pids.clone())))
                .collect();
        }

        let Some(nvml) = &self.nvml else {
            return Vec::new();
        };
        self.scheduler
            .gpu_slots()
            .iter()
            .map(|(uuid, slot)| {
                let sample = || -> Result<Vec<u32>> {
                    let device = nvml.device_by_index(slot.index)?;
                    anyhow::ensure!(device.uuid()? == *uuid, "GPU identity changed");
                    Ok(device
                        .running_compute_processes()?
                        .into_iter()
                        .map(|proc| proc.pid)
                        .collect())
                };
                (uuid.clone(), sample().map_err(|error| error.to_string()))
            })
            .collect()
    }

    /// Check a job's allocated GPUs against an already-applied admission sample.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn check_job_gpu_admission_observed(
        &self,
        job: &Job,
        admission_failures: &GpuAdmissionObservations,
    ) -> Result<(), Decision> {
        if self.gpu_admission.is_some() {
            if let Some(indices) = &job.gpu_ids {
                for &index in indices {
                    if let Some(reason) = admission_failures.get(&index) {
                        tracing::info!(job_id = job.id, gpu = index, %reason, "GPU admission deferred launch");
                        return Err(gpu_reason_to_decision(reason));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply_gpu_observations_sampled(
        &mut self,
        observations: &GpuObservations,
    ) -> HashMap<u32, bool> {
        if observations.seq <= self.last_applied_gpu_sample {
            return HashMap::new();
        }
        self.last_applied_gpu_sample = observations.seq;
        self.last_gpu_observations = Some(observations.clone());
        self.apply_gpu_observations(&observations.processes, &observations.admission)
    }

    /// Re-project GPU slot availability using the newest applied NVML sample.
    pub(super) fn reconcile_gpu_slots(&mut self) -> HashMap<u32, bool> {
        let Some(observations) = self.last_gpu_observations.clone() else {
            return HashMap::new();
        };
        self.apply_gpu_observations(&observations.processes, &observations.admission)
    }

    pub(super) fn apply_gpu_observations(
        &mut self,
        observations: &[GpuProcessObservation],
        admission_failures: &GpuAdmissionObservations,
    ) -> HashMap<u32, bool> {
        let shared = self.is_shared();
        let mut changes = HashMap::new();
        if shared {
            // Missing samples and failed queries must never make a GPU
            // available. The existing occupancy logic then applies leases.
            let observed = observations
                .iter()
                .map(|(uuid, _)| uuid)
                .collect::<HashSet<_>>();
            for (uuid, slot) in self.scheduler.gpu_slots_mut() {
                if !observed.contains(uuid) {
                    if slot.available
                        || !matches!(slot.reason, Some(GpuSlotReason::ProcessQueryFailed))
                    {
                        changes.insert(slot.index, false);
                    }
                    slot.available = false;
                    slot.reason = Some(GpuSlotReason::ProcessQueryFailed);
                }
            }
        }
        if observations.is_empty() && admission_failures.is_empty() {
            return changes;
        }

        let mut running_shared_gpu_indices = HashSet::new();
        let mut running_exclusive_gpu_indices = HashSet::new();

        for &id in self.job_ids_by_state(JobState::Running).unwrap_or_default() {
            let Some(rt) = self.scheduler.get_job_runtime(id) else {
                continue;
            };
            let Some(gpu_ids) = rt.gpu_ids.as_ref() else {
                continue;
            };

            #[cfg(target_os = "linux")]
            if shared && self.uncertain_grant(rt.id) {
                running_exclusive_gpu_indices.extend(gpu_ids.iter().copied());
                continue;
            }
            match rt.gpu_sharing_mode {
                GpuSharingMode::Shared => {
                    for &gpu in gpu_ids {
                        running_shared_gpu_indices.insert(gpu);
                    }
                }
                GpuSharingMode::Exclusive => {
                    for &gpu in gpu_ids {
                        running_exclusive_gpu_indices.insert(gpu);
                    }
                }
            }
        }

        let ignored_snapshot = self.ignored_gpu_processes.clone();
        let mut active_ignored = ignored_snapshot.clone();
        for (uuid, processes) in observations {
            let Some(slot) = self.scheduler.gpu_slots_mut().get_mut(uuid) else {
                continue;
            };

            let was_available = slot.available;
            let previous_blocker = slot.reason.as_ref().map(std::mem::discriminant);
            let occupied_by_exclusive = running_exclusive_gpu_indices.contains(&slot.index);
            let occupied_by_shared = running_shared_gpu_indices.contains(&slot.index);
            let slot_index = slot.index;

            match processes {
                Ok(processes) => {
                    let mut unmanaged_pids = processes.clone();
                    unmanaged_pids.sort_unstable();
                    unmanaged_pids.dedup();

                    let ignored_pids: Vec<u32> = unmanaged_pids
                        .iter()
                        .copied()
                        .filter(|pid| {
                            ignored_snapshot.contains(&IgnoredGpuProcess {
                                gpu_index: slot_index,
                                pid: *pid,
                            })
                        })
                        .collect();

                    active_ignored.retain(|entry| entry.gpu_index != slot_index);
                    for pid in &ignored_pids {
                        active_ignored.insert(IgnoredGpuProcess {
                            gpu_index: slot_index,
                            pid: *pid,
                        });
                    }

                    unmanaged_pids.retain(|pid| {
                        !ignored_snapshot.contains(&IgnoredGpuProcess {
                            gpu_index: slot_index,
                            pid: *pid,
                        })
                    });
                    let is_free_in_nvml = unmanaged_pids.is_empty();
                    slot.available = if occupied_by_exclusive {
                        false
                    } else if occupied_by_shared {
                        true
                    } else {
                        is_free_in_nvml
                    };

                    if !occupied_by_exclusive && !occupied_by_shared {
                        if !is_free_in_nvml {
                            slot.reason = Some(GpuSlotReason::Unmanaged(
                                format_unmanaged_process_reason(&unmanaged_pids),
                            ));
                        } else if !ignored_pids.is_empty() {
                            slot.reason = Some(GpuSlotReason::Ignored(
                                format_manual_ignore_reason(slot_index, &ignored_pids),
                            ));
                        } else {
                            slot.reason = None;
                        }
                    } else {
                        slot.reason = None;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        gpu_index = slot_index,
                        error = %error,
                        "Failed to inspect running GPU processes; keeping scheduler conservative"
                    );
                    slot.available = false;
                    slot.reason = Some(GpuSlotReason::ProcessQueryFailed);
                }
            }

            if let Some(reason) = admission_failures.get(&slot.index) {
                block_gpu_admission(slot, reason);
            }
            // A slot may remain blocked while its cause changes (external
            // process, probe failure, load threshold). Ignore PID/value churn.
            if slot.available != was_available
                || (!slot.available
                    && previous_blocker != slot.reason.as_ref().map(std::mem::discriminant))
            {
                changes.insert(slot_index, slot.available);
            }
        }
        self.ignored_gpu_processes = active_ignored;

        // A GPU can lack process and telemetry observations, such as a
        // synthetic slot on a host without NVML.
        if !admission_failures.is_empty() {
            for slot in self.scheduler.gpu_slots_mut().values_mut() {
                if slot.available {
                    if let Some(reason) = admission_failures.get(&slot.index) {
                        block_gpu_admission(slot, reason);
                        changes.insert(slot.index, false);
                    }
                }
            }
        }
        changes
    }

    pub(super) fn refresh_gpu_slots(&mut self) -> HashMap<u32, bool> {
        let seq = self
            .gpu_sample_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let observations = GpuObservations {
            seq,
            processes: self.observe_gpu_processes(),
            admission: self.observe_gpu_admission(),
        };
        self.apply_gpu_observations_sampled(&observations)
    }

    #[allow(dead_code)]
    pub(super) fn poll_gpu_availability(&mut self, event_bus: &EventBus) {
        let changes = self.refresh_gpu_slots();
        self.publish_polled_gpu_changes(event_bus, changes);
    }

    pub(super) fn poll_gpu_availability_sampled(
        &mut self,
        observations: &GpuObservations,
        event_bus: &EventBus,
    ) {
        let changes = self.apply_gpu_observations_sampled(observations);
        self.publish_polled_gpu_changes(event_bus, changes);
    }

    pub(super) fn publish_polled_gpu_changes(
        &mut self,
        event_bus: &EventBus,
        mut changes: HashMap<u32, bool>,
    ) {
        // A scheduling pass can update a slot between polls. Include those
        // changes along with any transitions discovered by this poll.
        for slot in self.scheduler.gpu_slots_mut().values() {
            if self.reported_gpu_availability.get(&slot.index) != Some(&slot.available) {
                changes.insert(slot.index, slot.available);
            }
        }
        self.publish_gpu_availability_changes(event_bus, changes, None);
        if self.retry_gpu_admission && !self.scheduler.get_available_gpu_slots().is_empty() {
            self.retry_gpu_admission = false;
            event_bus.publish(SchedulerEvent::ScheduleRequested);
        }
    }

    fn publish_gpu_availability_changes(
        &mut self,
        event_bus: &EventBus,
        changes: HashMap<u32, bool>,
        override_gpu_index: Option<u32>,
    ) {
        for (gpu_index, available) in changes {
            self.reported_gpu_availability.insert(gpu_index, available);
            let event = if override_gpu_index == Some(gpu_index) {
                SchedulerEvent::ManualGpuOverrideChanged {
                    gpu_index,
                    available,
                }
            } else {
                SchedulerEvent::GpuAvailabilityChanged {
                    gpu_index,
                    available,
                }
            };
            event_bus.publish(event);
        }
    }

    #[allow(dead_code)]
    pub fn unignore_gpu_process(&mut self, gpu_index: u32, pid: u32, event_bus: &EventBus) -> bool {
        let removed = self
            .ignored_gpu_processes
            .remove(&IgnoredGpuProcess { gpu_index, pid });
        let changes = self.refresh_gpu_slots();
        self.publish_gpu_availability_changes(event_bus, changes, removed.then_some(gpu_index));
        removed
    }

    pub fn list_ignored_gpu_processes(&self) -> Vec<IgnoredGpuProcess> {
        let mut processes = self
            .ignored_gpu_processes
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        processes.sort_unstable();
        processes
    }
}

pub(crate) async fn ignore_gpu_process_async(
    state: &SharedState,
    gpu_index: u32,
    pid: u32,
    event_bus: &EventBus,
) -> Result<(bool, Option<bool>)> {
    let target_plan = { state.read().await.gpu_target_process_plan(gpu_index)? };
    let current_pids = tokio::task::spawn_blocking(move || target_plan.sample())
        .await
        .context("GPU process inspection task failed")??;
    if !current_pids.contains(&pid) {
        anyhow::bail!("PID {} is not currently running on GPU {}", pid, gpu_index);
    }
    let observation_plan = {
        let guard = state.read().await;
        guard.gpu_target_process_plan(gpu_index)?;
        guard.gpu_observation_plan(true)
    };
    let observations = sample_observation_plan(observation_plan)
        .await
        .context("GPU observation task failed")?;
    let mut guard = state.write().await;
    guard.gpu_target_process_plan(gpu_index)?;
    let inserted = guard
        .ignored_gpu_processes
        .insert(IgnoredGpuProcess { gpu_index, pid });
    let changes = if observations.seq > guard.last_applied_gpu_sample {
        guard.apply_gpu_observations_sampled(&observations)
    } else {
        guard.reconcile_gpu_slots()
    };
    guard.publish_gpu_availability_changes(event_bus, changes, inserted.then_some(gpu_index));
    let available_after = guard.gpu_available(gpu_index);
    Ok((inserted, available_after))
}

pub(crate) async fn unignore_gpu_process_async(
    state: &SharedState,
    gpu_index: u32,
    pid: u32,
    event_bus: &EventBus,
) -> Result<(bool, Option<bool>)> {
    let observation_plan = { state.read().await.gpu_observation_plan(true) };
    let observations = sample_observation_plan(observation_plan)
        .await
        .context("GPU observation task failed")?;
    let mut guard = state.write().await;
    let removed = guard
        .ignored_gpu_processes
        .remove(&IgnoredGpuProcess { gpu_index, pid });
    let changes = if observations.seq > guard.last_applied_gpu_sample {
        guard.apply_gpu_observations_sampled(&observations)
    } else {
        guard.reconcile_gpu_slots()
    };
    guard.publish_gpu_availability_changes(event_bus, changes, removed.then_some(gpu_index));
    let available_after = guard.gpu_available(gpu_index);
    Ok((removed, available_after))
}

fn block_gpu_admission(slot: &mut GPUSlot, reason: &GpuSlotReason) {
    if slot.available {
        slot.available = false;
        slot.reason = Some(reason.to_owned());
    }
}

fn format_pid_list(pids: &[u32]) -> String {
    pids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn format_manual_ignore_reason(gpu_index: u32, ignored_pids: &[u32]) -> String {
    format!(
        "manual_ignore(gpu={},pid={})",
        gpu_index,
        format_pid_list(ignored_pids)
    )
}

pub(super) fn format_unmanaged_process_reason(unmanaged_pids: &[u32]) -> String {
    format!("unmanaged(pid={})", format_pid_list(unmanaged_pids))
}
