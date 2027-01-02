use super::super::cli::ServiceAction;
use super::DaemonStartOptions;
use anyhow::{anyhow, bail, Context, Result};
use clap_verbosity_flag::Verbosity;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Name of the systemd user unit.
pub const SYSTEMD_UNIT: &str = "gflowd.service";

/// Name of the transient systemd user unit created by `gflowd up`.
pub const SYSTEMD_TRANSIENT_UNIT: &str = "gflowd-transient.service";

const DAEMON_ENV_KEYS: [&str; 6] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "PATH",
    "LD_LIBRARY_PATH",
];

/// Hosting mode encoded in the installed systemd user unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitMode {
    Personal,
    Shared,
}

impl UnitMode {
    pub fn label(self) -> &'static str {
        match self {
            UnitMode::Personal => "personal",
            UnitMode::Shared => "shared",
        }
    }
}

/// Path of the installed user unit file (`~/.config/systemd/user/gflowd.service`).
pub fn systemd_unit_path() -> Result<PathBuf> {
    let config_dir = gflow::paths::get_config_dir()?;
    // Walk one level up from `~/.config/gflow` to `~/.config`, then into
    // systemd's user-unit directory.
    let base = config_dir
        .parent()
        .ok_or_else(|| anyhow!("Failed to resolve config directory"))?;
    Ok(base.join("systemd").join("user").join(SYSTEMD_UNIT))
}

