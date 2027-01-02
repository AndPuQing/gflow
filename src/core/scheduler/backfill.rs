//! EASY backfill. A scheduling pass protects one job, without creating a
//! persistent reservation or changing the eligibility of any physical GPU.
use super::reservations::RunWindow;
use super::scheduling::Usage;
use super::*;
use crate::config::QuotaConfig;
use crate::core::gpu::GpuSlotReason;
use crate::core::job::scheduling::{unix_secs, BackfillConstraint, BackfillRole, Decision};

/// The last occupant determines when a GPU can be used exclusively.
/// An unavailable lease cannot contribute to a forecast, even with a time limit.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Release {
    By(SystemTime),
    Untimed,
    Unavailable,
}

impl Release {
    fn for_job(rt: &JobRuntime, live: bool) -> Self {
        if !live {
            return Self::Unavailable;
        }
        rt.deadline().map_or(Self::Untimed, Self::By)
    }
}

/// A per-pass view of physical occupancy. Most GPUs have at most one user.
#[derive(Default)]
struct GpuUse {
    total_mb: Option<u64>,
    exclusive: bool,
    memory_mb: u64,
    occupants: smallvec::SmallVec<[(Release, u64); 1]>,
}

/// Snapshot liveness once. A new allocation is also visible here before
/// the daemon has had a chance to create its execution lease.
pub(super) struct Occupancy {
    gpus: HashMap<u32, GpuUse>,
    enabled: u32,
    unknown: u32,
    above_threshold: u32,
    running: Vec<(u32, Release)>,
}

impl Occupancy {
    pub(super) fn current(s: &Scheduler, online: &impl Fn(&JobSpec, &JobRuntime) -> bool) -> Self {
        let gpus = s
            .gpu_slots
            .values()
            .map(|slot| {
                (
                    slot.index,
                    GpuUse {
                        total_mb: slot.total_memory_mb,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let running = s.job_ids_by_state(JobState::Running).unwrap_or_default();
        let mut used = Self {
            gpus,
            enabled: 0,
            unknown: 0,
            above_threshold: 0,
            running: Vec::with_capacity(running.len()),
        };
        for slot in s.gpu_slots.values().filter(|slot| {
            s.allowed_gpu_indices
                .as_ref()
                .is_none_or(|ids| ids.contains(&slot.index))
        }) {
            used.enabled += 1;
            match slot.reason {
                Some(GpuSlotReason::ProcessQueryFailed | GpuSlotReason::SampleFailed(_)) => {
                    used.unknown += 1
                }
                Some(GpuSlotReason::Threshold(_)) => used.above_threshold += 1,
                _ => {}
            }
        }
        for &id in running {
            if let Some((spec, rt)) = s.get_job_parts(id) {
                used.record(rt, online(spec, rt));
            }
        }
        used
    }

    pub(super) fn record(&mut self, rt: &JobRuntime, live: bool) {
        let release = Release::for_job(rt, live);
        self.running.push((rt.id, release));
        let memory = rt.gpu_memory_limit_mb.unwrap_or(0);
        for id in rt.gpu_ids.iter().flatten() {
            let Some(usage) = self.gpus.get_mut(id) else {
                continue;
            };
            // Even a shared card cannot be lent on an unverified lease.
            usage.exclusive |= !live || rt.gpu_sharing_mode == GpuSharingMode::Exclusive;
            usage.memory_mb = usage.memory_mb.saturating_add(memory);
            usage.occupants.push((release, memory));
        }
    }

    /// Exclude external occupancy, missing devices and administratively
    /// disabled cards from forecasts as well as count-based bookings.
    pub(super) fn eligible_indices<'a>(
        &'a self,
        s: &'a Scheduler,
    ) -> impl Iterator<Item = u32> + 'a {
        s.gpu_slots
            .values()
            .filter(|slot| {
                (slot.available
                    || (slot.reason.is_none() && !self.gpus[&slot.index].occupants.is_empty()))
                    && s.allowed_gpu_indices
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&slot.index))
            })
            .map(|slot| slot.index)
    }

    pub(super) fn occupants_at(&self, time: SystemTime) -> impl Iterator<Item = u32> + '_ {
        self.running
            .iter()
            .filter_map(move |&(id, release)| (release > Release::By(time)).then_some(id))
    }

    pub(super) fn is_idle(&self, gpu: u32) -> bool {
        self.gpus[&gpu].occupants.is_empty()
    }

    /// Count memory rejections while filtering so a busy or exclusive card
    /// is never mistaken for a VRAM shortage.
    pub(super) fn retain_compatible(
        &self,
        candidates: &mut Vec<u32>,
        rt: &JobRuntime,
    ) -> Option<Decision> {
        let mut too_small = 0;
        let mut best_rejected = 0;
        candidates.retain(|gpu| {
            let Some(usage) = self.gpus.get(gpu) else {
                return false;
            };
            if rt.gpu_sharing_mode == GpuSharingMode::Exclusive {
                return usage.occupants.is_empty();
            }
            if usage.exclusive {
                return false;
            }
            if let Some((request, total)) = rt.gpu_memory_limit_mb.zip(usage.total_mb) {
                if usage.memory_mb.saturating_add(request) > total {
                    too_small += 1;
                    best_rejected = best_rejected.max(total.saturating_sub(usage.memory_mb));
                    return false;
                }
            }
            true
        });
        let available = candidates.len() as u32;
        let requested = rt.gpus;
        if available >= requested {
            return None;
        }
        Some(if self.enabled == 0 && self.gpus.is_empty() {
            Decision::GpuStateUnknown
        } else if requested > self.enabled {
            Decision::ExceedsCapacity {
                requested,
                enabled: self.enabled,
            }
        } else if available + too_small >= requested {
            Decision::InsufficientVram {
                requested_mb: rt
                    .gpu_memory_limit_mb
                    .expect("VRAM rejection requires a limit"),
                available_mb: best_rejected,
            }
        } else if self.unknown > 0 && available + self.unknown >= requested {
            Decision::GpuStateUnknown
        } else if self.above_threshold > 0 && available + self.above_threshold >= requested {
            Decision::GpuThreshold
        } else {
            Decision::InsufficientGpus {
                requested,
                available,
            }
        })
    }
}

