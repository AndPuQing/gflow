use anyhow::Result;
use gflow::client::Client;
use gflow::core::info::DaemonStatus;

fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if days > 0 {
        format!("{days}d{hours}h{minutes}m{seconds}s")
    } else if hours > 0 {
        format!("{hours}h{minutes}m{seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn print_daemon_summary(status: &DaemonStatus) {
    println!("Version:   {}", status.version);
    println!("PID:       {}", status.pid);
    println!("Uptime:    {}", format_uptime(status.uptime_secs));
    println!("Executor:  {}", status.executor);
    println!(
        "GPUs:      {} total, {} available",
        status.gpu_total, status.gpu_available
    );
}

pub async fn handle_status(config_path: &Option<std::path::PathBuf>) -> Result<()> {
    let client = gflow::create_client_or_default(config_path)?;
    #[cfg(target_os = "linux")]
    if let Some(queue) = client.queue {
        println!(
            "Shared queue: {} (UID {})",
            crate::multicall::shared::username(queue.owner),
            queue.owner
        );
        let is_owner = queue.owner == crate::multicall::shared::uid();
        let daemon_ready = match client.is_ready().await {
            Ok(true) => {
                println!("Status: Running");
                if is_owner && super::systemd::active_managed().unwrap_or(false) {
                    println!(
                        "Hosting: systemd user service ({}), local GPU leases.",
                        super::systemd::SYSTEMD_UNIT
                    );
                    if super::systemd::unit_uses_legacy_format().unwrap_or(false) {
                        println!(
                            "Note: {} uses an older unit format; run 'gflowd service install --share' when convenient to refresh it.",
                            super::systemd::SYSTEMD_UNIT
                        );
                    }
                } else if is_owner && super::systemd::active_transient().unwrap_or(false) {
                    if let Some(pid) = super::lifecycle::direct_daemon_pid() {
                        println!(
                            "Hosting: systemd transient service ({}, PID {pid}), local GPU leases.",
                            super::systemd::SYSTEMD_TRANSIENT_UNIT
                        );
                    } else {
                        println!(
                            "Hosting: systemd transient service ({}), local GPU leases.",
                            super::systemd::SYSTEMD_TRANSIENT_UNIT
                        );
                    }
                } else if is_owner {
                    if let Some(pid) = super::lifecycle::direct_daemon_pid() {
                        println!("Hosting: direct process (PID {pid}), local GPU leases.");
                    } else {
                        println!("Hosting: user process, local GPU leases.");
                    }
                } else {
                    println!("Hosting: user process, local GPU leases.");
                }
                print_daemon_summary(&client.get_daemon_status().await?);
                true
            }
            Ok(false) => {
                println!("Status: Recovering (not ready to accept jobs)");
                false
            }
            Err(error) => return Err(error),
        };
        let runner_state = crate::multicall::shared::runner::probe(queue).await;
        match runner_state {
            crate::multicall::shared::runner::RunnerState::Running(
                crate::multicall::shared::runner::RunnerHosting::SystemdTransient,
            ) => println!("Local runner: Running (systemd transient service)"),
            crate::multicall::shared::runner::RunnerState::Running(
                crate::multicall::shared::runner::RunnerHosting::Detached,
            ) => println!("Local runner: Running (detached process)"),
            crate::multicall::shared::runner::RunnerState::NotRunning => {
                println!("Local runner: Not running");
                let has_local = crate::multicall::shared::runner::has_local_leases(queue);
                let has_active = if has_local {
                    true
                } else if daemon_ready {
                    client
                        .list_jobs_with_query(
                            None,
                            Some(crate::multicall::shared::username(
                                crate::multicall::shared::uid(),
                            )),
                            None,
                            None,
                            None,
                            None,
                        )
                        .await
                        .ok()
                        .is_some_and(|jobs| jobs.iter().any(|j| !j.state.is_final()))
                } else {
                    false
                };
                if has_active {
                    let recovery_cmd = if is_owner {
                        "gflowd up --share".to_string()
                    } else {
                        format!(
                            "gflowd join {}",
                            crate::multicall::shared::username(queue.owner)
                        )
                    };
                    println!(
                        "Hint: active jobs detected; run '{recovery_cmd}' to reconnect your local runner."
                    );
                }
            }
        }
        return Ok(());
    }

    // systemd user service takes priority.
    if super::systemd::active_managed().unwrap_or(false) {
        match client.get_health().await {
            Ok(health) if health.is_success() => {
                println!("Status: Running");
                println!(
                    "Hosting: systemd user service ({}).",
                    super::systemd::SYSTEMD_UNIT
                );
                if super::systemd::unit_uses_legacy_format().unwrap_or(false) {
                    println!(
                        "Note: {} uses an older unit format; run 'gflowd service install' when convenient to refresh it.",
                        super::systemd::SYSTEMD_UNIT
                    );
                }
                print_daemon_summary(&fetch_summary(&client).await);
            }
            Ok(_) => {
                println!("Status: Unhealthy");
                eprintln!("The gflowd daemon responded to the health check but is not healthy.");
            }
            Err(e) => {
                println!("Status: Not Running");
                eprintln!("Failed to connect to gflowd daemon: {e}");
            }
        }
        return Ok(());
    }

    if super::systemd::active_transient().unwrap_or(false) {
        match client.get_health().await {
            Ok(health) if health.is_success() => {
                println!("Status: Running");
                if let Some(pid) = super::lifecycle::direct_daemon_pid() {
                    println!(
                        "Hosting: systemd transient service ({}, PID {pid}).",
                        super::systemd::SYSTEMD_TRANSIENT_UNIT
                    );
                } else {
                    println!(
                        "Hosting: systemd transient service ({}).",
                        super::systemd::SYSTEMD_TRANSIENT_UNIT
                    );
                }
                print_daemon_summary(&fetch_summary(&client).await);
            }
            Ok(_) => {
                println!("Status: Unhealthy");
                eprintln!("The gflowd daemon responded to the health check but is not healthy.");
            }
            Err(e) => {
                println!("Status: Not Running");
                eprintln!("Failed to connect to gflowd daemon: {e}");
            }
        }
        return Ok(());
    }

    // Direct (flock/pidfile) mode.
    if let Some(pid) = super::lifecycle::direct_daemon_pid() {
        match client.get_health().await {
            Ok(health) if health.is_success() => {
                println!("Status: Running");
                println!(
                    "The gflowd daemon is running as a direct process (PID {}).",
                    pid
                );
                print_daemon_summary(&fetch_summary(&client).await);
            }
            Ok(_) => {
                println!("Status: Unhealthy");
                eprintln!("The gflowd daemon responded to the health check but is not healthy.");
            }
            Err(e) => {
                println!("Status: Not Running");
                eprintln!("Failed to connect to gflowd daemon: {e}");
            }
        }
        return Ok(());
    }

    if !super::host::legacy_tmux_running() {
        println!("Status: Not running");
        println!("The gflowd daemon is not running.");
        return Ok(());
    }

    match client.get_health().await {
        Ok(health) => {
            if health.is_success() {
                println!("Status: Running");
                println!(
                    "Hosting: legacy tmux session '{}' (run 'gflowd reload' to migrate without interrupting jobs).",
                    super::TMUX_SESSION_NAME
                );
                print_daemon_summary(&fetch_summary(&client).await);
            } else {
                println!("Status: Unhealthy");
                eprintln!("The gflowd daemon responded to the health check but is not healthy.");
            }
        }
        Err(e) => {
            println!("Status: Not Running");
            eprintln!("Failed to connect to gflowd daemon: {e}");
        }
    }
    Ok(())
}

/// Best-effort fetch of the rich daemon summary. Falls back to a placeholder
/// struct if the daemon is an older version without `GET /status`.
async fn fetch_summary(client: &Client) -> DaemonStatus {
    match client.get_daemon_status().await {
        Ok(status) => status,
        Err(_) => DaemonStatus {
            version: gflow::build_info::version()
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
            pid: 0,
            uptime_secs: 0,
            executor: String::new(),
            gpu_total: 0,
            gpu_available: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_uptime_variants() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(59), "59s");
        assert_eq!(format_uptime(90), "1m30s");
        assert_eq!(format_uptime(3600), "1h0m0s");
        assert_eq!(format_uptime(3630), "1h0m30s");
        assert_eq!(format_uptime(3661), "1h1m1s");
        assert_eq!(format_uptime(86_400), "1d0h0m0s");
        assert_eq!(format_uptime(93_383), "1d1h56m23s");
    }
}
