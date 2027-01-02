use super::systemd::{self, UnitMode};
use anyhow::{bail, Result};

/// Ensure that if a systemd user service is installed and reachable, its
/// configured mode (personal vs shared) matches `expected`.
///
/// Returns `Ok(true)` when the systemd user service should manage the daemon,
/// and `Ok(false)` when direct process hosting should be used instead.
pub fn ensure_systemd_mode_matches(expected: UnitMode) -> Result<bool> {
    if !systemd::installed_managed()? {
        return Ok(false);
    }
    match systemd::installed_mode()? {
        Some(mode) if mode == expected => Ok(true),
        Some(other) => {
            bail!(
                "gflowd.service is installed for {} mode, which conflicts with {} mode.                  Run 'gflowd service uninstall' or reinstall with matching flags.",
                other.label(),
                expected.label()
            );
        }
        None => Ok(false),
    }
}

/// Whether a legacy tmux-hosted `gflow_server` session exists.
pub fn legacy_tmux_running() -> bool {
    gflow::tmux::is_session_exist(super::TMUX_SESSION_NAME)
}

/// Stop a legacy tmux-hosted `gflow_server` session if present.
pub fn stop_legacy_tmux() -> Result<bool> {
    if !legacy_tmux_running() {
        return Ok(false);
    }
    let session = gflow::tmux::exact_session_target(super::TMUX_SESSION_NAME);
    let output = tmux_interface::Tmux::with_command(
        tmux_interface::KillSession::new().target_session(session),
    )
    .output()?;
    if !output.success() {
        let stderr = String::from_utf8_lossy(&output.stderr()).trim().to_string();
        bail!(
            "Failed to stop legacy tmux session '{}': {}",
            super::TMUX_SESSION_NAME,
            if stderr.is_empty() {
                "non-zero exit status".to_string()
            } else {
                stderr
            }
        );
    }
    Ok(true)
}