impl GpuUse {
    fn release_for(&mut self, head: &JobRuntime) -> Option<Release> {
        self.occupants.sort_unstable();
        let last = self.occupants.last()?.0;
        if last == Release::Unavailable {
            return None;
        }
        if head.gpu_sharing_mode == GpuSharingMode::Shared {
            if let Some((request, total)) = head.gpu_memory_limit_mb.zip(self.total_mb) {
                let budget = total.checked_sub(request)?;
                if !self.exclusive {
                    // The first release that leaves enough VRAM is sufficient.
                    let mut used = self.memory_mb;
                    for &(time, memory) in &self.occupants {
                        used = used.saturating_sub(memory);
                        if used <= budget {
                            return Some(time);
                        }
                    }
                }
            }
        }
        Some(last)
    }

    fn spare_memory(&self, head: &JobRuntime, cutoff: Release) -> u64 {
        if head.gpu_sharing_mode == GpuSharingMode::Exclusive || cutoff == Release::Untimed {
            return 0;
        }
        let reserved = head.gpu_memory_limit_mb.unwrap_or(0);
        self.occupants.iter().filter(|(end, _)| *end > cutoff).fold(
            self.total_mb.unwrap_or(0).saturating_sub(reserved),
            |free, (_, mb)| free.saturating_sub(*mb),
        )
    }
}

pub(super) struct Backfill {
    pub(super) head: u32,
    by: Option<SystemTime>,
    // Keep enough GPUs in the pool for the head. Equal release times can
    // give us spare capacity, so don't pin particular GPU indices up front.
    // The value is the VRAM left for another shared job at that time.
    pool: HashMap<u32, u64>,
    usage: Usage,
}

impl Backfill {
    pub(super) fn plan(
        scheduler: &Scheduler,
        id: u32,
        ready: &[u32],
        used: &mut Occupancy,
        off_hours_remaining: Option<Duration>,
        quotas: &QuotaConfig,
    ) -> Option<Self> {
        let now = SystemTime::now();
        let (spec, rt) = scheduler.get_job_parts(id)?;
        // An active booking can disqualify the head now, independently
        // of bookings during its eventual run.
        let mut eligible: Vec<_> = used.eligible_indices(scheduler).collect();
        scheduler.retain_reservable(id, RunWindow::at(now), used, &mut eligible, None);
        if eligible.len() < rt.gpus as usize {
            return None;
        }
        let (ready, possible): (Vec<_>, Vec<_>) =
            eligible.into_iter().partition(|gpu| ready.contains(gpu));
        let needed = rt.gpus as usize - ready.len();
        let mut releases: Vec<_> = possible
            .into_iter()
            .filter_map(|gpu| Some((used.gpus.get_mut(&gpu)?.release_for(rt)?, gpu)))
            .collect();
        releases.sort_unstable();
        releases.dedup();
        let (cutoff, _) = *releases.get(needed - 1)?;
        let by = match cutoff {
            Release::By(time) => Some(time),
            Release::Untimed => {
                // The grace period only narrows future admissions. There is
                // nothing to launch on its expiry, so it needs no timer.
                let since = spec.submitted_at.max(spec.scheduled_at)?;
                if now.duration_since(since).unwrap_or_default().as_secs()
                    < scheduler.backfill.untimed_grace_secs
                {
                    return None;
                }
                None
            }
            Release::Unavailable => return None,
        };
        if spec.off_hours {
            let finish = by?
                .duration_since(now)
                .unwrap_or_default()
                .checked_add(rt.time_limit?)?;
            if finish > off_hours_remaining? {
                return None;
            }
        }
        let future = releases
            .into_iter()
            .take_while(|(time, _)| *time <= cutoff)
            .map(|(_, id)| id);
        let mut candidates: Vec<_> = ready.into_iter().chain(future).collect();
        // Use the head's entire projected run, including bookings that
        // begin after the gap. An unknown start needs an open-ended window.
        let window = RunWindow::projected(now, by, rt.time_limit);
        scheduler.retain_reservable(id, window, used, &mut candidates, None);
        if candidates.len() < rt.gpus as usize {
            return None;
        }
        let pool: HashMap<_, _> = candidates
            .into_iter()
            .map(|gpu| (gpu, used.gpus[&gpu].spare_memory(rt, cutoff)))
            .collect();
        // Earlier short backfills may temporarily consume RAM, quota or a
        // group slot. Rebuild the forecast from live jobs on each pass.
        let mut usage = Usage::default();
        for &(running, ends) in &used.running {
            let clears = if by.is_some() {
                ends <= cutoff
            } else {
                // Without a deadline only the actual GPU blockers are draining.
                ends != Release::Unavailable
                    && scheduler
                        .get_job_runtime(running)?
                        .gpu_ids
                        .iter()
                        .flatten()
                        .any(|gpu| pool.contains_key(gpu))
            };
            if !clears {
                usage.add(scheduler, id, running);
            }
        }
        if usage.wait_reason(scheduler, quotas, spec, rt).is_some() {
            return None;
        }
        Some(Self {
            head: id,
            by,
            pool,
            usage,
        })
    }

