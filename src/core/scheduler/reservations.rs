use super::backfill::Occupancy;
use super::*;
use crate::core::job::scheduling::{unix_secs, Decision};
use crate::core::reservation::GpuSpec;

/// A job occupies the same physical devices for its entire half-open interval.
/// An unknown end (including a time overflow) cannot prove a gap is safe.
#[derive(Clone, Copy)]
pub(super) struct RunWindow {
    start: SystemTime,
    end: Option<SystemTime>,
}

impl RunWindow {
    pub(super) fn new(start: SystemTime, limit: Option<Duration>) -> Self {
        Self {
            start,
            end: limit.and_then(|d| start.checked_add(d)),
        }
    }

    /// A point check for the current admission rules, before forecasting.
    pub(super) fn at(start: SystemTime) -> Self {
        Self {
            start,
            end: Some(start),
        }
    }

    pub(super) fn projected(
        now: SystemTime,
        by: Option<SystemTime>,
        limit: Option<Duration>,
    ) -> Self {
        Self::new(by.unwrap_or(now).max(now), by.and(limit))
    }

    fn conflict(self, r: &GpuReservation) -> Decision {
        if r.start_time > self.start {
            Decision::FutureReservation {
                reservation_id: r.id,
                start: unix_secs(r.start_time),
            }
        } else {
            Decision::Reserved {
                reservation_id: r.id,
                end: unix_secs(r.end_time()),
            }
        }
    }

    fn overlaps(self, r: &GpuReservation) -> bool {
        matches!(
            r.status,
            ReservationStatus::Pending | ReservationStatus::Active
        ) && (r.is_active(self.start)
            || (r.start_time > self.start && self.end.is_none_or(|end| r.start_time < end)))
    }
}

impl Scheduler {
    pub fn create_reservation(
        &mut self,
        user: CompactString,
        gpu_spec: crate::core::reservation::GpuSpec,
        start_time: std::time::SystemTime,
        duration: std::time::Duration,
    ) -> anyhow::Result<u32> {
        use crate::core::conflict;
        use crate::core::reservation::{GpuReservation, ReservationStatus};

        // Validate GPU spec
        let total_gpus = self.gpu_slots_count() as u32;
        let gpu_count = gpu_spec.count();

        if gpu_count == 0 {
            anyhow::bail!("GPU count must be greater than 0");
        }
        if gpu_count > total_gpus {
            anyhow::bail!(
                "Requested {} GPUs but only {} GPUs available",
                gpu_count,
                total_gpus
            );
        }

        // Validate GPU indices if specified
        if let Some(indices) = gpu_spec.indices() {
            for &idx in indices {
                if idx >= total_gpus {
                    anyhow::bail!(
                        "GPU index {} is out of range (available: 0-{})",
                        idx,
                        total_gpus - 1
                    );
                }
            }
        }

        // Validate start time (not in past)
        let now = std::time::SystemTime::now();
        if start_time < now {
            anyhow::bail!("Start time cannot be in the past");
        }

        // Check for conflicts using pure functions
        anyhow::ensure!(!duration.is_zero(), "Reservation duration must be positive");
        let end_time = start_time
            .checked_add(duration)
            .ok_or_else(|| anyhow::anyhow!("Reservation end time is out of range"))?;
        let state = conflict::collect_reservation_state(&self.reservations, start_time, end_time);
        conflict::check_reservation_conflict(&gpu_spec, &state, total_gpus)?;

        // Create reservation
        let id = self.next_reservation_id;
        self.next_reservation_id = self.next_reservation_id.checked_add(1).ok_or_else(|| {
            anyhow::anyhow!("next_reservation_id overflowed: too many reservations created")
        })?;

        let reservation = GpuReservation {
            id,
            user,
            gpu_spec,
            start_time,
            duration,
            status: ReservationStatus::Pending,
            created_at: now,
            cancelled_at: None,
        };

        self.reservations.push(reservation);

        // Sort reservations by start_time for efficient queries
        self.reservations.sort_by_key(|r| r.start_time);

        Ok(id)
    }

