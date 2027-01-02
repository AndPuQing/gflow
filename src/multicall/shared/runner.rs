//! A single, on-demand runner multiplexes the submitter's jobs on one
//! authenticated connection to the selected queue.
use super::stream::{Channel, Update, GRACE, HEARTBEAT, PROTOCOL};
use super::watch::Watch;
use super::{
    directory, private_dir, record, uid, write_json, write_private, Action, LeaseReport, Queue,
    Report, Work, LEASE,
};
use anyhow::{ensure, Context, Result};
use gflow::client::JobBatch;
use gflow::core::{
    job::{Job, SharedJob},
    scheduler::Environment,
};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{fs::OpenOptionsExt, net::SocketAddr, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{timeout, timeout_at, Instant},
};

const IDLE: Duration = Duration::from_secs(30);
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);
const OP_WAKE: u8 = b'W';
const OP_PROBE: u8 = b'P';
const ACK_OK: u8 = 1;
const RUNNER_ENV_KEYS: [&str; 4] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "LD_LIBRARY_PATH",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlOp {
    Wake,
    Probe,
}

enum SessionError {
    Permanent(String),
    Transient,
}

impl From<anyhow::Error> for SessionError {
    fn from(_: anyhow::Error) -> Self {
        Self::Transient
    }
}

impl From<io::Error> for SessionError {
    fn from(_: io::Error) -> Self {
        Self::Transient
    }
}

impl From<reqwest::Error> for SessionError {
    fn from(_: reqwest::Error) -> Self {
        Self::Transient
    }
}

impl From<tokio::time::error::Elapsed> for SessionError {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::Transient
    }
}

fn classify_status(status: reqwest::StatusCode) -> Option<&'static str> {
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Some("access revoked or pending approval")
        }
        reqwest::StatusCode::NOT_FOUND => Some("shared queue endpoint not found"),
        reqwest::StatusCode::CONFLICT => Some("shared queue identity changed"),
        reqwest::StatusCode::UPGRADE_REQUIRED => Some("shared protocol version mismatch"),
        _ => None,
    }
}

// Reduce accidental disclosure. The queue owner still controls what runs.
// Match complete components so ML settings like TOKENIZERS_PARALLELISM survive.
fn forward_variable(key: &OsStr) -> bool {
    let name = key.to_string_lossy().to_ascii_uppercase();
    !matches!(
        name.as_str(),
        "TMUX"
            | "TMUX_PANE"
            | "TMUX_TMPDIR"
            | "CUDA_VISIBLE_DEVICES"
            | "XDG_RUNTIME_DIR"
            | "DBUS_SESSION_BUS_ADDRESS"
            | "SSH_AUTH_SOCK"
            | "BASH_ENV"
            | "ENV"
            | "USER"
            | "LOGNAME"
    ) && !name.starts_with("GFLOW_")
        && !name.ends_with("_KEY")
        && !name.split('_').any(|part| {
            matches!(
                part,
                "TOKEN" | "SECRET" | "PASSWORD" | "CREDENTIAL" | "CREDENTIALS"
            )
        })
}

pub(crate) fn submission(mut jobs: Vec<Job>, tmux: bool) -> Result<JobBatch> {
    ensure!(
        jobs.len() <= 1000,
        "Batch size exceeds maximum of 1000 jobs"
    );
    let umask = fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .and_then(|mask| u32::from_str_radix(mask.trim(), 8).ok())
        .unwrap_or(0o022);
    for job in &mut jobs {
        let argv = job.shared.take().map(|s| s.argv).unwrap_or_default();
        job.shared = Some(Box::new(SharedJob {
            argv,
            umask,
            tmux,
            ..Default::default()
        }));
    }
    Ok(JobBatch::Shared {
        jobs,
        environment: std::env::vars_os()
            .filter(|(key, _)| forward_variable(key))
            .collect(),
    })
}

fn socket(queue: Queue) -> String {
    format!(
        "gflow-runner-{}-p2-{}-{}-{}",
        super::VERSION,
        uid(),
        queue.owner,
        queue.id
    )
}

