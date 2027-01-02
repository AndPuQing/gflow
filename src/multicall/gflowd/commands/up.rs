use super::systemd::UnitMode;
use anyhow::{bail, Context, Result};
use clap_verbosity_flag::Verbosity;
use std::time::Duration;

pub async fn handle_up(
    config_path: &Option<std::path::PathBuf>,
    daemon_overrides: super::super::cli::DaemonOverrideArgs,
    verbosity: Verbosity,
) -> Result<()> {
    // systemd user service takes priority when installed and reachable.
    if super::host::ensure_systemd_mode_matches(UnitMode::Personal)? {
        if super::systemd::is_active()? {
            println!("gflowd is already running (systemd user service).");
            println!("Use `gflowd restart` to restart it.");
            return Ok(());
        }
        println!("Starting via systemd user service...");
        super::systemd::start()?;
        println!("gflowd started (systemd user service).");
        return Ok(());
    }

    match existing_daemon_state(config_path).await? {
        ExistingDaemonState::NotPresent => {}
        ExistingDaemonState::Healthy => {
            println!("gflowd is already running.");
            println!("Use `gflowd reload` to hot-reload or `gflowd restart` to restart it.");
            return Ok(());
        }
        ExistingDaemonState::Unhealthy(status_code) => {
            bail!(
                "an existing gflowd instance is unhealthy (HTTP {}). \
                 Refusing to start another instance. Use `gflowd restart` or `gflowd down` first.",
                status_code
            );
        }
        ExistingDaemonState::Unreachable(error) => {
            bail!(
                "an existing gflowd instance is not reachable: {}. \
                 Refusing to start another instance. Use `gflowd down` to clean up the stale \
                 instance, or `gflowd restart` to replace it.",
                error
            );
        }
    }

    let start_options =
        super::DaemonStartOptions::from_overrides(config_path, &daemon_overrides, verbosity);
    super::validate_daemon_startup_config(config_path, &start_options)?;

    start_daemon_auto(&start_options, false)?;
    Ok(())
}

/// Start `gflowd` via a transient systemd user service when `systemd-run --user`
/// is available (automatic crash recovery without writing a persistent unit
/// file), falling back to a detached direct process otherwise.
pub(super) fn start_daemon_auto(
    options: &super::DaemonStartOptions<'_>,
    shared: bool,
) -> Result<u32> {
    if super::systemd::systemd_run_available() {
        match super::systemd::start_transient(options, shared) {
            Ok(pid) => return Ok(pid),
            Err(err) => {
                if super::lifecycle::direct_daemon_pid().is_some() {
                    return Err(err);
                }
                eprintln!(
                    "Note: transient systemd launch unavailable ({err:#});                      falling back to direct process."
                );
            }
        }
    }
    start_daemon_direct(options, shared)
}

/// Host the daemon as a detached process. The daemon itself takes an exclusive
/// flock on `gflowd.lock` and writes its identity there, so `gflowd down` /
/// `gflowd reload` / `gflowd status` can manage it safely (no stale pidfile,
/// no PID-reuse mis-kills).
pub(super) fn start_daemon_direct(
    options: &super::DaemonStartOptions<'_>,
    shared: bool,
) -> Result<u32> {
    let exe = crate::multicall::multicall_executable()
        .context("failed to resolve current gflow binary")?;
    let mut args = super::daemon_start_args(options)?;
    // Internal flag: tells the daemon it must hold the daemon flock for its lifetime.
    args.push("--direct-internal".to_string());
    if shared {
        args.push("--share-internal".into());
    }

    let data_dir = gflow::paths::get_data_dir()?;
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let out_path = log_dir.join("daemon.out.log");
    let out_file = std::fs::File::create(&out_path)
        .with_context(|| format!("Failed to create daemon log {}", out_path.display()))?;
    let err_file = out_file
        .try_clone()
        .context("Failed to clone daemon log handle")?;

    let mut command = std::process::Command::new(&exe);
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(out_file))
        .stderr(std::process::Stdio::from(err_file));

    // Detach into its own session so the daemon survives the launching shell.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `detach_session` only calls async-signal-safe `setsid()`
        // in the freshly forked single-threaded child before exec.
        unsafe {
            command.pre_exec(gflow::platform::process::detach_session);
        }
    }

    let child = command
        .spawn()
        .context("Failed to spawn gflowd daemon process")?;
    let pid = child.id();

    // Wait briefly for the child to acquire the daemon lock and write its
    // identity. This confirms a healthy start and detects a duplicate (the
    // child bails if another direct daemon already holds the lock).
    let mut acquired = false;
    for _ in 0..30 {
        if let Some(identity) = super::lifecycle::read_daemon_identity() {
            if identity.pid == pid && super::lifecycle::process_identity_matches(&identity) {
                acquired = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !acquired {
        bail!(
            "gflowd daemon (PID {}) did not acquire its lock within 3s; check {}",
            pid,
            out_path.display()
        );
    }

    println!("gflowd started (direct mode, PID {}).", pid);
    println!("Logs: {}", out_path.display());
    Ok(pid)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExistingDaemonState {
    NotPresent,
    Healthy,
    Unhealthy(u16),
    Unreachable(String),
}

async fn existing_daemon_state(
    config_path: &Option<std::path::PathBuf>,
) -> Result<ExistingDaemonState> {
    if super::systemd::active_transient().unwrap_or(false)
        || super::lifecycle::direct_daemon_pid().is_some()
        || super::host::legacy_tmux_running()
    {
        let client = gflow::create_client_or_default(config_path)?;
        return Ok(match client.get_health().await {
            Ok(status) if status.is_success() => ExistingDaemonState::Healthy,
            Ok(status) => ExistingDaemonState::Unhealthy(status.as_u16()),
            Err(error) => ExistingDaemonState::Unreachable(error.to_string()),
        });
    }

    Ok(ExistingDaemonState::NotPresent)
}
