use super::systemd::UnitMode;
use anyhow::{bail, Result};
use clap_verbosity_flag::Verbosity;
use std::time::Duration;

fn has_daemon_overrides(args: &super::super::cli::DaemonOverrideArgs) -> bool {
    args.gpus.is_some()
        || args.gpu_allocation_strategy.is_some()
        || args.gpu_poll_interval_secs.is_some()
}

async fn wait_for_ready(
    client: &gflow::client::Client,
    shared: bool,
    expected_pid: Option<u32>,
) -> bool {
    for _ in 0..50 {
        if shared {
            if client.is_ready().await.unwrap_or(false) {
                return true;
            }
        } else if let Some(pid) = expected_pid {
            if client.get_health_with_pid().await.ok().flatten() == Some(pid) {
                return true;
            }
        } else if client.get_health().await.is_ok_and(|s| s.is_success()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

pub async fn handle_reload(
    config_path: &Option<std::path::PathBuf>,
    daemon_overrides: super::super::cli::DaemonOverrideArgs,
    verbosity: Verbosity,
    shared: bool,
) -> Result<()> {
    let start_options =
        super::DaemonStartOptions::from_overrides(config_path, &daemon_overrides, verbosity);
    super::validate_daemon_startup_config(config_path, &start_options)?;
    let client = gflow::create_client_or_default(config_path)?;
    let expected_mode = if shared {
        UnitMode::Shared
    } else {
        UnitMode::Personal
    };

    if super::systemd::active_managed().unwrap_or(false) {
        let _ = super::host::ensure_systemd_mode_matches(expected_mode)?;
        if has_daemon_overrides(&daemon_overrides) {
            eprintln!(
                "Note: systemd service flags are managed via 'gflowd service install';                  CLI overrides are not applied on reload."
            );
        }
        println!("Preparing old daemon for reload...");
        super::systemd::kill_main_sigusr2()?;
        let mut exited = false;
        for _ in 0..50 {
            if !super::systemd::is_active().unwrap_or(false)
                && !super::lifecycle::daemon_lock_held()
            {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !exited {
            bail!(
                "Old gflowd systemd instance did not exit within 5s after SIGUSR2;                  refusing to start a replacement."
            );
        }
        println!("Starting new daemon instance...");
        super::systemd::start()?;
        println!("Verifying new daemon...");
        if !wait_for_ready(&client, shared, None).await {
            tracing::warn!("Could not confirm new daemon responsiveness within 10s");
        }
        println!("gflowd reloaded successfully.");
        return Ok(());
    }

    if super::systemd::active_transient().unwrap_or(false) {
        println!("Preparing old daemon for reload...");
        super::systemd::kill_transient_sigusr2()?;
        let mut exited = false;
        for _ in 0..50 {
            if !super::systemd::active_transient().unwrap_or(false)
                && !super::lifecycle::daemon_lock_held()
            {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !exited {
            bail!(
                "Old gflowd transient instance did not exit within 5s after SIGUSR2;                  refusing to start a replacement."
            );
        }
        println!("Starting new daemon instance...");
        let new_pid = super::up::start_daemon_auto(&start_options, shared)?;
        println!("Verifying new daemon...");
        if !wait_for_ready(&client, shared, Some(new_pid)).await {
            tracing::warn!(
                "Could not confirm new daemon (PID {}) responsiveness within 10s",
                new_pid
            );
        }
        println!("gflowd reloaded successfully.");
        return Ok(());
    }

    if let Some(old_pid) = super::lifecycle::direct_daemon_pid() {
        if !super::lifecycle::verify_before_signal(old_pid) {
            super::lifecycle::remove_daemon_lock();
            bail!("gflowd is not running (stale lock cleaned up).");
        }
        println!("Preparing old daemon for reload...");
        tracing::info!(
            "Signaling old daemon (PID {}) to save state and exit",
            old_pid
        );
        let _ = gflow::platform::process::signal_pid(old_pid as i32, libc::SIGUSR2);

        let mut exited = false;
        for _ in 0..50 {
            if !super::lifecycle::daemon_lock_held() && !super::lifecycle::process_alive(old_pid) {
                tracing::info!("Old daemon has saved state and exited");
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !exited {
            bail!(
                "Old gflowd (PID {}) did not release its lock within 5s after SIGUSR2;                  refusing to start a colliding replacement.",
                old_pid
            );
        }

        println!("Starting new daemon instance...");
        let new_pid = super::up::start_daemon_direct(&start_options, shared)?;
        println!("Verifying new daemon...");
        if !wait_for_ready(&client, shared, Some(new_pid)).await {
            tracing::warn!(
                "Could not confirm new daemon (PID {}) responsiveness within 10s",
                new_pid
            );
        }
        println!("gflowd reloaded successfully.");
        return Ok(());
    }

    if super::host::legacy_tmux_running() {
        if shared {
            bail!(
                "gflowd is running in a legacy tmux session ('{}'). \
                 Run 'gflowd restart' to migrate to shared hosting.",
                super::TMUX_SESSION_NAME
            );
        }
        let Some(old_pid) = client
            .get_health_with_pid()
            .await
            .ok()
            .flatten()
            .filter(|pid| *pid != std::process::id())
        else {
            bail!(
                "Could not query PID from legacy tmux session '{}' via /health; \
                 run 'gflowd restart' to migrate.",
                super::TMUX_SESSION_NAME
            );
        };
        println!(
            "Migrating legacy tmux-hosted gflowd ('{}', PID {})...",
            super::TMUX_SESSION_NAME,
            old_pid
        );
        let _ = gflow::platform::process::signal_pid(old_pid as i32, libc::SIGUSR2);

        let mut exited = false;
        for _ in 0..50 {
            if !super::lifecycle::process_alive(old_pid) {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !exited {
            bail!(
                "Legacy tmux daemon (PID {}) did not exit within 5s after SIGUSR2; \
                 run 'gflowd restart' to replace it.",
                old_pid
            );
        }
        let _ = super::host::stop_legacy_tmux();

        println!("Starting new daemon instance...");
        let new_pid = super::up::start_daemon_auto(&start_options, false)?;
        println!("Verifying new daemon...");
        if !wait_for_ready(&client, false, Some(new_pid)).await {
            tracing::warn!(
                "Could not confirm new daemon (PID {}) responsiveness within 10s",
                new_pid
            );
        }
        println!("gflowd reloaded successfully.");
        return Ok(());
    }

    bail!("gflowd is not running. Start it with 'gflowd up'.")
}