    /// Get a reservation by ID
    pub fn get_reservation(&self, id: u32) -> Option<&GpuReservation> {
        self.reservations.iter().find(|r| r.id == id)
    }

    /// Get a mutable reservation by ID
    pub fn get_reservation_mut(&mut self, id: u32) -> Option<&mut GpuReservation> {
        self.reservations.iter_mut().find(|r| r.id == id)
    }

    /// Cancel a reservation
    pub fn cancel_reservation(&mut self, id: u32) -> anyhow::Result<()> {
        use crate::core::reservation::ReservationStatus;

        let reservation = self
            .get_reservation_mut(id)
            .ok_or_else(|| anyhow::anyhow!("Reservation {} not found", id))?;

        match reservation.status {
            ReservationStatus::Completed => {
                anyhow::bail!("Cannot cancel completed reservation");
            }
            ReservationStatus::Cancelled => {
                anyhow::bail!("Reservation already cancelled");
            }
            ReservationStatus::Pending | ReservationStatus::Active => {
                reservation.status = ReservationStatus::Cancelled;
                reservation.cancelled_at = Some(std::time::SystemTime::now());
                Ok(())
            }
        }
    }

    /// List reservations with optional filters
    pub fn list_reservations(
        &self,
        user_filter: Option<&str>,
        status_filter: Option<ReservationStatus>,
        active_only: bool,
    ) -> Vec<&GpuReservation> {
        let now = std::time::SystemTime::now();

        self.reservations
            .iter()
            .filter(|r| {
                // User filter
                if let Some(user) = user_filter {
                    if r.user != user {
                        return false;
                    }
                }

                // Status filter
                if let Some(status) = status_filter {
                    if r.status != status {
                        return false;
                    }
                }

                // Active only filter
                !(active_only && !r.is_active(now))
            })
            .collect()
    }

    /// Update reservation statuses based on current time and remove completed/cancelled ones
    pub fn update_reservation_statuses(&mut self) {
        use crate::core::reservation::ReservationStatus;

        let now = std::time::SystemTime::now();

        // Update statuses
        for reservation in &mut self.reservations {
            reservation.update_status(now);
        }

        // Remove completed/cancelled reservations immediately
        self.reservations.retain(|r| {
            matches!(
                r.status,
                ReservationStatus::Pending | ReservationStatus::Active
            )
        });
    }

    /// Get currently active reservations
    pub fn get_active_reservations(&self) -> Vec<&GpuReservation> {
        use crate::core::reservation::ReservationStatus;

        let now = std::time::SystemTime::now();

        self.reservations
            .iter()
            .filter(|r| r.status == ReservationStatus::Active && r.is_active(now))
            .collect()
    }

