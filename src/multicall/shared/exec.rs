//! A subreaper is started only for a granted job. It outlives the user's
//! runner and records completion only after every descendant has exited.
use anyhow::{ensure, Context, Result};
use gflow::core::job::Job;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::time::{sleep_until, Instant};

fn open_log(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.with_extension("log"))
        .context("Cannot open job log")?;
    ensure!(file.metadata()?.is_file(), "Expected a regular log file");
    Ok(file)
}

pub(crate) async fn run(args: &[OsString]) -> Result<()> {
    if let [flag, path] = args {
        ensure!(flag == "--supervise", "Unexpected execution mode");
        return supervise(Path::new(path)).await;
    }
    let [file] = args else {
        anyhow::bail!("Expected a local job record")
    };
    let path = Path::new(file);
    let job: Job = serde_json::from_slice(&fs::read(path)?)?;
    fs::remove_file(path)?;
    let mut log = open_log(path)?;
    let code = match payload(&job, path, &log) {
        Ok(code) => code,
        Err(err) => {
            writeln!(log, "gflow: {err:#}")?;
            127
        }
    };
    super::write_json(&path.with_extension("exit"), &code)
}

fn payload(job: &Job, path: &Path, log: &File) -> Result<i32> {
    let spec = job.shared.as_ref().context("Missing job metadata")?;
    let substitute = |arg: &str| {
        if job.parameters.is_empty() {
            Ok(arg.to_owned())
        } else {
            gflow::utils::substitute_parameters(arg, &job.parameters)
        }
    };
    let argv = if let Some(script) = &job.script {
        vec![
            "/bin/bash".to_owned(),
            substitute(script.to_str().context("Invalid script path")?)?,
        ]
    } else if !spec.argv.is_empty() {
        spec.argv
            .iter()
            .map(|arg| substitute(arg))
            .collect::<Result<Vec<_>>>()?
    } else {
        // Stdin scripts can exceed the kernel's limit on a single argv entry.
        let script = path.with_extension("sh");
        let command = substitute(job.command.as_deref().context("Missing command")?)?;
        super::write_private(&script, command.as_bytes())?;
        vec![
            "/bin/bash".to_owned(),
            script.to_str().context("Invalid script path")?.to_owned(),
        ]
    };
    let (program, args) = argv.split_first().context("Empty argv")?;
    let mut command = if let Some(name) = job
        .conda_env
        .as_deref()
        .filter(|name| std::env::var("CONDA_DEFAULT_ENV").as_deref() != Ok(*name))
    {
        let mut cmd = Command::new("conda");
        cmd.args(["run", "--no-capture-output", "--name", name, program]);
        cmd
    } else {
        Command::new(program)
    };
    command
        .args(args)
        .current_dir(&job.run_dir)
        .env_remove("GFLOW_LOG_PATH")
        .env("GFLOW_JOB_ID", job.id.to_string())
        .env(
            "GFLOW_ARRAY_TASK_ID",
            job.task_id.unwrap_or_default().to_string(),
        );
    if spec.tmux {
        // Keep the path out of both tmux format expansion and shell syntax.
        let result = Command::new("tmux")
            .args([
                "-L",
                &super::socket(spec.token, job.id),
                "pipe-pane",
                "-t",
                "main",
                "-o",
                r#"exec /bin/cat >> "$GFLOW_LOG_PATH""#,
            ])
            .status()?;
        ensure!(result.success(), "Could not enable tmux logging");
    } else {
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
    }
    let mask = spec.umask & 0o777;
    // SAFETY: only the async-signal-safe umask syscall runs after fork.
    unsafe {
        command.pre_exec(move || {
            libc::umask(mask);
            Ok(())
        });
    }
    let status = command
        .status()
        .context("Cannot start job in its working directory")?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

fn launch(job: &Job, path: &Path) -> Result<()> {
    let spec = job.shared.as_ref().context("Missing job metadata")?;
    // Keep using this executable even if uv upgrades the installation.
    let exe = format!("/proc/{}/exe", std::process::id());
    let mut command = if spec.tmux {
        let mut c = Command::new("tmux");
        c.args([
            "-L",
            &super::socket(spec.token, job.id),
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "main",
            "--",
        ])
        .arg(&exe)
        .env("GFLOW_LOG_PATH", path.with_extension("log"));
        c
    } else {
        Command::new(&exe)
    };
    command
        .arg("_exec")
        .arg(path)
        // Only the supervisor holds the per-attempt lock on stdin.
        .stdin(Stdio::null());
    // SAFETY: only async-signal-safe calls run after fork.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = command.spawn().context("Failed to launch job")?;
    if spec.tmux {
        ensure!(child.wait()?.success(), "tmux failed to start")
    };
    // The subreaper, including in direct mode, owns all subsequent waitpid calls.
    Ok(())
}

// Only this single-threaded process reaps children. An exited child cannot
// have its PID reused between listing it and signalling it until we reap it.
fn empty() -> Result<bool> {
    loop {
        // SAFETY: Calling waitpid with a null status pointer and WNOHANG is
        // valid POSIX usage; this single-threaded subreaper owns all child reaping.
        let waited = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        match waited {
            0 => return Ok(false),
            -1 => {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ECHILD) => return Ok(true),
                    Some(libc::EINTR) => continue,
                    _ => return Err(error.into()),
                }
            }
            _ => continue,
        }
    }
}