/// Whether a systemd user manager is reachable from this environment.
///
/// Requires the `systemctl` binary and a live user systemd socket
/// (`$XDG_RUNTIME_DIR/systemd/private`). This is the heuristic used to decide
/// whether `gflowd start`/`stop`/`status`/`reload` can delegate to systemd.
pub fn systemd_user_available() -> bool {
    let has_systemctl = std::process::Command::new("systemctl")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !has_systemctl {
        return false;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    match runtime {
        Some(runtime) => runtime.join("systemd").join("private").exists(),
        None => false,
    }
}

/// Whether the `gflowd.service` user unit file exists on disk.
pub fn unit_installed() -> Result<bool> {
    Ok(systemd_unit_path()?.exists())
}

/// Whether the unit is installed and a user systemd manager is reachable.
pub fn installed_managed() -> Result<bool> {
    Ok(systemd_user_available() && unit_installed()?)
}

/// Whether `systemd-run --user` is available to host a transient daemon unit.
pub fn systemd_run_available() -> bool {
    if std::env::var_os("GFLOW_DAEMON_NO_SYSTEMD").is_some() {
        return false;
    }
    if !systemd_user_available() {
        return false;
    }
    Command::new("systemd-run")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn is_unit_active(unit: &str) -> Result<bool> {
    if !systemd_user_available() {
        return Ok(false);
    }
    let output = Command::new("systemctl")
        .arg("--user")
        .args(["is-active", unit])
        .output()
        .with_context(|| format!("failed to run systemctl --user is-active {unit}"))?;
    Ok(output.status.success())
}

/// Whether the installed unit is currently active.
///
/// Returns `Ok(false)` when no systemd user manager is reachable so shared-NFS
/// home directories do not fail on environments without systemd.
pub fn is_active() -> Result<bool> {
    is_unit_active(SYSTEMD_UNIT)
}

/// Whether the transient `gflowd-transient.service` unit is currently active.
pub fn active_transient() -> Result<bool> {
    is_unit_active(SYSTEMD_TRANSIENT_UNIT)
}

/// Whether the unit is installed, managed by a reachable user systemd, and active.
pub fn active_managed() -> Result<bool> {
    Ok(installed_managed()? && is_active()?)
}

fn parse_unit_mode(content: &str) -> UnitMode {
    if content.contains("--share-internal") {
        UnitMode::Shared
    } else {
        UnitMode::Personal
    }
}

fn parse_unit_is_legacy(content: &str) -> bool {
    !content.contains("--direct-internal")
}

/// Whether the installed `gflowd.service` predates `--direct-internal`.
pub fn unit_uses_legacy_format() -> Result<bool> {
    let path = systemd_unit_path()?;
    if !path.exists() {
        return Ok(false);
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read systemd unit {}", path.display()))?;
    Ok(parse_unit_is_legacy(&content))
}

/// Determine whether the installed unit runs in personal or shared mode.
pub fn installed_mode() -> Result<Option<UnitMode>> {
    let path = systemd_unit_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read systemd unit {}", path.display()))?;
    Ok(Some(parse_unit_mode(&content)))
}

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .with_context(|| format!("failed to run systemctl --user {}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                "non-zero exit status".to_string()
            } else {
                stderr
            }
        );
    }
    Ok(output)
}

pub fn start() -> Result<()> {
    systemctl(&["start", SYSTEMD_UNIT]).map(|_| ())
}

pub fn stop() -> Result<()> {
    systemctl(&["stop", SYSTEMD_UNIT]).map(|_| ())
}

/// Send SIGUSR2 to the main `gflowd` process for a reload handoff that leaves
/// durable job runners alive.
pub fn kill_main_sigusr2() -> Result<()> {
    systemctl(&["kill", "-s", "SIGUSR2", "--kill-who=main", SYSTEMD_UNIT]).map(|_| ())
}

pub fn stop_transient() -> Result<()> {
    systemctl(&["stop", SYSTEMD_TRANSIENT_UNIT]).map(|_| ())
}

/// Send SIGUSR2 to the transient `gflowd` process for a reload handoff.
pub fn kill_transient_sigusr2() -> Result<()> {
    systemctl(&[
        "kill",
        "-s",
        "SIGUSR2",
        "--kill-who=main",
        SYSTEMD_TRANSIENT_UNIT,
    ])
    .map(|_| ())
}

fn collect_daemon_env() -> Vec<(OsString, OsString)> {
    let mut vars = Vec::new();
    for (key, value) in std::env::vars_os() {
        let keep = DAEMON_ENV_KEYS
            .iter()
            .any(|allowed| key == std::ffi::OsStr::new(allowed))
            || key.to_str().is_some_and(|s| s.starts_with("GFLOW_"));
        if keep {
            vars.push((key, value));
        }
    }
    vars
}

fn build_transient_run_args(
    exe: &Path,
    daemon_args: &[String],
    env_vars: &[(OsString, OsString)],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--user".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={SYSTEMD_TRANSIENT_UNIT}").into(),
        "-p".into(),
        "Description=GFlow daemon (transient)".into(),
        "-p".into(),
        "Restart=on-failure".into(),
        "-p".into(),
        "RestartSec=2".into(),
        "-p".into(),
        "StartLimitIntervalSec=60".into(),
        "-p".into(),
        "StartLimitBurst=5".into(),
    ];
    for (key, value) in env_vars {
        let mut entry = OsString::from("--setenv=");
        entry.push(key);
        entry.push("=");
        entry.push(value);
        args.push(entry);
    }
    args.push("--".into());
    args.push(exe.as_os_str().to_owned());
    for arg in daemon_args {
        args.push(arg.into());
    }
    args
}