    /// Apply identical booking rules to an immediate launch and to the
    /// projected start of the protected job. A proposed long loan may also
    /// be included when checking the latter, before it owns any devices.
    pub(super) fn retain_reservable(
        &self,
        id: u32,
        window: RunWindow,
        used: &Occupancy,
        candidates: &mut Vec<u32>,
        loan: Option<(u32, &[u32])>,
    ) -> Option<Decision> {
        if self.reservations.is_empty() || candidates.is_empty() {
            return None;
        }
        let (spec, rt) = self.get_job_parts(id).expect("queued job");
        let user = spec.submitted_by.as_str();
        let bookings: Vec<_> = self
            .reservations
            .iter()
            .filter(|r| window.overlaps(r))
            .collect();
        let mut own_indices = HashSet::new();
        let mut own_count = 0;
        let mut check_counts = false;
        let mut own = None;
        let mut conflict = None;
        for r in &bookings {
            if r.user == user {
                // Preserve the existing owner's limits at job start. Their
                // own later booking does not prevent them from starting now.
                if r.is_active(window.start) {
                    own = Some(*r);
                    match &r.gpu_spec {
                        GpuSpec::Indices(ids) => own_indices.extend(ids.iter().copied()),
                        GpuSpec::Count(n) => own_count += n,
                    }
                }
            } else {
                match &r.gpu_spec {
                    GpuSpec::Indices(ids) => {
                        candidates.retain(|gpu| !ids.contains(gpu));
                        if candidates.len() < rt.gpus as usize && conflict.is_none() {
                            conflict = Some(window.conflict(r));
                        }
                    }
                    GpuSpec::Count(_) => check_counts = true,
                }
            }
        }
        if !own_indices.is_empty() {
            candidates.retain(|gpu| own_indices.contains(gpu));
        } else if own_count > 0 && rt.gpus > own_count {
            candidates.clear();
        }
        if candidates.len() < rt.gpus as usize {
            return conflict.or_else(|| own.map(|r| window.conflict(r)));
        }
        if !check_counts {
            return None;
        }

        // Reservations are ordered by start. Capacity can tighten only at
        // the job start or a booking start. Disjoint bookings never add up.
        let loan = loan.map(|(extra, ids)| {
            let (owner, job) = self.get_job_parts(extra).expect("proposed loan");
            (
                &owner.submitted_by,
                ids,
                RunWindow::new(SystemTime::now(), job.time_limit).end,
            )
        });
        let mut active: Vec<&GpuReservation> = Vec::new();
        for r in bookings {
            let at = window.start.max(r.start_time);
            active.retain(|other| other.end_time() > at);
            active.push(r);
            let mut demand = HashMap::<&str, u32>::new();
            let mut fixed = HashSet::new();
            for other in &active {
                match &other.gpu_spec {
                    GpuSpec::Indices(ids) => fixed.extend(ids.iter().copied()),
                    GpuSpec::Count(n) if other.user != user => {
                        *demand.entry(&other.user).or_default() += n;
                    }
                    _ => {}
                }
            }
            if demand.is_empty() {
                continue;
            }
            let mut free: HashSet<_> = used
                .eligible_indices(self)
                .filter(|gpu| !fixed.contains(gpu))
                .collect();
            // A device already used by a booking owner satisfies one unit
            // of that owner's demand. Shared occupants count only once.
            let mut charge = |owner: &str, ids: &[u32]| {
                for gpu in ids {
                    if free.remove(gpu) {
                        if let Some(n) = demand.get_mut(owner).filter(|n| **n > 0) {
                            *n -= 1;
                            candidates.retain(|other| other != gpu);
                        }
                    }
                }
            };
            for running in used.occupants_at(at) {
                let (owner, job) = self.get_job_parts(running).expect("running job");
                charge(
                    &owner.submitted_by,
                    job.gpu_ids.as_deref().unwrap_or_default(),
                );
            }
            if let Some((owner, ids, end)) = loan {
                if end.is_none_or(|end| end > at) {
                    charge(owner, ids);
                }
            }
            let needed = demand.values().copied().sum::<u32>() as usize;
            let mut spare = free.len().saturating_sub(needed);
            if spare < rt.gpus as usize {
                // Sharing an already occupied GPU spends no extra card.
                candidates.retain(|gpu| {
                    if !free.contains(gpu) {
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
                return Some(window.conflict(r));
            }
        }
        None
    }

    /// Reorder candidate GPU indices according to configured allocation strategy.
    pub(super) fn reorder_usable_gpus(&self, job_id: u32, usable_gpus: &mut [u32]) {
        match self.gpu_allocation_strategy {
            GpuAllocationStrategy::Sequential | GpuAllocationStrategy::Topology => {
                usable_gpus.sort_unstable();
            }
            GpuAllocationStrategy::Random => {
                let time_seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() ^ ((d.subsec_nanos() as u64) << 32))
                    .unwrap_or(0);
                let seed = time_seed ^ ((job_id as u64) << 32) ^ (self.next_job_id as u64);

                usable_gpus.sort_unstable_by_key(|gpu| {
                    splitmix64(seed ^ ((*gpu as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)))
                });
            }
        }
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