// A terminating parent can leave new orphans to the subreaper. Reap and
// signal the next generation on SIGCHLD, with one deadline for escalation.
async fn cancel(children: &mut Signal) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !empty()? {
        let force = Instant::now() >= deadline;
        for pid in fs::read_to_string("/proc/thread-self/children")?.split_whitespace() {
            let pid = pid.parse::<i32>()?;
            ensure!(pid > 1, "Unexpected child PID");
            // SAFETY: `pid > 1` is validated above, and exited children are not
            // reaped while this single-threaded process is in `cancel`.
            unsafe {
                libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM });
            }
        }
        tokio::select! {
            _ = children.recv() => {}
            _ = sleep_until(deadline), if !force => {}
        }
    }
    Ok(())
}

fn prepare(path: &Path) -> Result<(Job, Signal, super::watch::Watch)> {
    let job: Job = serde_json::from_slice(&fs::read(path)?)?;
    // SAFETY: both settings affect only this job's single-threaded supervisor.
    unsafe {
        ensure!(
            libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0,
            "Cannot become a child subreaper"
        );
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    // Subscribe before spawning, including for a command that exits immediately.
    let children = signal(SignalKind::child())?;
    let watch = super::watch::Watch::new(path.parent().context("Missing lease directory")?, false)?;
    Ok((job, children, watch))
}

async fn wait_for_tree(
    path: &Path,
    children: &mut Signal,
    watch: &super::watch::Watch,
) -> Result<Option<i32>> {
    let stop = path.with_extension("cancel");
    while !empty()? {
        if stop.try_exists()? {
            cancel(children).await?;
            break;
        }
        tokio::select! {
            _ = children.recv() => {}
            event = watch.changed(Some(&stop)) => { event?; }
        }
    }
    Ok(fs::read(path.with_extension("exit"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok()))
}

async fn supervise(path: &Path) -> Result<()> {
    let stop = path.with_extension("cancel");
    let result = match prepare(path) {
        Ok((job, mut children, watch)) => {
            if stop.try_exists()? {
                Ok(None)
            } else if let Err(error) = launch(&job, path) {
                cancel(&mut children).await?;
                Err(error)
            } else {
                Ok(wait_for_tree(path, &mut children, &watch).await?)
            }
        }
        Err(error) => Err(error),
    };
    // A setup failure (including exhausted inotify resources) is a known
    // failure. Never report an exit if monitoring a live job failed.
    let code = result.unwrap_or_else(|error| {
        if let Ok(mut log) = open_log(path) {
            let _ = writeln!(log, "gflow: {error:#}");
        }
        Some(127)
    });
    // The pane's .exit alone says nothing about orphaned workers.
    super::write_json(&path.with_extension("done"), &code)?;
    // A close event can be delivered before the kernel drops the flock.
    // Unlock first so the runner can always collect .done on that event.
    File::from(io::stdin().as_fd().try_clone_to_owned()?).unlock()?;
    Ok(())
}
