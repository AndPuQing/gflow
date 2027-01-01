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
    ffi::OsStr,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::{
        fd::{AsFd, OwnedFd},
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
    time::{timeout, Instant},
};

const IDLE: Duration = Duration::from_secs(30);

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
        "gflow-runner-{}-{}-{}-{}",
        super::VERSION,
        uid(),
        queue.owner,
        queue.id
    )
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

/// Only a wake-up travels over the local socket. The queue has already
/// accepted the batch, so a failed handshake can always be retried.
pub(crate) async fn wake(queue: Queue) -> Result<()> {
    timeout(Duration::from_secs(10), connect(queue)).await?
}

async fn connect(queue: Queue) -> Result<()> {
    let name = socket(queue);
    let address = SocketAddr::from_abstract_name(&name)?;
    for _ in 0..5 {
        match UnixStream::connect(format!("\0{name}")).await {
            Ok(mut stream) => {
                ensure!(
                    stream.peer_cred()?.uid() == uid(),
                    "Unexpected local runner owner"
                );
                match stream.read_u8().await {
                    Ok(1) => return Ok(()),
                    Ok(_) => anyhow::bail!("Incompatible local runner"),
                    Err(_) => continue,
                }
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
            Err(e) => return Err(e.into()),
        }
        // Linux bind is the startup lock. Only the winner spawns a runner,
        // passing the already listening socket on fd 0. No stale socket files.
        match std::os::unix::net::UnixListener::bind_addr(&address) {
            Ok(listener) => {
                let mut cmd = Command::new(crate::multicall::multicall_executable()?);
                cmd.arg("_runner")
                    .stdin(OwnedFd::from(listener))
                    .env_clear();
                for key in [
                    "HOME",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "LD_LIBRARY_PATH",
                ] {
                    if let Some(value) = std::env::var_os(key) {
                        cmd.env(key, value);
                    }
                }
                spawn(cmd).context("Cannot start local runner")?;
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => (),
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("Local runner did not start")
}

async fn accept(listener: &UnixListener) -> Result<()> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        if stream.peer_cred()?.uid() == uid() && stream.write_u8(1).await.is_ok() {
            return Ok(());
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
    async fn connect(&self) -> Result<Channel<reqwest::Upgraded>> {
        let request = self
            .client
            .post(format!("http://localhost{LEASE}"))
            .header("connection", "upgrade")
            .header("upgrade", PROTOCOL);
        let response = self.queue.send(request).await?.error_for_status()?;
        ensure!(
            response.status() == reqwest::StatusCode::SWITCHING_PROTOCOLS,
            "Expected an upgraded lease connection"
        );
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

    async fn session(&mut self, watch: &Watch, backoff: &mut Duration) -> Result<()> {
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
                    ensure!(last_response.elapsed() < GRACE, "Scheduler stopped responding");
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
    let listener =
        std::os::unix::net::UnixListener::from(io::stdin().as_fd().try_clone_to_owned()?);
    ensure!(
        listener.local_addr()?.as_abstract_name() == Some(socket(queue).as_bytes()),
        "Unexpected runner socket"
    );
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
    let mut delay = IDLE;
    let mut backoff = Duration::from_millis(100);
    loop {
        match timeout(delay, accept(&listener)).await {
            Ok(result) => result?,
            Err(_) if delay == IDLE => return Ok(()),
            Err(_) => (),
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
                        incoming?;
                        woken = true;
                    }
                }
            }
        };
        match result {
            Ok(()) => delay = if woken { Duration::ZERO } else { IDLE },
            Err(_) => {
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
}