    /// An estimate permits a short job to borrow capacity. It never releases
    /// a lease. The normal completion, timeout and GPU checks still apply.
    pub(super) fn fits_gap(&self, limit: Option<Duration>, now: SystemTime) -> bool {
        self.by.zip(limit).is_some_and(|(by, duration)| {
            !duration.is_zero() && now.checked_add(duration).is_some_and(|end| end <= by)
        })
    }

    pub(super) fn protection(&self, now: SystemTime) -> BackfillRole {
        BackfillRole::Protected {
            estimated_ready_at: self.by.filter(|&by| by > now).map(unix_secs),
        }
    }

    pub(super) fn blocked(
        &self,
        limit: Option<Duration>,
        now: SystemTime,
        constraint: BackfillConstraint,
    ) -> Decision {
        Decision::BackfillBlocked {
            blocking_job_id: self.head,
            requested_secs: limit.map(|d| d.as_secs()),
            available_gap_secs: self
                .by
                .map(|by| by.duration_since(now).unwrap_or_default().as_secs()),
            constraint,
        }
    }

    fn can_share(rt: &JobRuntime, free_mb: u64) -> bool {
        rt.gpu_sharing_mode == GpuSharingMode::Shared
            && rt
                .gpu_memory_limit_mb
                .is_some_and(|mb| mb > 0 && mb <= free_mb)
    }

    /// Jobs which may outlive the gap must fit alongside the head, including
    /// shared limits which a CPU-only job could otherwise consume.
    pub(super) fn allow_long_job(
        &self,
        scheduler: &Scheduler,
        id: u32,
        quotas: &QuotaConfig,
        candidates: &mut Vec<u32>,
    ) -> Result<(), BackfillConstraint> {
        let (spec, head) = scheduler.get_job_parts(self.head).expect("queued head");
        let rt = scheduler.get_job_runtime(id).expect("ready job");
        let mut after = self.usage;
        after.add(scheduler, self.head, id);
        if let Some(reason) = after.wait_reason(scheduler, quotas, spec, head) {
            return Err(match reason {
                Decision::InsufficientRam { .. } => BackfillConstraint::Ram,
                Decision::GroupLimit { .. } => BackfillConstraint::Group,
                Decision::QuotaReached { .. } => BackfillConstraint::Quota,
                _ => unreachable!("usage only checks RAM, group and quotas"),
            });
        }
        // Untimed occupants have no common release time. Counting their
        // cards as spare on every pass would lend the same capacity forever.
        let mut spare = if self.by.is_some() {
            self.pool.len() - head.gpus as usize
        } else {
            0
        };
        if spare < rt.gpus as usize {
            candidates.retain(|gpu| {
                if self
                    .pool
                    .get(gpu)
                    .is_none_or(|free| Self::can_share(rt, *free))
                {
                    return true;
                }
                if spare == 0 {
                    return false;
                }
                spare -= 1;
                true
            });
        }
        if candidates.len() < rt.gpus as usize {
            return Err(BackfillConstraint::GpuCapacity);
        }
        Ok(())
    }

    /// A long job and the head may each fit a count reservation alone
    /// yet exceed it together. Validate the proposed placement before launch.
    pub(super) fn preserves_counts(
        &self,
        s: &Scheduler,
        used: &Occupancy,
        id: u32,
        ids: &[u32],
    ) -> bool {
        if ids.is_empty()
            || !s
                .reservations
                .iter()
                .any(|r| matches!(r.gpu_spec, crate::core::reservation::GpuSpec::Count(_)))
        {
            return true;
        }
        let rt = s.get_job_runtime(id).expect("proposed job");
        let head = s.get_job_runtime(self.head).expect("queued head");
        let mut remaining: Vec<_> = self
            .pool
            .iter()
            .filter_map(|(&gpu, &free)| {
                (!ids.contains(&gpu) || Self::can_share(rt, free)).then_some(gpu)
            })
            .collect();
        let now = SystemTime::now();
        let window = RunWindow::projected(now, self.by, head.time_limit);
        s.retain_reservable(self.head, window, used, &mut remaining, Some((id, ids)));
        remaining.len() >= head.gpus as usize
    }

