//! Evidence captured at the admission or placement decision, never a second
//! scheduling pass. The legacy job reason remains a projection for old clients.
use super::{JobRuntime, JobSpec, JobState, JobStateReason};
use crate::core::{gpu_allocation::GpuAllocationStrategy, quota::QuotaScope};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackfillConstraint {
    GpuCapacity,
    Reservation,
    Ram,
    Group,
    Quota,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementBasis {
    OnlyChoice,
    Sequential,
    Random,
    Connectivity,
    PackShared,
    PreserveLinks,
    PreserveNvlink,
    Nvlink,
    Topology,
    UniformOrUnknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuotaResource {
    Jobs,
    Gpus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "code", content = "detail", rename_all = "snake_case")]
pub enum Decision {
    Held,
    ScheduledTime {
        start: u64,
    },
    Dependency {
        job_id: Option<u32>,
    },
    OffHours,
    RunnerOffline,
    ExceedsCapacity {
        requested: u32,
        enabled: u32,
    },
    GroupLimit {
        running: usize,
        limit: usize,
    },
    QuotaReached {
        scope: QuotaScope,
        resource: QuotaResource,
        used: u64,
        requested: u64,
        limit: u64,
    },
    Reserved {
        reservation_id: u32,
        end: u64,
    },
    FutureReservation {
        reservation_id: u32,
        start: u64,
    },
    InsufficientGpus {
        requested: u32,
        available: u32,
    },
    InsufficientVram {
        requested_mb: u64,
        available_mb: u64,
    },
    InsufficientRam {
        requested_mb: u64,
        available_mb: u64,
    },
    BackfillBlocked {
        blocking_job_id: u32,
        requested_secs: Option<u64>,
        /// None means an untimed occupant, zero an elapsed window.
        available_gap_secs: Option<u64>,
        constraint: BackfillConstraint,
    },
    GpuStateUnknown,
    GpuThreshold,
    DispatchDeferred,
    Selected {
        strategy: GpuAllocationStrategy,
        candidates: usize,
        basis: PlacementBasis,
    },
}

/// One-based consideration order in this pass, not a forecast of start order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rank {
    pub position: usize,
    pub priority: u8,
    pub time_bonus: u32,
    /// Exact key used within a priority band, scaled to 0..=1_000_000_000.
    pub fair_share_score: Option<u64>,
}