/// Start `gflowd` as a transient systemd user service (`Restart=on-failure`,
/// `--collect`) so it gets automatic crash recovery without writing a
/// persistent unit file or enabling login auto-start.
pub fn start_transient(options: &DaemonStartOptions<'_>, shared: bool) -> Result<u32> {
    let exe = crate::multicall::multicall_executable()
        .context("failed to resolve current gflow binary")?;
    let mut daemon_args = super::daemon_start_args(options)?;
    daemon_args.push("--direct-internal".to_string());
    if shared {
        daemon_args.push("--share-internal".to_string());
    }
    let env_vars = collect_daemon_env();
    let status = Command::new("systemd-run")
        .args(build_transient_run_args(&exe, &daemon_args, &env_vars))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to run systemd-run --user")?;
    if !status.success() {
        bail!("systemd-run --user exited with status {status}");
    }

    for _ in 0..30 {
        if let Some(pid) = super::lifecycle::direct_daemon_pid() {
            println!("gflowd started (systemd transient service, PID {pid}).");
            println!("Logs: journalctl --user -u {SYSTEMD_TRANSIENT_UNIT}");
            return Ok(pid);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "gflowd transient service did not acquire its lock within 3s;          check `journalctl --user -u {SYSTEMD_TRANSIENT_UNIT}`"
    )
}

/// Build the `ExecStart` line for the unit, reusing the daemon start args
/// (including `-c <config>`), always passing `--direct-internal` so the
/// daemon holds `gflowd.lock`, and passing `--share-internal` for shared mode.
fn unit_exec_start(options: &DaemonStartOptions<'_>, shared: bool) -> Result<String> {
    let exe = crate::multicall::multicall_executable()
        .context("failed to resolve current gflow binary")?;
    let mut parts: Vec<String> = vec![shell_escape::escape(exe.to_string_lossy()).into_owned()];
    for arg in super::daemon_start_args(options)? {
        parts.push(shell_escape::escape(arg.into()).into_owned());
    }
    parts.push("--direct-internal".to_string());
    if shared {
        parts.push("--share-internal".to_string());
    }
    Ok(parts.join(" "))
}

fn unit_file_content(exec_start: &str) -> String {
    format!(
        r#"[Unit]
Description=GFlow daemon
After=network.target

[Service]
Type=simple
ExecStart={exec_start}
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
"#
    )
}

pub async fn handle_service(
    config_path: &Option<std::path::PathBuf>,
    verbosity: Verbosity,
    action: ServiceAction,
) -> Result<()> {
    match action {
        ServiceAction::Install(args) => {
            if !systemd_user_available() {
                bail!(
                    "systemd user services are not available here (no user systemd manager).                      gflowd will host the daemon as a direct process instead;                      run `gflowd start` to start it."
                );
            }
            let shared = args.share;
            #[cfg(target_os = "linux")]
            if shared {
                super::share::prepare_owner_queue_for_install()?;
            } else {
                anyhow::ensure!(
                    crate::multicall::shared::Queue::selected()?.is_none(),
                    "A shared queue is currently selected. Run 'gflowd leave' first,                      or pass '--share' to install a shared queue service."
                );
            }
            if active_transient().unwrap_or(false)
                || (!active_managed().unwrap_or(false)
                    && super::lifecycle::direct_daemon_pid().is_some())
            {
                bail!(
                    "gflowd is already running; run 'gflowd down' before installing                      the systemd user service."
                );
            }
            let start_options = super::DaemonStartOptions::from_overrides(
                config_path,
                &args.daemon_overrides,
                verbosity,
            );
            super::validate_daemon_startup_config(config_path, &start_options)?;

            let was_active = active_managed().unwrap_or(false);
            let exec_start = unit_exec_start(&start_options, shared)?;
            let path = systemd_unit_path()?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create {}", parent.display()))?;
            }
            std::fs::write(&path, unit_file_content(&exec_start))
                .with_context(|| format!("Failed to write systemd unit {}", path.display()))?;

            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", SYSTEMD_UNIT])?;
            let mode = if shared { "shared" } else { "personal" };
            if was_active {
                println!("Reloading running gflowd systemd user service with updated unit...");
                let _ = kill_main_sigusr2();
                let mut exited = false;
                for _ in 0..50 {
                    if !is_active().unwrap_or(false) && !super::lifecycle::daemon_lock_held() {
                        exited = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if exited {
                    start()?;
                } else {
                    systemctl(&["restart", SYSTEMD_UNIT])?;
                }
                println!("gflowd systemd user service ({mode} mode) updated and reloaded.");
            } else {
                start()?;
                println!("gflowd systemd user service ({mode} mode) installed and started.");
            }
            println!("Unit: {}", path.display());
            println!("gflowd will auto-start on login and restart on crash.");
        }
        ServiceAction::Uninstall => {
            if !systemd_user_available() {
                bail!("systemd user services are not available on this system.");
            }
            let path = systemd_unit_path()?;
            // Best-effort: stop and disable even if the unit is gone.
            let _ = systemctl(&["stop", SYSTEMD_UNIT]);
            let _ = systemctl(&["disable", SYSTEMD_UNIT]);
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove systemd unit {}", path.display()))?;
            }
            let _ = systemctl(&["daemon-reload"]);
            println!("gflowd systemd user service removed.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_file_content_embeds_exec_start() {
        let content = unit_file_content("/path/to/gflow __multicall gflowd -vvv --direct-internal");
        assert!(content.contains("Description=GFlow daemon"));
        assert!(content.contains("Type=simple"));
        assert!(
            content.contains("ExecStart=/path/to/gflow __multicall gflowd -vvv --direct-internal")
        );
        assert!(content.contains("Restart=on-failure"));
        assert!(content.contains("RestartSec=2"));
        assert!(content.contains("WantedBy=default.target"));
    }

    #[test]
    fn unit_exec_start_personal_includes_direct_internal() {
        let options = DaemonStartOptions {
            config_path: None,
            gpus: None,
            gpu_allocation_strategy: None,
            gpu_poll_interval_secs: None,
            verbosity: Verbosity::new(0, 0),
        };
        let exec_start = super::unit_exec_start(&options, false).unwrap();
        assert!(exec_start.contains("__multicall gflowd -vvv --direct-internal"));
        assert!(!exec_start.contains("--share-internal"));
    }

    #[test]
    fn unit_exec_start_shared_includes_share_internal() {
        let options = DaemonStartOptions {
            config_path: None,
            gpus: None,
            gpu_allocation_strategy: None,
            gpu_poll_interval_secs: None,
            verbosity: Verbosity::new(0, 0),
        };
        let exec_start = super::unit_exec_start(&options, true).unwrap();
        assert!(exec_start.contains("--direct-internal --share-internal"));
    }

    #[test]
    fn unit_exec_start_passes_config_path() {
        let options = DaemonStartOptions {
            config_path: Some(std::path::Path::new("/srv/gflow/custom.toml")),
            gpus: None,
            gpu_allocation_strategy: None,
            gpu_poll_interval_secs: None,
            verbosity: Verbosity::new(0, 0),
        };
        let exec_start = super::unit_exec_start(&options, false).unwrap();
        assert!(exec_start.contains("__multicall gflowd -c /srv/gflow/custom.toml"));
        assert!(exec_start.contains("--direct-internal"));
    }

    #[test]
    fn parse_unit_mode_detects_personal_and_shared() {
        assert_eq!(
            parse_unit_mode("ExecStart=/bin/gflow __multicall gflowd -vvv --direct-internal"),
            UnitMode::Personal
        );
        assert_eq!(
            parse_unit_mode(
                "ExecStart=/bin/gflow __multicall gflowd -vvv --direct-internal --share-internal"
            ),
            UnitMode::Shared
        );
    }

    #[test]
    fn build_transient_run_args_sets_on_failure_and_forwards_flags() {
        let daemon_args = vec![
            "__multicall".to_string(),
            "gflowd".to_string(),
            "-vvv".to_string(),
            "--direct-internal".to_string(),
            "--share-internal".to_string(),
        ];
        let env_vars = vec![(OsString::from("HOME"), OsString::from("/home/alice"))];
        let args: Vec<String> =
            build_transient_run_args(Path::new("/usr/bin/gflow"), &daemon_args, &env_vars)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
        assert!(args.contains(&"--user".to_string()));
        assert!(args.contains(&"--collect".to_string()));
        assert!(args.contains(&format!("--unit={SYSTEMD_TRANSIENT_UNIT}")));
        assert!(args.contains(&"Restart=on-failure".to_string()));
        assert!(args.contains(&"RestartSec=2".to_string()));
        assert!(args.contains(&"--setenv=HOME=/home/alice".to_string()));
        assert_eq!(
            &args[args.len() - 7..],
            &[
                "--",
                "/usr/bin/gflow",
                "__multicall",
                "gflowd",
                "-vvv",
                "--direct-internal",
                "--share-internal",
            ]
        );
    }

    #[test]
    fn parse_unit_is_legacy_detects_missing_direct_internal() {
        assert!(parse_unit_is_legacy(
            "ExecStart=/bin/gflow __multicall gflowd -vvv"
        ));
        assert!(!parse_unit_is_legacy(
            "ExecStart=/bin/gflow __multicall gflowd -vvv --direct-internal"
        ));
    }
}