    pub(super) fn consume(&mut self, scheduler: &Scheduler, id: u32, assigned: &[u32]) {
        self.usage.add(scheduler, self.head, id);
        let rt = scheduler.get_job_runtime(id).expect("allocated job");
        for gpu in assigned {
            if let Some(free) = self.pool.get_mut(gpu) {
                if Self::can_share(rt, *free) {
                    *free -= rt.gpu_memory_limit_mb.unwrap_or_default();
                } else {
                    self.pool.remove(gpu);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{job::JobBuilder, reservation::GpuSpec};

    fn machine(count: u32) -> Scheduler {
        let slots = (0..count)
            .map(|index| {
                (
                    format!("GPU-{index}"),
                    GPUSlot {
                        index,
                        available: true,
                        total_memory_mb: Some(8192),
                        reason: None,
                    },
                )
            })
            .collect();
        SchedulerBuilder::new().with_gpu_slots(slots).build()
    }

    fn job(gpus: u32, priority: u8, seconds: Option<u64>) -> JobBuilder {
        JobBuilder::new()
            .gpus(gpus)
            .priority(priority)
            .submitted_by("alice")
            .time_limit(seconds.map(Duration::from_secs))
    }

    fn dispatch(s: &mut Scheduler) -> Vec<u32> {
        s.prepare_jobs_for_execution()
            .into_iter()
            .map(|j| j.id)
            .collect()
    }

    fn decision(s: &Scheduler, id: u32) -> Decision {
        s.get_job(id).unwrap().scheduling.unwrap().decision
    }

    fn blocked_by(s: &Scheduler, id: u32, head: u32) {
        let rt = s.get_job_runtime(id).unwrap();
        assert_eq!(rt.state, JobState::Queued);
        assert_eq!(
            rt.reason.as_deref(),
            Some(&JobStateReason::WaitingForBackfill(head))
        );
        assert!(rt.gpu_ids.is_none() && rt.started_at.is_none());
        assert!(
            matches!(decision(s, id), Decision::BackfillBlocked { blocking_job_id, .. } if blocking_job_id == head)
        );
    }

    #[test]
    fn timed_gap_admits_only_jobs_that_fit_and_never_releases_on_prediction() {
        let mut s = machine(2);
        let blocker = s.submit_job(job(1, 100, Some(600)).build()).0;
        let head = s.submit_job(job(2, 90, None).build()).0;
        let long = s.submit_job(job(1, 80, Some(900)).build()).0;
        let untimed = s.submit_job(job(1, 70, None).build()).0;
        let short = s.submit_job(job(1, 60, Some(120)).build()).0;
        assert_eq!(dispatch(&mut s), [blocker, short]);
        blocked_by(&s, long, head);
        blocked_by(&s, untimed, head);
        assert!(matches!(
            s.get_job(head).unwrap().scheduling.unwrap().backfill,
            Some(BackfillRole::Protected {
                estimated_ready_at: Some(_)
            })
        ));
        assert_eq!(
            s.get_job(short).unwrap().scheduling.unwrap().backfill,
            Some(BackfillRole::FitsGap {
                protected_job_id: head
            })
        );
        assert!(matches!(
            decision(&s, long),
            Decision::BackfillBlocked {
                requested_secs: Some(900),
                available_gap_secs: Some(1..=600),
                constraint: BackfillConstraint::GpuCapacity,
                ..
            }
        ));
        assert!(matches!(
            decision(&s, untimed),
            Decision::BackfillBlocked {
                requested_secs: None,
                ..
            }
        ));
        s.finish_job(short).unwrap();
        // Only the time remaining counts. An overdue lease still owns its card.
        s.get_job_runtime_mut(blocker).unwrap().started_at =
            Some(SystemTime::now() - Duration::from_secs(650));
        let late = s.submit_job(job(1, 50, Some(1)).build()).0;
        assert!(dispatch(&mut s).is_empty());
        blocked_by(&s, late, head);
        assert!(matches!(
            decision(&s, late),
            Decision::BackfillBlocked {
                available_gap_secs: Some(0),
                ..
            }
        ));
        s.finish_job(blocker).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn fragmentation_aware_backfill_leaves_a_local_pair_in_the_same_pass() {
        use crate::core::gpu_allocation::GpuLink;
        let mut s = machine(4);
        s.gpu_topology = GpuTopology::discover(4, |i, j| {
            if i / 2 == j / 2 {
                GpuLink::Node
            } else {
                GpuLink::System
            }
        });
        // The fourth card is busy. A single-GPU loan should use its peer,
        // leaving the intact pair for a second loan in this scheduling pass.
        s.set_allowed_gpu_indices(Some(vec![3]));
        let busy = s.submit_job(job(1, 100, Some(1200)).build()).0;
        assert_eq!(dispatch(&mut s), [busy]);
        s.set_allowed_gpu_indices(None);
        let head = s.submit_job(job(4, 90, None).build()).0;
        let long = s.submit_job(job(1, 80, None).build()).0;
        let single = s.submit_job(job(1, 70, Some(120)).build()).0;
        let pair = s.submit_job(job(2, 60, Some(120)).build()).0;
        assert_eq!(dispatch(&mut s), [single, pair]);
        blocked_by(&s, long, head);
        assert!(matches!(
            decision(&s, single),
            Decision::Selected {
                basis: crate::core::job::scheduling::PlacementBasis::PreserveLinks,
                candidates: 3,
                ..
            }
        ));
        assert_eq!(
            s.get_job_runtime(single).unwrap().gpu_ids.as_deref(),
            Some(&[2][..])
        );
        assert_eq!(
            s.get_job_runtime(pair).unwrap().gpu_ids.as_deref(),
            Some(&[0, 1][..])
        );
    }

    #[test]
    fn fragmentation_aware_sharing_preserves_idle_cards_within_vram_limits() {
        use crate::core::gpu_allocation::GpuLink;
        let mut s = machine(4);
        s.gpu_topology = GpuTopology::discover(4, |i, j| match (i, j) {
            (0, 1) | (2, 3) => GpuLink::NvLink,
            _ => GpuLink::System,
        });
        let shared = |mb| {
            job(1, 90, None)
                .shared(true)
                .gpu_memory_limit_mb(mb)
                .build()
        };
        s.set_allowed_gpu_indices(Some(vec![3]));
        s.submit_job(shared(4096));
        assert_eq!(dispatch(&mut s), [1]);
        s.set_allowed_gpu_indices(None);
        s.submit_job(shared(4096));
        s.submit_job(shared(1));
        s.submit_job(job(2, 80, None).build());
        let jobs = s.prepare_jobs_for_execution();
        let placements: Vec<_> = jobs.iter().map(|j| j.gpu_ids.as_deref().unwrap()).collect();
        assert_eq!(placements, [&[3][..], &[2][..], &[0, 1][..]]);
    }

    #[test]
    fn untimed_grace_then_drain_despite_a_stream_of_smaller_jobs() {
        let mut s = machine(4);
        for _ in 0..4 {
            s.submit_job(job(1, 10, None).build());
        }
        assert_eq!(dispatch(&mut s), [1, 2, 3, 4]);
        let head = s.submit_job(job(4, 90, None).submitted_by("bob").build()).0;
        s.finish_job(1).unwrap();
        let first = s.submit_job(job(1, 10, None).build()).0;
        assert_eq!(dispatch(&mut s), [first]);
        s.job_specs[head as usize - 1].submitted_at =
            Some(SystemTime::now() - Duration::from_secs(301));
        for id in 2..=4 {
            s.finish_job(id).unwrap();
            let later = s.submit_job(job(1, 10, Some(5)).build()).0;
            assert!(dispatch(&mut s).is_empty());
            blocked_by(&s, later, head);
        }
        s.finish_job(first).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn untimed_drain_does_not_lend_the_same_spare_cards_on_every_pass() {
        let mut s = machine(8);
        s.backfill.untimed_grace_secs = 0;
        for _ in 0..8 {
            s.submit_job(job(1, 10, None).build());
        }
        assert_eq!(dispatch(&mut s).len(), 8);
        let head = s.submit_job(job(4, 90, None).build()).0;
        for id in 1..4 {
            s.finish_job(id).unwrap();
            let small = s.submit_job(job(1, 10, None).build()).0;
            assert!(dispatch(&mut s).is_empty());
            blocked_by(&s, small, head);
        }
        s.finish_job(4).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn time_limited_loans_cannot_hide_the_head_on_the_next_pass() {
        let mut s = machine(3);
        s.quota_baseline.default_user.max_running_gpus = Some(3);
        let busy = s
            .submit_job(job(1, 100, Some(600)).memory_limit_mb(7000).build())
            .0;
        let head = s
            .submit_job(job(3, 90, None).memory_limit_mb(12000).build())
            .0;
        let short = s
            .submit_job(job(1, 80, Some(200)).memory_limit_mb(5000).build())
            .0;
        assert_eq!(dispatch(&mut s), [busy, short]);
        let late = s.submit_job(job(1, 70, None).submitted_by("bob").build()).0;
        assert!(dispatch(&mut s).is_empty());
        blocked_by(&s, late, head);
        s.finish_job(short).unwrap();
        assert!(dispatch(&mut s).is_empty());
        s.finish_job(busy).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn off_hours_head_must_still_fit_when_the_gpu_becomes_available() {
        let mut s = machine(2);
        s.submit_job(job(1, 100, Some(600)).build());
        s.submit_job(job(2, 90, Some(600)).off_hours(true).build());
        let small = s
            .submit_job(job(1, 70, Some(700)).off_hours(true).build())
            .0;
        let jobs = s.prepare_jobs_for_execution_with_off_hours(Some(Duration::from_secs(900)));
        assert_eq!(jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [1, small]);
    }

    #[test]
    fn earliest_sufficient_release_and_spare_capacity_are_counted_once() {
        let mut s = machine(5);
        s.submit_job(job(2, 100, Some(300)).build());
        s.submit_job(job(1, 99, Some(1000)).build());
        let head = s.submit_job(job(3, 90, None).build()).0;
        // At 300s, four cards could be available, so exactly one can be
        // lent for longer. The later 1000s deadline is irrelevant.
        let spare = s.submit_job(job(1, 80, None).build()).0;
        let long = s.submit_job(job(1, 70, Some(600)).build()).0;
        let short = s.submit_job(job(1, 60, Some(120)).build()).0;
        assert_eq!(dispatch(&mut s), [1, 2, spare, short]);
        blocked_by(&s, long, head);
        s.finish_job(short).unwrap();
        assert!(dispatch(&mut s).is_empty());
        s.finish_job(1).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn shared_card_becomes_exclusive_only_after_its_last_occupant() {
        let mut s = machine(2);
        for secs in [300, 2400] {
            s.submit_job(
                job(1, 100, Some(secs))
                    .gpu_sharing_mode(GpuSharingMode::Shared)
                    .gpu_memory_limit_mb(4096)
                    .build(),
            );
        }
        let head = s.submit_job(job(2, 90, None).build()).0;
        let long = s.submit_job(job(1, 80, Some(2700)).build()).0;
        let short = s.submit_job(job(1, 70, Some(1200)).build()).0;
        assert_eq!(dispatch(&mut s), [1, 2, short]);
        blocked_by(&s, long, head);
    }

    #[test]
    fn shared_head_uses_first_sufficient_vram_release_and_preserves_spare_memory() {
        let mut s = machine(2);
        let shared = |gpus, priority, time, mb| {
            job(gpus, priority, time)
                .gpu_sharing_mode(GpuSharingMode::Shared)
                .gpu_memory_limit_mb(mb)
                .build()
        };
        // Both run on GPU 0. The head can coexist with the second one.
        let early = s.submit_job(shared(1, 100, Some(300), 6144)).0;
        let later = s.submit_job(shared(1, 99, Some(2400), 2048)).0;
        let head = s.submit_job(shared(2, 90, None, 6144)).0;
        let too_long = s.submit_job(job(1, 80, Some(1200)).build()).0;
        let spare = s.submit_job(shared(1, 70, None, 2048)).0;
        let excess = s.submit_job(shared(1, 60, None, 1)).0;
        assert_eq!(dispatch(&mut s), [early, later, spare]);
        blocked_by(&s, too_long, head);
        blocked_by(&s, excess, head);
        s.finish_job(early).unwrap();
        assert_eq!(dispatch(&mut s), [head]);
    }

    #[test]
    fn unrelated_cpu_work_can_start_but_shared_limits_are_protected() {
        let mut s = machine(2);
        let group = uuid::Uuid::new_v4();
        s.quota_baseline.default_user.max_running_jobs = Some(1);
        s.quota_baseline.default_project.max_running_jobs = Some(1);
        s.submit_job(job(1, 100, Some(600)).submitted_by("running").build());
        let head = s
            .submit_job(
                job(2, 90, None)
                    .memory_limit_mb(16000)
                    .group_id_uuid(Some(group))
                    .max_concurrent(Some(1))
                    .project(Some("train".into()))
                    .build(),
            )
            .0;
        s.submit_job(job(0, 80, None).build());
        s.submit_job(
            job(0, 70, None)
                .submitted_by("bob")
                .project(Some("train".into()))
                .build(),
        );
        s.submit_job(
            job(0, 60, None)
                .submitted_by("bob")
                .group_id_uuid(Some(group))
                .max_concurrent(Some(1))
                .build(),
        );
        s.submit_job(
            job(0, 50, None)
                .submitted_by("bob")
                .memory_limit_mb(500)
                .build(),
        );
        let cpu = s
            .submit_job(
                job(0, 40, None)
                    .submitted_by("bob")
                    .memory_limit_mb(100)
                    .build(),
            )
            .0;
        assert_eq!(dispatch(&mut s), [1, cpu]);
        for (id, expected) in (3..cpu).zip([
            BackfillConstraint::Quota,
            BackfillConstraint::Quota,
            BackfillConstraint::Group,
            BackfillConstraint::Ram,
        ]) {
            blocked_by(&s, id, head);
            assert!(
                matches!(decision(&s, id), Decision::BackfillBlocked { constraint, .. } if constraint == expected)
            );
        }
    }

    #[test]
    fn impossible_heads_do_not_hoard_gpus() {
        for cause in [
            "mask",
            "mask-running",
            "external",
            "quota",
            "reservation",
            "offline",
            "detached",
            "memory",
        ] {
            let mut s = machine(3);
            s.submit_job(job(1, 100, Some(600)).submitted_by("running").build());
            assert_eq!(dispatch(&mut s), [1]);
            let head = s.submit_job(job(3, 90, None).build()).0;
            let next = s.submit_job(job(1, 10, None).submitted_by("bob").build()).0;
            match cause {
                "mask" => s.set_allowed_gpu_indices(Some(vec![0, 1])),
                "mask-running" => s.set_allowed_gpu_indices(Some(vec![1, 2])),
                "external" => {
                    let slot = s.gpu_slots.get_mut("GPU-2").unwrap();
                    slot.available = false;
                    slot.reason = Some(crate::core::gpu::GpuSlotReason::Unmanaged("busy".into()));
                }
                "quota" => s.quota_baseline.default_user.max_running_gpus = Some(2),
                "reservation" => s.reservations.push(GpuReservation {
                    id: 1,
                    user: "carol".into(),
                    gpu_spec: GpuSpec::Indices(vec![2]),
                    start_time: SystemTime::now() - Duration::from_secs(1),
                    duration: Duration::from_secs(600),
                    status: ReservationStatus::Active,
                    created_at: SystemTime::now(),
                    cancelled_at: None,
                }),
                "memory" => s.get_job_runtime_mut(head).unwrap().memory_limit_mb = Some(20000),
                _ => (),
            }
            let jobs = s.prepare_ready_jobs(None, |_, rt| {
                !(cause == "offline" && rt.id == head || cause == "detached" && rt.id == 1)
            });
            assert_eq!(
                jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
                [next],
                "{cause}"
            );
            assert_eq!(s.get_job_runtime(1).unwrap().state, JobState::Running);
        }
    }

    #[test]
    fn disconnected_shared_lease_cannot_supply_or_lend_vram() {
        let mut s = machine(2);
        let shared = |gpus, priority| {
            job(gpus, priority, Some(600))
                .shared(true)
                .gpu_memory_limit_mb(4096)
                .build()
        };
        s.submit_job(shared(1, 100));
        assert_eq!(dispatch(&mut s), [1]);
        let head = s.submit_job(shared(2, 90)).0;
        let small = s.submit_job(shared(1, 80)).0;
        let jobs = s.prepare_ready_jobs(None, |_, rt| rt.id != 1);
        assert_eq!(jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [small]);
        assert_eq!(jobs[0].gpu_ids.as_deref(), Some(&[1][..]));
        assert_eq!(s.get_job_runtime(head).unwrap().state, JobState::Queued);
    }

    #[test]
    fn grace_survives_restart_and_head_priority_changes() {
        let mut s = machine(2);
        s.submit_job(job(1, 100, None).build());
        assert_eq!(dispatch(&mut s), [1]);
        let first = s.submit_job(job(2, 90, None).build()).0;
        let second = s.submit_job(job(2, 80, None).build()).0;
        let submitted = SystemTime::now() - Duration::from_secs(301);
        for id in [first, second] {
            s.job_specs[id as usize - 1].submitted_at = Some(submitted);
        }
        let small = s.submit_job(job(1, 10, Some(120)).build()).0;
        assert!(dispatch(&mut s).is_empty());
        blocked_by(&s, small, first);
        assert!(matches!(
            decision(&s, small),
            Decision::BackfillBlocked {
                available_gap_secs: None,
                ..
            }
        ));
        let mut restored = machine(2);
        let bytes = rmp_serde::to_vec_named(&s).unwrap();
        restored.apply_persisted_state(rmp_serde::from_slice(&bytes).unwrap());
        restored.rebuild_user_jobs_index();
        let pending = restored.get_job(small).unwrap();
        assert!(pending.scheduling.is_none() && pending.reason.is_none());
        for (priority, head) in [(95, second), (80, first)] {
            restored.get_job_runtime_mut(second).unwrap().priority = priority;
            restored.refresh_job_readiness(second);
            let next = restored.submit_job(job(1, 10, Some(120)).build()).0;
            assert!(dispatch(&mut restored).is_empty());
            assert_eq!(
                restored.get_job_spec(head).unwrap().submitted_at,
                Some(submitted)
            );
            blocked_by(&restored, small, head);
            blocked_by(&restored, next, head);
        }
    }

    #[test]
    fn delayed_begin_gets_its_own_untimed_grace() {
        let mut s = machine(2);
        s.submit_job(job(1, 100, None).build());
        let head = s
            .submit_job(job(2, 90, None).scheduled_at(SystemTime::now()).build())
            .0;
        s.job_specs[head as usize - 1].submitted_at =
            Some(SystemTime::now() - Duration::from_secs(3600));
        let short = s.submit_job(job(1, 10, Some(120)).build()).0;
        assert_eq!(dispatch(&mut s), [1, short]);
    }

    #[test]
    fn mixed_shared_occupants_only_forecast_vram_that_will_be_released() {
        for (mode, request, fits) in [
            (GpuSharingMode::Exclusive, None, false),
            (GpuSharingMode::Shared, Some(4096), true),
            (GpuSharingMode::Shared, Some(4097), false),
        ] {
            let mut s = machine(2);
            s.backfill.untimed_grace_secs = 0;
            for (priority, limit) in [(101, None), (100, Some(300))] {
                s.submit_job(
                    job(1, priority, limit)
                        .shared(true)
                        .gpu_memory_limit_mb(4096)
                        .build(),
                );
            }
            let head = s
                .submit_job(
                    job(2, 90, None)
                        .gpu_sharing_mode(mode)
                        .gpu_memory_limit_mb(request)
                        .build(),
                )
                .0;
            let short = s.submit_job(job(1, 10, Some(120)).build()).0;
            let started = dispatch(&mut s);
            assert_eq!(
                s.get_job_runtime(1).unwrap().gpu_ids,
                s.get_job_runtime(2).unwrap().gpu_ids
            );
            if fits {
                assert_eq!(started, [1, 2, short]);
            } else {
                assert_eq!(started, [1, 2]);
                blocked_by(&s, short, head);
            }
        }
    }

    #[test]
    fn expired_window_is_zero_at_and_after_the_deadline() {
        let now = SystemTime::now();
        let plan = Backfill {
            head: 1,
            by: Some(now),
            pool: HashMap::new(),
            usage: Usage::default(),
        };
        for start in [now, now + Duration::from_secs(5)] {
            for limit in [
                None,
                Some(Duration::ZERO),
                Some(Duration::from_nanos(1)),
                Some(Duration::MAX),
            ] {
                assert!(!plan.fits_gap(limit, start));
            }
        }
    }

    fn reserve(s: &mut Scheduler, gpu_spec: GpuSpec, after: u64, duration: u64) -> u32 {
        s.create_reservation(
            "carol".into(),
            gpu_spec,
            SystemTime::now() + Duration::from_secs(after),
            Duration::from_secs(duration),
        )
        .unwrap()
    }

    #[test]
    fn reservation_reason_tracks_the_booking_that_prevents_admission() {
        for spec in [GpuSpec::Indices(vec![0]), GpuSpec::Count(1)] {
            let mut s = machine(2);
            let id = reserve(&mut s, spec, 600, 1800);
            let queued = s.submit_job(job(2, 100, None).build()).0;
            let start = s.get_reservation(id).unwrap().start_time;
            assert!(dispatch(&mut s).is_empty());
            assert_eq!(
                decision(&s, queued),
                Decision::FutureReservation {
                    reservation_id: id,
                    start: crate::core::job::scheduling::unix_secs(start)
                }
            );
            let booking = s.get_reservation_mut(id).unwrap();
            booking.start_time = SystemTime::now() - Duration::from_secs(60);
            let end = booking.end_time();
            assert!(dispatch(&mut s).is_empty());
            assert_eq!(
                decision(&s, queued),
                Decision::Reserved {
                    reservation_id: id,
                    end: crate::core::job::scheduling::unix_secs(end)
                }
            );
            s.cancel_reservation(id).unwrap();
            assert_eq!(dispatch(&mut s), [queued]);
            assert!(matches!(decision(&s, queued), Decision::Selected { .. }));
        }
    }

    #[test]
    fn backfill_must_end_before_an_intervening_reservation() {
        for spec in [GpuSpec::Indices(vec![1]), GpuSpec::Count(1)] {
            let mut s = machine(2);
            s.submit_job(job(1, 100, Some(1200)).build());
            assert_eq!(dispatch(&mut s), [1]);
            // A booking entirely inside the gap must constrain the borrower,
            // even though it ends before the two-GPU job can start.
            reserve(&mut s, spec, 300, 300);
            let head = s.submit_job(job(2, 90, Some(600)).build()).0;
            let crossing = s.submit_job(job(1, 80, Some(450)).build()).0;
            let short = s.submit_job(job(1, 70, Some(120)).build()).0;
            assert_eq!(dispatch(&mut s), [short]);
            assert_eq!(s.get_job_runtime(crossing).unwrap().state, JobState::Queued);
            assert!(matches!(
                decision(&s, crossing),
                Decision::FutureReservation { .. }
            ));
            assert_eq!(s.get_job_runtime(head).unwrap().state, JobState::Queued);
        }
    }

    #[test]
    fn future_reservation_blocks_head_protection_but_leaves_unaffected_work_runnable() {
        for spec in [GpuSpec::Indices(vec![0]), GpuSpec::Count(1)] {
            let mut s = machine(2);
            s.submit_job(job(1, 100, Some(300)).build());
            assert_eq!(dispatch(&mut s), [1]);
            reserve(&mut s, spec, 600, 600);
            // If it started now the head would fit. Its projected run
            // [300, 750) actually crosses the booking at 600.
            let head = s.submit_job(job(2, 90, Some(450)).build()).0;
            let next = s.submit_job(job(1, 10, Some(500)).build()).0;
            assert_eq!(dispatch(&mut s), [next]);
            assert_eq!(s.get_job_runtime(head).unwrap().state, JobState::Queued);
        }
    }

    #[test]
    fn future_indices_allow_safe_alternatives_owner_and_cancellation() {
        let mut s = machine(2);
        let reservation = reserve(&mut s, GpuSpec::Indices(vec![0]), 300, 600);
        let borrower = s.submit_job(job(1, 90, Some(450)).build()).0;
        let unbounded = s.submit_job(job(1, 80, None).build()).0;
        assert_eq!(dispatch(&mut s), [borrower]);
        assert_eq!(
            s.get_job_runtime(borrower).unwrap().gpu_ids.as_deref(),
            Some(&[1][..])
        );
        let owner = s
            .submit_job(job(1, 70, None).submitted_by("carol").build())
            .0;
        assert_eq!(dispatch(&mut s), [owner]);
        s.finish_job(owner).unwrap();
        s.cancel_reservation(reservation).unwrap();
        assert_eq!(dispatch(&mut s), [unbounded]);
    }

    #[test]
    fn future_count_is_charged_once_per_gpu_across_jobs_and_passes() {
        let mut s = machine(4);
        s.set_allowed_gpu_indices(Some(vec![0, 1, 2]));
        reserve(&mut s, GpuSpec::Count(2), 300, 300);
        reserve(&mut s, GpuSpec::Count(2), 900, 300);
        for _ in 0..3 {
            s.submit_job(job(1, 10, Some(1800)).build());
        }
        assert_eq!(dispatch(&mut s), [1]);
        assert!(dispatch(&mut s).is_empty());
        let owner = s
            .submit_job(job(2, 10, Some(1800)).submitted_by("carol").build())
            .0;
        assert_eq!(dispatch(&mut s), [owner]);
    }

    #[test]
    fn long_loan_and_head_cannot_spend_the_same_future_count() {
        let mut s = machine(4);
        s.submit_job(job(2, 100, Some(300)).build());
        assert_eq!(dispatch(&mut s), [1]);
        reserve(&mut s, GpuSpec::Count(1), 600, 600);
        let head = s.submit_job(job(3, 90, Some(900)).build()).0;
        let long = s.submit_job(job(1, 80, Some(900)).build()).0;
        let short = s.submit_job(job(1, 70, Some(120)).build()).0;
        assert_eq!(dispatch(&mut s), [short]);
        blocked_by(&s, long, head);
    }

    #[test]
    fn reservation_endpoints_are_half_open_in_both_directions() {
        let mut s = machine(1);
        let id = s.submit_job(job(1, 80, Some(60)).build()).0;
        let reservation = reserve(&mut s, GpuSpec::Indices(vec![0]), 600, 600);
        let r = s.get_reservation(reservation).unwrap();
        let used = Occupancy::current(&s, &|_, _| true);
        let duration = Duration::from_secs(60);
        let just_before = r.start_time - duration;
        for (start, fits) in [
            (just_before, true),
            (just_before + Duration::from_nanos(1), false),
            (r.start_time, false),
            (r.end_time() - Duration::from_nanos(1), false),
            (r.end_time(), true),
        ] {
            let mut candidates = vec![0];
            s.retain_reservable(
                id,
                RunWindow::new(start, Some(duration)),
                &used,
                &mut candidates,
                None,
            );
            assert_eq!(!candidates.is_empty(), fits);
        }
    }

    #[test]
    fn invalid_reservation_windows_never_enter_the_forecast() {
        let mut s = machine(1);
        let start = SystemTime::now() + Duration::from_secs(600);
        for duration in [Duration::ZERO, Duration::MAX] {
            assert!(s
                .create_reservation("carol".into(), GpuSpec::Count(1), start, duration)
                .is_err());
        }
        assert!(s.reservations.is_empty());
    }

    #[test]
    fn recovery_recomputes_protection_and_cancel_or_disable_removes_it() {
        let mut s = machine(2);
        s.backfill.untimed_grace_secs = 0;
        s.submit_job(job(1, 100, None).build());
        let head = s.submit_job(job(2, 90, None).build()).0;
        let waiting = s.submit_job(job(1, 80, None).build()).0;
        assert_eq!(dispatch(&mut s), [1]);
        let bytes = rmp_serde::to_vec_named(&s).unwrap();
        for disabled in [true, false] {
            let mut loaded = machine(2);
            loaded.backfill.untimed_grace_secs = 0;
            loaded.apply_persisted_state(rmp_serde::from_slice(&bytes).unwrap());
            loaded.rebuild_user_jobs_index();
            assert!(dispatch(&mut loaded).is_empty());
            blocked_by(&loaded, waiting, head);
            if disabled {
                loaded.backfill.enabled = false;
            } else {
                loaded.cancel_job(head, None).unwrap();
            }
            assert_eq!(dispatch(&mut loaded), [waiting]);
        }
    }
}
