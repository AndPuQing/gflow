use crate::multicall::gbatch::cli;
use anyhow::{anyhow, Context, Result};
use gflow::client::Client;
use gflow::core::job::{GpuSharingMode, Job, JobNotifications};
use lettre::message::Mailbox;

/// Validate project against configuration requirements
pub(super) fn validate_project(job: &mut Job, config: &gflow::config::Config) -> Result<()> {
    let normalized =
        gflow::utils::validate_project_policy(job.project.as_deref(), &config.projects)?;
    job.project = normalized.map(|s| s.into());
    Ok(())
}

/// Resolve project from CLI args and script args (CLI takes precedence)
pub(super) fn resolve_project(
    args: &cli::AddArgs,
    script_args: Option<&cli::AddArgs>,
) -> Option<String> {
    args.project
        .clone()
        .or_else(|| script_args.and_then(|s| s.project.clone()))
}

pub(super) fn default_per_job_notification_events() -> Vec<String> {
    vec![
        "job_completed".to_string(),
        "job_failed".to_string(),
        "job_timeout".to_string(),
        "job_cancelled".to_string(),
    ]
}

pub(super) fn resolve_job_notifications(
    args: &cli::AddArgs,
    script_args: Option<&cli::AddArgs>,
) -> Result<JobNotifications> {
    let mut emails = script_args
        .map(|s| s.notify_email.clone())
        .unwrap_or_default();
    emails.extend(args.notify_email.iter().cloned());

    if emails.is_empty() {
        return Ok(JobNotifications::default());
    }

    let events = if !args.notify_on.is_empty() {
        args.notify_on.clone()
    } else if let Some(script_args) = script_args {
        if !script_args.notify_on.is_empty() {
            script_args.notify_on.clone()
        } else {
            default_per_job_notification_events()
        }
    } else {
        default_per_job_notification_events()
    };

    let notifications = JobNotifications::normalized(emails, events);
    validate_job_notifications(&notifications)?;
    Ok(notifications)
}

pub(super) fn validate_job_notifications(notifications: &JobNotifications) -> Result<()> {
    for email in &notifications.emails {
        email
            .as_str()
            .parse::<Mailbox>()
            .map_err(|e| anyhow!("Invalid --notify-email '{}': {e}", email))?;
    }
    Ok(())
}

pub(super) fn validate_shared_requires_gpu_memory(job: &Job) -> Result<()> {
    if job.gpu_sharing_mode == GpuSharingMode::Shared && job.gpu_memory_limit_mb.is_none() {
        anyhow::bail!(
            "Shared jobs must set a GPU memory limit. Use --gpu-memory (alias: --max-gpu-mem) with --shared."
        );
    }
    Ok(())
}

pub(super) async fn resolve_dependency(
    depends_on: Option<&str>,
    client: &Client,
) -> Result<Option<u32>> {
    match depends_on {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(anyhow!("Dependency value cannot be empty"));
            }

            // Check if it's a shorthand expression
            if trimmed.starts_with('@') {
                let username = client.current_username();
                let resolved_id = client
                    .resolve_dependency(&username, trimmed)
                    .await
                    .with_context(|| format!("Failed to resolve dependency '{}'", trimmed))?;
                Ok(Some(resolved_id))
            } else {
                // Parse as numeric job ID
                let parsed = trimmed
                    .parse::<u32>()
                    .map_err(|_| anyhow!("Invalid dependency value: {trimmed}"))?;
                Ok(Some(parsed))
            }
        }
    }
}

/// Parse comma-separated dependency list with @ syntax support
/// Examples: "123,456,@", "@,@~1,789"
pub(super) async fn parse_dependency_list(deps_str: &str, client: &Client) -> Result<Vec<u32>> {
    let mut resolved_deps = Vec::new();
    let username = client.current_username();

    for dep in deps_str.split(',') {
        let trimmed = dep.trim();
        if trimmed.is_empty() {
            continue;
        }

        let dep_id = if trimmed.starts_with('@') {
            // Resolve shorthand
            client
                .resolve_dependency(&username, trimmed)
                .await
                .with_context(|| format!("Failed to resolve dependency '{}'", trimmed))?
        } else {
            // Parse as numeric ID
            trimmed
                .parse::<u32>()
                .with_context(|| format!("Invalid dependency ID: {}", trimmed))?
        };

        resolved_deps.push(dep_id);
    }

    if resolved_deps.is_empty() {
        anyhow::bail!("Dependency list cannot be empty");
    }

    Ok(resolved_deps)
}
