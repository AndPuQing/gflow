use anyhow::Result;
use gflow::core::job::scheduling::{
    BackfillConstraint, BackfillRole, Decision as D, PlacementBasis, QuotaResource, Scheduling,
};
use gflow::core::job::{Job, JobState, JobStateReason};
use gflow::utils::{parse_job_ids, substitute_parameters};
use gflow::{print_field, print_optional_field};
use std::borrow::Cow;
use std::path::PathBuf;
use std::time::SystemTime;

pub async fn handle_show(config_path: &Option<PathBuf>, job_ids_str: String) -> Result<()> {
    let client = gflow::create_client(config_path)?;

    let job_ids = parse_job_ids(&job_ids_str)?;

    for (index, &job_id) in job_ids.iter().enumerate() {
        if index > 0 {
            println!("\n{}", "=".repeat(80));
            println!();
        }

        let Some(job) = gflow::client::get_job_or_warn(&client, job_id).await? else {
            continue;
        };

        print_job_details(&job);
    }
    Ok(())
}

fn print_job_details(job: &Job) {
    println!("Job Details:");
    print_field!("ID", "{}", job.id);
    print_field!("State", "{} ({})", job.state, job.state.short_form());
    if let Some(scheduling) = &job.scheduling {
        if matches!(job.state, JobState::Queued | JobState::Hold) {
            print_field!("Reason", "{}", scheduling.decision);
        }
        if let Some((field, value)) = scheduling_detail(scheduling) {
            print_field!(field, "{}", value);
        }
    } else {
        print_optional_field!("Reason", job.reason, |reason| format_job_reason(reason));
    }
    print_field!("Priority", "{}", job.priority);
    if job.off_hours {
        print_field!("OffHours", "yes");
    }
    print_field!("SubmittedBy", "{}", job.submitted_by);
    if job.max_retries > 0 {
        print_field!("MaxRetries", "{}", job.max_retries);
    }
    print_optional_field!("GroupID", job.group_id);

    // Command or script
    print_optional_field!("Script", job.script, |s| s.display());
    if let Some(ref command) = job.command {
        // Check if command contains parameters
        let has_params = command.contains('{') && !job.parameters.is_empty();

        if has_params {
            print_field!("Command(template)", "{}", command);
            match substitute_parameters(command, &job.parameters) {
                Ok(substituted) => print_field!("Command(actual)", "{}", substituted),
                Err(e) => print_field!("Command(actual)", "Error: {}", e),
            }
        } else {
            print_field!("Command", "{}", command);
        }
    }

    // Parameters
    if !job.parameters.is_empty() {
        println!("\nParameters:");
        let mut params: Vec<_> = job.parameters.iter().collect();
        params.sort_by_key(|(k, _)| *k);
        for (key, value) in params {
            print_field!(key, "{}", value);
        }
    }

    // Resources
    println!("\nResources:");
    print_field!("GPUs", "{}", job.gpus);
    print_field!(
        "GPUSharing",
        "{}",
        format_gpu_sharing_mode(job.gpu_sharing_mode)
    );
    if let Some(gpu_memory_mb) = job.gpu_memory_limit_mb {
        print_field!(
            "GPUMemoryLimit",
            "{}",
            gflow::utils::format_memory(gpu_memory_mb)
        );
    }
    print_optional_field!("GPUIDs", job.gpu_ids, |ids| format_ids(ids));
    if let Some(memory_mb) = job.memory_limit_mb {
        print_field!("MemoryLimit", "{}", gflow::utils::format_memory(memory_mb));
    }
    print_optional_field!("CondaEnv", job.conda_env);

    // Working directory and run name
    println!("\nExecution:");
    print_field!("WorkingDir", "{}", job.run_dir.display());
    if let Some(shared) = &job.shared {
        print_field!("OwnerUID", "{}", shared.owner_uid);
        print_field!("Log", "{}", shared.log_path.display());
        if let Some(attempt) = &shared.attempt {
            print_field!("Attempt", "{}", attempt.number);
            if job.state == gflow::core::job::JobState::Running {
                if job.alive == Some(false) {
                    print_field!("Phase", "Detached (lease retained)");
                } else {
                    print_field!("Phase", "{:?}", attempt.phase);
                }
            }
            if shared.tmux {
                print_field!("TmuxSession", "main");
                #[cfg(target_os = "linux")]
                print_field!(
                    "TmuxSocket",
                    "{}",
                    crate::multicall::shared::socket(shared.token, job.id)
                );
            }
        }
    } else {
        print_optional_field!("TmuxSession", job.run_name);
    }
    if !job.notifications.is_empty() {
        print_field!(
            "NotifyEmail",
            "{}",
            job.notifications
                .emails
                .iter()
                .map(|email| email.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        if !job.notifications.events.is_empty() {
            print_field!(
                "NotifyOn",
                "{}",
                job.notifications
                    .events
                    .iter()
                    .map(|event| event.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
    }

    // Dependencies
    let all_deps = job.all_dependency_ids();
    if !all_deps.is_empty() || job.task_id.is_some() {
        println!("\nDependencies:");
        if !all_deps.is_empty() {
            print_field!("DependsOn", "{}", format_ids(&all_deps));
            if let Some(mode) = job.dependency_mode {
                print_field!("Mode", "{:?}", mode);
            }
            if job.auto_cancel_on_dependency_failure {
                print_field!("AutoCancel", "enabled");
            }
        }
        if let Some(task_id) = job.task_id {
            print_field!("TaskID", "{}", task_id);
        }
    }

    // Time information
    println!("\nTiming:");
    if let Some(time_limit) = job.time_limit {
        print_field!("TimeLimit", "{}", gflow::utils::format_duration(time_limit));
    }
    if let Some(submitted_at) = job.submitted_at {
        if let Some(wait_time) = job.wait_time() {
            print_field!(
                "Submitted",
                "{} (waited {})",
                format_time(submitted_at),
                gflow::utils::format_duration(wait_time)
            );
        } else {
            print_field!("Submitted", "{}", format_time(submitted_at));
        }
    }
    if let Some(started_at) = job.started_at {
        if let Some(finished_at) = job.finished_at {
            let runtime = finished_at.duration_since(started_at).ok();
            print_field!("Started", "{}", format_time(started_at));
            if let Some(rt) = runtime {
                print_field!(
                    "Finished",
                    "{} (runtime {})",
                    format_time(finished_at),
                    gflow::utils::format_duration(rt)
                );
            } else {
                print_field!("Finished", "{}", format_time(finished_at));
            }
        } else if let Ok(elapsed) = SystemTime::now().duration_since(started_at) {
            print_field!(
                "Started",
                "{} (running {} so far)",
                format_time(started_at),
                gflow::utils::format_duration(elapsed)
            );
        } else {
            print_field!("Started", "{}", format_time(started_at));
        }
    }
}

fn scheduling_detail(scheduling: &Scheduling) -> Option<(&'static str, String)> {
    let local = |secs: u64, fmt: &str| {
        let time = chrono::DateTime::from_timestamp(i64::try_from(secs).ok()?, 0)?;
        Some(time.with_timezone(&chrono::Local).format(fmt).to_string())
    };
    let memory = |mb: u64| {
        if mb.is_multiple_of(1024) {
            format!("{} GiB", mb / 1024)
        } else {
            format!("{mb} MiB")
        }
    };
    Some(match scheduling.decision {
        D::ScheduledTime { start } => ("NotBefore", local(start, "%Y-%m-%d %H:%M:%S")?),
        D::ExceedsCapacity { requested, enabled } => (
            "Capacity",
            format!("{requested} requested, {enabled} enabled"),
        ),
        D::InsufficientGpus {
            requested,
            available,
        } => {
            let mut text = format!("{requested} requested, {available} available");
            if let Some(BackfillRole::Protected {
                estimated_ready_at: Some(at),
            }) = scheduling.backfill
            {
                if let Some(estimate) = local(at, "%m/%d %H:%M") {
                    text.push_str(&format!(", estimated release {estimate}"));
                }
            }
            ("Availability", text)
        }
        D::InsufficientRam {
            requested_mb,
            available_mb,
        } => (
            "RAM",
            format!(
                "{} requested, {} available",
                memory(requested_mb),
                memory(available_mb)
            ),
        ),
        D::InsufficientVram {
            requested_mb,
            available_mb,
        } => (
            "VRAM",
            format!(
                "{} per GPU, {} on best remaining card",
                memory(requested_mb),
                memory(available_mb)
            ),
        ),
        D::GroupLimit { running, limit } => ("Group", format!("{running}/{limit} running")),
        D::QuotaReached {
            scope,
            resource,
            used,
            requested,
            limit,
        } => {
            let unit = match resource {
                QuotaResource::Jobs => "jobs",
                QuotaResource::Gpus => "GPUs",
            };
            (
                "Quota",
                format!("{scope} {unit}, {used}/{limit} used, {requested} requested"),
            )
        }
        D::Reserved {
            reservation_id,
            end,
        } => (
            "Reservation",
            format!("#{reservation_id} ends {}", local(end, "%m/%d %H:%M")?),
        ),
        D::FutureReservation {
            reservation_id,
            start,
        } => (
            "Reservation",
            format!("#{reservation_id} starts {}", local(start, "%m/%d %H:%M")?),
        ),
        D::BackfillBlocked {
            requested_secs,
            available_gap_secs,
            constraint,
            ..
        } => {
            let duration =
                |s| gflow::utils::format_duration_compact(std::time::Duration::from_secs(s));
            let text = match constraint {
                BackfillConstraint::Group => "Group limit needed by protected job".into(),
                BackfillConstraint::Quota => "Quota needed by protected job".into(),
                BackfillConstraint::Ram => "RAM needed by protected job".into(),
                BackfillConstraint::Reservation => {
                    "Combined allocation would conflict with a reservation".into()
                }
                BackfillConstraint::GpuCapacity => match available_gap_secs {
                    None => "GPU release time unknown".into(),
                    Some(0) => "No remaining gap".into(),
                    Some(secs) => {
                        let request = requested_secs
                            .map(|s| format!("{} requested", duration(s)))
                            .unwrap_or_else(|| "No time limit".into());
                        let at = local(scheduling.evaluated_at?, "%H:%M")?;
                        format!("{request}, ~{} gap at {at}", duration(secs))
                    }
                },
            };
            ("Backfill", text)
        }
        D::Selected { basis, .. } => {
            if let Some(BackfillRole::FitsGap { protected_job_id }) = scheduling.backfill {
                return Some(("Backfill", format!("Fits before #{protected_job_id}")));
            }
            let why = match basis {
                PlacementBasis::OnlyChoice => return None,
                PlacementBasis::Sequential => "Lowest eligible indices",
                PlacementBasis::Random => "Random selection",
                PlacementBasis::Topology => "Topology ordering",
                PlacementBasis::Connectivity => "Closer GPU links",
                PlacementBasis::PackShared => "Reused shared GPUs",
                PlacementBasis::PreserveLinks => "Preserved idle GPU links",
                PlacementBasis::PreserveNvlink => "Preserved an idle NVLink pair",
                PlacementBasis::Nvlink => "NVLink-connected GPUs",
                PlacementBasis::UniformOrUnknown => "Index order (uniform or unknown topology)",
            };
            ("Placement", why.into())
        }
        _ => return None,
    })
}

fn format_job_reason(reason: &JobStateReason) -> Cow<'_, str> {
    match reason {
        JobStateReason::JobHeldUser => "Held by user".into(),
        JobStateReason::WaitingForStartTime => "Waiting for scheduled start time".into(),
        JobStateReason::WaitingForDependency => "Waiting for dependency".into(),
        JobStateReason::WaitingForResources => "Waiting for resources".into(),
        JobStateReason::WaitingForGpu => "Waiting for GPU".into(),
        JobStateReason::WaitingForMemory => "Waiting for memory".into(),
        JobStateReason::WaitingForQuota => "Waiting for quota".into(),
        JobStateReason::WaitingForOffHours => "Waiting for off-hours window".into(),
        JobStateReason::CancelledByUser => "Cancelled by user".into(),
        JobStateReason::DependencyFailed(job_id) => {
            format!("Dependency job {job_id} failed").into()
        }
        JobStateReason::RunnerDetached => "Local runner disconnected".into(),
        JobStateReason::WaitingForBackfill(id) => {
            format!("Waiting to avoid delaying multi-GPU job {id}").into()
        }
        JobStateReason::SystemError(message) => format!("System error ({message})").into(),
    }
}

/// Format a slice of u32 IDs as a comma-separated string
fn format_ids(ids: &[u32]) -> String {
    ids.iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn format_gpu_sharing_mode(mode: gflow::core::job::GpuSharingMode) -> &'static str {
    match mode {
        gflow::core::job::GpuSharingMode::Exclusive => "exclusive",
        gflow::core::job::GpuSharingMode::Shared => "shared",
    }
}

fn format_time(time: SystemTime) -> String {
    use chrono::{DateTime, Local};

    let datetime: DateTime<Local> = time.into();
    datetime.format("%m/%d-%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_detail_never_invents_a_gap_or_suggests_shortening_time() {
        let gap = |available_gap_secs| {
            let scheduling = Scheduling::evaluated(
                D::BackfillBlocked {
                    blocking_job_id: 42,
                    requested_secs: Some(1200),
                    available_gap_secs,
                    constraint: BackfillConstraint::GpuCapacity,
                },
                SystemTime::now(),
                None,
            );
            scheduling_detail(&scheduling).unwrap().1
        };
        assert_eq!(gap(None), "GPU release time unknown");
        assert_eq!(gap(Some(0)), "No remaining gap");
        let timed = gap(Some(720));
        assert!(timed.starts_with("20m requested, ~12m gap at "));
        assert!(!timed.contains('\n') && !timed.contains("--time"));
        assert!(scheduling_detail(&Scheduling::status(D::RunnerOffline)).is_none());
    }
}
