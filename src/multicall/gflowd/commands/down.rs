use anyhow::Result;
use std::time::Duration;

pub async fn handle_down() -> Result<()> {
    // systemd user service takes priority when installed and active.
    if super::systemd::active_managed().unwrap_or(false) {
        super::systemd::stop()?;
        println!("gflowd stopped.");
        return Ok(());
    }

    if super::systemd::active_transient().unwrap_or(false) {
        return stop_transient().await;
    }

    if super::lifecycle::direct_daemon_pid().is_some() {
        return stop_direct().await;
    }

    if super::host::stop_legacy_tmux()? {
        println!("gflowd stopped.");
        return Ok(());
    }

    println!("gflowd is not running.");
    Ok(())
}

pub(super) async fn stop_transient() -> Result<()> {
    super::systemd::stop_transient()?;
    for _ in 0..50 {
        if !super::lifecycle::daemon_lock_held() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    super::lifecycle::remove_daemon_lock();
    println!("gflowd stopped.");
    Ok(())
}

pub(super) async fn stop_direct() -> Result<()> {
    // Direct (flock/pidfile) mode.
    if let Some(pid) = super::lifecycle::direct_daemon_pid() {
        // Re-verify identity immediately before signalling so a PID that was
        // recycled to an unrelated process since the liveness probe is never
        // signalled (flock auto-released on crash; identity check on reuse).
        if !super::lifecycle::verify_before_signal(pid) {
            super::lifecycle::remove_daemon_lock();
            println!("gflowd is not running (stale lock cleaned up).");
            return Ok(());
        }
        let _ = gflow::platform::process::signal_pid(pid as i32, libc::SIGTERM);
        // Wait for graceful shutdown (the daemon kills managed jobs and
        // saves state), then escalate to SIGKILL if needed.
        let mut exited = false;
        for _ in 0..50 {
            if !super::lifecycle::process_alive(pid) || !super::lifecycle::daemon_lock_held() {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !exited && super::lifecycle::verify_before_signal(pid) {
            eprintln!(
                "gflowd (PID {}) did not exit within 5s, sending SIGKILL",
                pid
            );
            let _ = gflow::platform::process::signal_pid(pid as i32, libc::SIGKILL);
        }
        super::lifecycle::remove_daemon_lock();
        println!("gflowd stopped.");
        return Ok(());
    }

    Ok(())
}
