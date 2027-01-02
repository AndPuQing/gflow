use anyhow::Result;
use std::time::Duration;
use tmux_interface::{KillSession, Tmux};

pub async fn handle_down() -> Result<()> {
    // systemd user service takes priority when installed and active.
    if super::systemd::unit_installed().unwrap_or(false)
        && super::systemd::is_active().unwrap_or(false)
    {
        super::systemd::stop()?;
        println!("gflowd stopped.");
        return Ok(());
    }

    if super::lifecycle::direct_daemon_pid().is_some() {
        return stop_direct().await;
    }

    let session = gflow::tmux::exact_session_target(super::TMUX_SESSION_NAME);
    if let Err(e) = Tmux::with_command(KillSession::new().target_session(session)).output() {
        eprintln!("Failed to stop gflowd: {e}");
    } else {
        println!("gflowd stopped.");
    }
    Ok(())
}

pub(super) async fn stop_direct() -> Result<()> {
    // Direct (flock/pidfile) mode first.
    if let Some(pid) = super::lifecycle::direct_daemon_pid() {
        // Re-verify identity immediately before signalling so a PID that was
        // recycled to an unrelated process since the liveness probe is never
        // signalled (flock auto-released on crash; identity check on reuse).
        if !super::lifecycle::verify_before_signal(pid) {
            super::lifecycle::remove_daemon_lock();
            println!("gflowd is not running (stale lock cleaned up).");
            return Ok(());
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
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
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        super::lifecycle::remove_daemon_lock();
        println!("gflowd stopped.");
        return Ok(());
    }

    Ok(())
}