pub(crate) fn unit_name(queue: Queue) -> String {
    format!("gflow-runner-{}.service", queue.id.simple())
}

pub(super) fn systemd_run_available() -> bool {
    if std::env::var_os("GFLOW_RUNNER_NO_SYSTEMD").is_some() {
        return false;
    }
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    if !Path::new(&runtime).join("systemd").join("private").exists() {
        return false;
    }
    Command::new("systemd-run")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn collect_runner_env() -> Vec<(OsString, OsString)> {
    RUNNER_ENV_KEYS
        .iter()
        .filter_map(|key| std::env::var_os(key).map(|value| (OsString::from(key), value)))
        .collect()
}

fn build_systemd_run_args(
    queue: Queue,
    exe: &Path,
    env_vars: &[(OsString, OsString)],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--user".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={}", unit_name(queue)).into(),
        "-p".into(),
        "Description=GFlow local runner".into(),
        "-p".into(),
        "Restart=on-failure".into(),
        "-p".into(),
        "RestartSec=1".into(),
        "-p".into(),
        "StartLimitIntervalSec=60".into(),
        "-p".into(),
        "StartLimitBurst=10".into(),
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
    args.push("_runner".into());
    args
}

fn spawn(mut cmd: Command) -> Result<()> {
    cmd.current_dir("/")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. Neither an exiting gbatch nor an
    // exiting runner should tear down the next layer.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = tokio::process::Command::from(cmd).spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

fn spawn_detached(exe: &Path, env_vars: &[(OsString, OsString)]) -> Result<()> {
    let mut cmd = Command::new(exe);
    cmd.arg("_runner").stdin(Stdio::null()).env_clear();
    for (key, value) in env_vars {
        cmd.env(key, value);
    }
    spawn(cmd).context("Cannot start local runner")
}

async fn spawn_runner(queue: Queue) -> Result<()> {
    let exe = crate::multicall::multicall_executable()?;
    let env_vars = collect_runner_env();
    if systemd_run_available() {
        let status = Command::new("systemd-run")
            .args(build_systemd_run_args(queue, &exe, &env_vars))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        // `systemd-run` may fail if the unit is already active/starting or if
        // the user bus is unreachable. Check once before falling back.
        tokio::time::sleep(Duration::from_millis(50)).await;
        if matches!(send_control(&socket(queue), OP_PROBE).await, Ok(true)) {
            return Ok(());
        }
    }
    spawn_detached(&exe, &env_vars)
}

pub(super) async fn send_control(socket_name: &str, op: u8) -> Result<bool> {
    let mut stream = match UnixStream::connect(format!("\0{socket_name}")).await {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        stream.peer_cred()?.uid() == uid(),
        "Unexpected local runner owner"
    );
    if stream.write_u8(op).await.is_err() {
        return Ok(false);
    }
    match timeout(CONTROL_IO_TIMEOUT, stream.read_u8()).await {
        Ok(Ok(ACK_OK)) => Ok(true),
        Ok(Ok(_)) => anyhow::bail!("Incompatible local runner"),
        Ok(Err(e))
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            Ok(false)
        }
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Ok(false),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunnerHosting {
    SystemdTransient,
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunnerState {
    Running(RunnerHosting),
    NotRunning,
}

fn systemd_unit_active(queue: Queue) -> bool {
    systemd_run_available()
        && Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &unit_name(queue)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// Read-only liveness check for the local runner. Never starts a runner or
/// resets an idle runner's shutdown deadline.
pub(crate) async fn probe(queue: Queue) -> RunnerState {
    if matches!(
        timeout(CONTROL_IO_TIMEOUT, send_control(&socket(queue), OP_PROBE)).await,
        Ok(Ok(true))
    ) {
        let hosting = if systemd_unit_active(queue) {
            RunnerHosting::SystemdTransient
        } else {
            RunnerHosting::Detached
        };
        RunnerState::Running(hosting)
    } else {
        RunnerState::NotRunning
    }
}

fn dir_has_lease_markers(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        matches!(
            entry.path().extension().and_then(OsStr::to_str),
            Some("started" | "done")
        )
    })
}

/// Whether the queue's local lease directory contains active or unreported
/// lease markers (`.started` or `.done`).
pub(crate) fn has_local_leases(queue: Queue) -> bool {
    directory(queue).is_ok_and(|dir| dir_has_lease_markers(&dir))
}

/// Only a wake-up travels over the local socket. The queue has already
/// accepted the batch, so a failed handshake can always be retried.
pub(crate) async fn wake(queue: Queue) -> Result<()> {
    timeout(Duration::from_secs(10), connect(queue)).await?
}

async fn connect(queue: Queue) -> Result<()> {
    let name = socket(queue);
    if send_control(&name, OP_WAKE).await? {
        return Ok(());
    }
    spawn_runner(queue).await?;
    let mut retried_spawn = false;
    let spawn_time = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if send_control(&name, OP_WAKE).await? {
            return Ok(());
        }
        if !retried_spawn && spawn_time.elapsed() >= Duration::from_secs(2) {
            spawn_runner(queue).await?;
            retried_spawn = true;
        }
    }
}

async fn accept(listener: &UnixListener) -> Result<ControlOp> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        if stream.peer_cred()?.uid() != uid() {
            continue;
        }
        let op = match timeout(CONTROL_IO_TIMEOUT, stream.read_u8()).await {
            Ok(Ok(OP_WAKE)) => ControlOp::Wake,
            Ok(Ok(OP_PROBE)) => ControlOp::Probe,
            _ => continue,
        };
        if stream.write_u8(ACK_OK).await.is_ok() {
            return Ok(op);
        }
    }
}

