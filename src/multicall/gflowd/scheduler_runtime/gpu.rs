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
pub(super) type FakeGpuSampler = Box<dyn Fn(u32) -> Result<GpuSample> + Send + Sync>;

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

impl SchedulerRuntime {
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

        let device = self
            .nvml
            .as_ref()
            .context("NVML is unavailable")?
            .device_by_index(index)?;
        let utilization = device.utilization_rates()?.gpu;
        let memory = device.memory_info()?;
        Ok(GpuSample {
            utilization,
            memory_used: memory.used,
            memory_total: memory.total,
        })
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

    pub(super) fn check_job_gpu_admission(&self, job: &Job) -> Result<(), Decision> {
        if let (Some(limits), Some(indices)) = (self.gpu_admission, &job.gpu_ids) {
            for &index in indices {
                self.check_gpu_admission(index, limits)
                    .map_err(|reason| {
                        tracing::info!(job_id = job.id, gpu = index, %reason, "GPU admission deferred launch");
                        match reason {
                            GpuSlotReason::Threshold(_) => Decision::GpuThreshold,
                            _ => Decision::GpuStateUnknown,
                        }
                    })?;
            }
        }
        Ok(())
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

    /// Apply a GPU process sample to the current running jobs and report slot changes.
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
        let observations = self.observe_gpu_processes();
        let admission = self.observe_gpu_admission();
        self.apply_gpu_observations(&observations, &admission)
    }

    pub(super) fn poll_gpu_availability(&mut self, event_bus: &EventBus) {
        let mut changes = self.refresh_gpu_slots();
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

    fn current_compute_processes_on_gpu(&self, gpu_index: u32) -> Result<Vec<u32>> {
        let nvml = self
            .nvml
            .as_ref()
            .context("NVML is unavailable; GPU process inspection is not supported")?;

        if !self.scheduler.has_gpu_index(gpu_index) {
            anyhow::bail!(
                "Invalid GPU index {} (scheduler does not manage that GPU)",
                gpu_index,
            );
        }

        let device = nvml
            .device_by_index(gpu_index)
            .with_context(|| format!("Failed to inspect GPU {}", gpu_index))?;
        let mut pids = device
            .running_compute_processes()
            .with_context(|| format!("Failed to inspect running processes on GPU {}", gpu_index))?
            .into_iter()
            .map(|proc| proc.pid)
            .collect::<Vec<_>>();
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }

    pub fn ignore_gpu_process(
        &mut self,
        gpu_index: u32,
        pid: u32,
        event_bus: &EventBus,
    ) -> Result<bool> {
        let current_pids = self.current_compute_processes_on_gpu(gpu_index)?;
        if !current_pids.contains(&pid) {
            anyhow::bail!("PID {} is not currently running on GPU {}", pid, gpu_index);
        }

        let inserted = self
            .ignored_gpu_processes
            .insert(IgnoredGpuProcess { gpu_index, pid });
        let changes = self.refresh_gpu_slots();
        self.publish_gpu_availability_changes(event_bus, changes, inserted.then_some(gpu_index));
        Ok(inserted)
    }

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