/// The plan in effect when this job was considered. Estimates never free a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum BackfillRole {
    Protected { estimated_ready_at: Option<u64> },
    FitsGap { protected_job_id: u32 },
    SpareCapacity { protected_job_id: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Scheduling {
    #[serde(flatten, serialize_with = "serialize_decision")]
    #[schemars(with = "DecisionView")]
    pub decision: Decision,
    /// UTC Unix seconds. Explicit holds, dependencies and live status have no pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluated_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<Rank>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backfill: Option<BackfillRole>,
}

#[derive(Serialize, JsonSchema)]
struct DecisionView {
    #[serde(flatten)]
    decision: Decision,
    summary: String,
}

// Only materialize prose at the output boundary. Input summaries are ignored.
fn serialize_decision<S: Serializer>(
    decision: &Decision,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    DecisionView {
        decision: *decision,
        summary: decision.to_string(),
    }
    .serialize(serializer)
}

pub(crate) fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Scheduling {
    pub(crate) fn status(decision: Decision) -> Self {
        Self {
            decision,
            evaluated_at: None,
            rank: None,
            backfill: None,
        }
    }

    pub(crate) fn evaluated(decision: Decision, now: SystemTime, rank: Option<Rank>) -> Self {
        Self {
            decision,
            evaluated_at: Some(unix_secs(now)),
            rank,
            backfill: None,
        }
    }

    /// These jobs never enter the ready heap. Use the existing readiness
    /// result, without evaluating a dependency graph on each inspection.
    pub(super) fn explicit(spec: &JobSpec, rt: &JobRuntime) -> Option<Self> {
        let decision = match (rt.state, rt.reason.as_deref()) {
            (JobState::Hold, _) => Decision::Held,
            (JobState::Queued, Some(JobStateReason::WaitingForStartTime)) => {
                Decision::ScheduledTime {
                    start: unix_secs(spec.scheduled_at?),
                }
            }
            (JobState::Queued, Some(JobStateReason::WaitingForDependency)) => {
                let job_id = match spec.depends_on_ids.as_slice() {
                    [] => spec.depends_on,
                    [id] if spec.depends_on.is_none_or(|legacy| legacy == *id) => Some(*id),
                    _ => None,
                };
                Decision::Dependency { job_id }
            }
            _ => return None,
        };
        Some(Self::status(decision))
    }
}

impl JobRuntime {
    pub(crate) fn record_decision(&mut self, result: Scheduling) {
        let legacy = result.decision.legacy_reason();
        if self.reason.as_deref() != legacy.as_ref() {
            self.reason = legacy.map(Box::new);
        }
        // Reuse the allocation for jobs that remain queued over many passes.
        if let Some(previous) = &mut self.scheduling {
            **previous = result;
        } else {
            self.scheduling = Some(Box::new(result));
        }
    }

    pub(crate) fn invalidate_decision(&mut self) {
        if self.scheduling.take().is_some() {
            self.reason = None;
        }
    }
}

impl Decision {
    fn legacy_reason(self) -> Option<JobStateReason> {
        use JobStateReason as R;
        Some(match self {
            Self::Held | Self::Selected { .. } => return None,
            Self::ScheduledTime { .. } => R::WaitingForStartTime,
            Self::Dependency { .. } => R::WaitingForDependency,
            Self::OffHours => R::WaitingForOffHours,
            Self::RunnerOffline => R::RunnerDetached,
            Self::InsufficientRam { .. } => R::WaitingForMemory,
            Self::GroupLimit { .. } => R::WaitingForResources,
            Self::QuotaReached { .. } => R::WaitingForQuota,
            Self::BackfillBlocked {
                blocking_job_id, ..
            } => R::WaitingForBackfill(blocking_job_id),
            _ => R::WaitingForGpu,
        })
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Held => f.write_str("Held"),
            Self::ScheduledTime { start } => {
                if let Some(time) = i64::try_from(start)
                    .ok()
                    .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                {
                    write!(
                        f,
                        "Starts {}",
                        time.with_timezone(&chrono::Local).format("%H:%M")
                    )
                } else {
                    f.write_str("Scheduled")
                }
            }
            Self::Dependency { job_id: Some(id) } => write!(f, "After #{id}"),
            Self::Dependency { job_id: None } => f.write_str("Dependencies"),
            Self::OffHours => f.write_str("Off-hours"),
            Self::RunnerOffline => f.write_str("Runner offline"),
            Self::ExceedsCapacity { enabled: 0, .. } => f.write_str("No GPUs enabled"),
            Self::ExceedsCapacity { enabled: 1, .. } => f.write_str("Exceeds 1 GPU"),
            Self::ExceedsCapacity { enabled, .. } => write!(f, "Exceeds {enabled} GPUs"),
            Self::GroupLimit { .. } => f.write_str("Group limit"),
            Self::QuotaReached { .. } => f.write_str("Quota reached"),
            Self::Reserved { .. } => f.write_str("Reserved GPUs"),
            Self::FutureReservation { .. } => f.write_str("Hits reservation"),
            Self::InsufficientGpus {
                requested,
                available,
            } => match requested.saturating_sub(available) {
                1 => f.write_str("1 GPU short"),
                n => write!(f, "{n} GPUs short"),
            },
            Self::InsufficientVram { .. } => f.write_str("VRAM short"),
            Self::InsufficientRam { .. } => f.write_str("RAM short"),
            Self::BackfillBlocked {
                blocking_job_id, ..
            } => write!(f, "May delay #{blocking_job_id}"),
            Self::GpuStateUnknown => f.write_str("GPU check error"),
            Self::GpuThreshold => f.write_str("GPU load limit"),
            Self::DispatchDeferred => f.write_str("Dispatch deferred"),
            Self::Selected { .. } => f.write_str("GPUs selected"),
        }
    }
}