/// Wait until a `Wake` arrives or `deadline` expires. `Probe` connections are
/// answered with `ACK_OK` without waking the runner or extending `deadline`.
async fn wait_for_wake(listener: &UnixListener, deadline: Instant) -> Result<bool> {
    loop {
        match timeout_at(deadline, accept(listener)).await {
            Ok(Ok(ControlOp::Wake)) => return Ok(true),
            Ok(Ok(ControlOp::Probe)) => continue,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Ok(false),
        }
    }
}

// The exclusive lock is inherited by the supervisor, not the pane. Losing
// the runner doesn't release it. An unlocked marker without a completion
// report means the supervisor disappeared: leave the lease detached.
fn running(path: &Path) -> Result<Option<Report>> {
    let marker = match OpenOptions::new()
        .read(true)
        .open(path.with_extension("started"))
    {
        Ok(file) => file,
        // A missing record cannot establish completion. Let this lease
        // detach without disrupting any other jobs for the same user.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match marker.try_lock_shared() {
        Err(TryLockError::WouldBlock) => Ok(Some(Report::Running)),
        Err(TryLockError::Error(e)) => Err(e.into()),
        Ok(()) => Ok(fs::read(path.with_extension("done"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .map(Report::Exited)),
    }
}

fn launch(path: &Path, job: &Job, env: &Environment) -> Result<()> {
    let shared = job.shared.as_ref().context("Missing job metadata")?;
    let devices = &shared
        .attempt
        .as_ref()
        .context("Missing attempt")?
        .gpu_uuids;
    ensure!(
        devices.iter().all(|s| s.starts_with("GPU-")
            && s.len() <= 96
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "Invalid GPU identifier"
    );
    let marker = match OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("started"))
    {
        Ok(marker) => marker,
        // Reconcile this attempt instead of launching a duplicate.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    marker.lock()?;
    marker.sync_all()?;
    File::open(path.parent().context("Missing lease directory")?)?.sync_all()?;
    // Only an executing job needs a handoff file. The pane removes it on read.
    write_json(path, job)?;
    let user = super::username(uid());
    let mut cmd = Command::new("/proc/self/exe");
    cmd.args(["_exec", "--supervise"])
        .arg(path)
        .stdin(marker)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .env("USER", &user)
        .env("LOGNAME", user)
        .env("CUDA_VISIBLE_DEVICES", devices.join(","));
    for name in ["TMUX", "TMUX_PANE", "TMUX_TMPDIR", "GFLOW_LOG_PATH"] {
        cmd.env_remove(name);
    }
    spawn(cmd)
}

fn reconcile(queue: Queue, work: Work) -> Result<Vec<LeaseReport>> {
    let mut reports = Vec::with_capacity(work.assignments.len());
    for (id, token, action) in work.assignments {
        let path = record(queue, token, id)?;
        let report = match action {
            Action::Launch(job) => {
                let shared = job.shared.as_ref().context("Missing shared metadata")?;
                ensure!(
                    job.id == id && shared.owner_uid == uid() && shared.token == token,
                    "Mismatched job identity"
                );
                let env = work
                    .environments
                    .get(&shared.environment_id)
                    .context("Missing job environment")?;
                if let Err(error) = launch(&path, &job, env) {
                    let _ = write_private(
                        &path.with_extension("log"),
                        format!("gflow: {error:#}\n").as_bytes(),
                    );
                    write_json(&path.with_extension("done"), &127)?;
                    Some(Report::Exited(Some(127)))
                } else {
                    running(&path)?
                }
            }
            Action::Watch => running(&path)?,
            Action::Cancel { unconfirmed: true }
                if !path.with_extension("started").try_exists()? =>
            {
                // A stop may overtake an unacknowledged grant.
                Some(Report::Exited(None))
            }
            Action::Cancel { .. } => {
                let report = running(&path)?;
                let cancel = path.with_extension("cancel");
                if report == Some(Report::Running) && !cancel.try_exists()? {
                    write_private(&cancel, &[])?;
                }
                report
            }
        };
        if let Some(report) = report {
            reports.push(LeaseReport { id, token, report });
        }
    }
    Ok(reports)
}

struct Runner {
    queue: Queue,
    client: reqwest::Client,
    reports: Vec<LeaseReport>,
}

impl Runner {
    async fn connect(&self) -> std::result::Result<Channel<reqwest::Upgraded>, SessionError> {
        let request = self
            .client
            .post(format!("http://localhost{LEASE}"))
            .header("connection", "upgrade")
            .header("upgrade", PROTOCOL);
        let response = self.queue.send(request).await?;
        let status = response.status();
        if let Some(reason) = classify_status(status) {
            return Err(SessionError::Permanent(format!("{reason} (HTTP {status})")));
        }
        let response = response.error_for_status()?;
        if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            return Err(SessionError::Transient);
        }
        Ok(Channel::new(response.upgrade().await?))
    }

    fn apply(&mut self, work: Work) -> Result<()> {
        // Snapshots are ordered on the stream. An attempt disappears only
        // after the scheduler has durably acknowledged its terminal state.
        let active: HashSet<_> = work
            .assignments
            .iter()
            .map(|(id, token, _)| (*id, *token))
            .collect();
        for r in &self.reports {
            if matches!(r.report, Report::Exited(_)) && !active.contains(&(r.id, r.token)) {
                let path = record(self.queue, r.token, r.id)?;
                for suffix in ["json", "sh", "cancel", "started", "done", "exit"] {
                    let _ = fs::remove_file(path.with_extension(suffix));
                }
            }
        }
        self.reports = reconcile(self.queue, work)?;
        Ok(())
    }

    // Only active attempts have local files. A close/rename may race the
    // supervisor's final unlock, so require both the lock and the result.
    fn refresh(&mut self) -> Result<bool> {
        let mut changed = false;
        let mut next = Vec::with_capacity(self.reports.len());
        for &r in &self.reports {
            if matches!(r.report, Report::Exited(_)) {
                next.push(r);
                continue;
            }
            let status = running(&record(self.queue, r.token, r.id)?)?;
            changed |= status != Some(r.report);
            if let Some(report) = status {
                next.push(LeaseReport { report, ..r });
            }
        }
        self.reports = next;
        Ok(changed)
    }

    async fn session(
        &mut self,
        watch: &Watch,
        backoff: &mut Duration,
    ) -> std::result::Result<(), SessionError> {
        let mut channel = timeout(GRACE, self.connect()).await??;
        let mut last_response = Instant::now();
        let mut heartbeat = tokio::time::interval_at(last_response + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                update = channel.receive::<Update>() => {
                    let update = update?;
                    last_response = Instant::now();
                    if let Update::Work(work) = update {
                        let pending = work.pending;
                        self.apply(work)?;
                        if !pending && self.reports.is_empty() {
                            return Ok(());
                        }
                        if !self.reports.is_empty() {
                            channel.send(&self.reports).await?;
                        }
                    }
                    *backoff = Duration::from_millis(100);
                }
                result = watch.changed(None) => {
                    result?;
                    if self.refresh()? {
                        channel.send(&self.reports).await?;
                    }
                }
                _ = heartbeat.tick() => {
                    if last_response.elapsed() >= GRACE {
                        return Err(SessionError::Transient);
                    }
                    // Never renew an active lease on a cached liveness claim.
                    // A killed supervisor cannot explicitly unlock its marker.
                    self.refresh()?;
                    channel.send(&self.reports).await?;
                }
            }
        }
    }
}

pub(crate) async fn run() -> Result<()> {
    let queue = Queue::selected()?.context("No shared queue selected")?;
    let address = SocketAddr::from_abstract_name(socket(queue))?;
    // The abstract Linux socket is the single-instance lock. No stale files.
    let listener = match std::os::unix::net::UnixListener::bind_addr(&address) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    let dir = directory(queue)?;
    private_dir(&dir)?;
    let watch = Watch::new(&dir, true)?;
    gflow::tls::ensure_rustls_provider_installed();
    let mut runner = Runner {
        queue,
        client: reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([])
            .build()?,
        reports: Vec::new(),
    };
    // Reconcile immediately on startup so a systemd crash restart recovers
    // active leases without waiting for a client wake message.
    let mut delay = Duration::ZERO;
    let mut backoff = Duration::from_millis(100);
    loop {
        if delay > Duration::ZERO {
            let woken = wait_for_wake(&listener, Instant::now() + delay).await?;
            if !woken && delay == IDLE {
                return Ok(());
            }
        }
        if Queue::selected().ok().flatten() != Some(queue) {
            eprintln!("gflow _runner stopping: selected queue changed");
            return Ok(());
        }
        // A submission can race a final empty snapshot. In that case reconnect
        // once before going idle, even if the daemon already closed the stream.
        let mut woken = false;
        let result = {
            let session = runner.session(&watch, &mut backoff);
            tokio::pin!(session);
            loop {
                tokio::select! {
                    result = &mut session => break result,
                    incoming = accept(&listener) => {
                        if incoming? == ControlOp::Wake {
                            woken = true;
                        }
                    }
                }
            }
        };
        match result {
            Ok(()) => {
                backoff = Duration::from_millis(100);
                delay = if woken { Duration::ZERO } else { IDLE };
            }
            Err(SessionError::Permanent(reason)) => {
                // Exit 0 so systemd Restart=on-failure does not loop forever.
                eprintln!("gflow _runner stopping: {reason}");
                return Ok(());
            }
            Err(SessionError::Transient) => {
                delay = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_supervised_tree_can_report_completion() {
        // Test the last close of the marker without concurrent forks.
        if !crate::test_support::enter() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.json");
        assert_eq!(running(&path).unwrap(), None);
        let marker = File::create(path.with_extension("started")).unwrap();
        marker.lock().unwrap();
        super::super::write_json(&path.with_extension("exit"), &0).unwrap();
        assert_eq!(running(&path).unwrap(), Some(Report::Running));
        drop(marker);
        assert_eq!(running(&path).unwrap(), None);
        super::super::write_json(&path.with_extension("done"), &7).unwrap();
        assert_eq!(running(&path).unwrap(), Some(Report::Exited(Some(7))));
    }

    #[test]
    fn environment_skips_session_state_and_common_credentials() {
        for key in [
            "TMUX",
            "CUDA_VISIBLE_DEVICES",
            "GFLOW_JOB_ID",
            "AWS_SECRET_ACCESS_KEY",
            "api_token",
            "SSH_AUTH_SOCK",
            "PASSWORD",
        ] {
            assert!(!forward_variable(OsStr::new(key)), "{key}");
        }
        for key in [
            "CONDA_PREFIX",
            "PATH",
            "LD_LIBRARY_PATH",
            "SUBMISSION",
            "TOKENIZERS_PARALLELISM",
        ] {
            assert!(forward_variable(OsStr::new(key)), "{key}");
        }
    }

    #[test]
    fn classify_status_separates_permanent_and_transient_errors() {
        assert!(classify_status(reqwest::StatusCode::UNAUTHORIZED).is_some());
        assert!(classify_status(reqwest::StatusCode::FORBIDDEN).is_some());
        assert!(classify_status(reqwest::StatusCode::NOT_FOUND).is_some());
        assert!(classify_status(reqwest::StatusCode::CONFLICT).is_some());
        assert!(classify_status(reqwest::StatusCode::UPGRADE_REQUIRED).is_some());
        assert!(classify_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR).is_none());
        assert!(classify_status(reqwest::StatusCode::SERVICE_UNAVAILABLE).is_none());
    }

    #[test]
    fn build_systemd_run_args_configures_on_failure_restart() {
        let queue = Queue {
            owner: 1000,
            id: uuid::Uuid::nil(),
        };
        let env = vec![(OsString::from("HOME"), OsString::from("/home/alice"))];
        let args: Vec<String> = build_systemd_run_args(queue, Path::new("/usr/bin/gflow"), &env)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--user".to_string()));
        assert!(args.contains(&"--collect".to_string()));
        assert!(args.contains(&format!("--unit={}", unit_name(queue))));
        assert!(args.contains(&"Restart=on-failure".to_string()));
        assert!(args.contains(&"RestartSec=1".to_string()));
        assert!(args.contains(&"--setenv=HOME=/home/alice".to_string()));
        assert_eq!(
            &args[args.len() - 3..],
            &["--", "/usr/bin/gflow", "_runner"]
        );
    }

    #[tokio::test]
    async fn probe_does_not_wake_idle_wait_while_wake_does() {
        let name = format!("gflow-runner-test-{}-{}", uid(), uuid::Uuid::new_v4());
        let address = SocketAddr::from_abstract_name(&name).unwrap();
        let listener = std::os::unix::net::UnixListener::bind_addr(&address).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = UnixListener::from_std(listener).unwrap();

        let waiter = tokio::spawn(async move {
            wait_for_wake(&listener, Instant::now() + Duration::from_secs(3)).await
        });

        // Probe must be ACKed without completing `wait_for_wake`.
        assert!(send_control(&name, OP_PROBE).await.unwrap());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());

        // Wake must be ACKed and complete `wait_for_wake` with `true`.
        assert!(send_control(&name, OP_WAKE).await.unwrap());
        assert!(waiter.await.unwrap().unwrap());
    }

    #[test]
    fn dir_has_lease_markers_detects_started_and_done_only() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir_has_lease_markers(dir.path()));
        fs::write(dir.path().join("1.log"), b"output").unwrap();
        assert!(!dir_has_lease_markers(dir.path()));
        fs::write(dir.path().join("1.started"), b"").unwrap();
        assert!(dir_has_lease_markers(dir.path()));
        fs::remove_file(dir.path().join("1.started")).unwrap();
        fs::write(dir.path().join("1.done"), b"0").unwrap();
        assert!(dir_has_lease_markers(dir.path()));
    }
}
