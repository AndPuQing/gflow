use super::{escalate_group, group_exit_check, TERMINATE_GRACE};
use anyhow::{Context, Result};
use gflow::core::executor::{ExecutionResult, ExecutionStatus, Executor, ExitCheck};
use gflow::core::job::Job;
use gflow::utils::substitute_parameters;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const RUNNER_METADATA_VERSION: u32 = 1;

/// A spawned runner tracked locally for child reaping. The durable metadata is
/// the source of truth used by a fresh daemon instance.
pub(super) struct TrackedProcess {
    /// Runner pid, which equals the process group id because the runner calls
    /// `setsid()` before exec.
    pub(super) pid: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RunnerMetadata {
    version: u32,
    job_id: u32,
    pid: i32,
    pgid: i32,
    /// Linux `/proc/<pid>/stat` start time. `None` on platforms without procfs.
    #[serde(default)]
    start_time: Option<u64>,
    result_path: std::path::PathBuf,
}

#[derive(Debug, Deserialize)]
pub(super) struct RunnerResultFile {
    job_id: u32,
    exit_code: i32,
    #[serde(default)]
    signal: Option<i32>,
}

/// Process-backed executor. Each job is owned by an independent shell runner
/// in its own session. The runner writes an atomic result file after the
/// payload exits, so a new daemon can adopt the process or collect its result.
pub struct ProcessExecutor {
    /// Kept for child reaping while this daemon is alive. Re-adoption never
    /// relies on this registry; it reads the durable runner metadata instead.
    pub(super) processes: Arc<Mutex<HashMap<u32, TrackedProcess>>>,
}

impl Default for ProcessExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessExecutor {
    pub fn new() -> Self {
        Self {
            processes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn is_alive(pid: i32) -> bool {
        gflow::platform::process::pid_exists(pid)
    }

    pub(super) fn group_is_alive(pgid: i32) -> bool {
        gflow::platform::process::ProcessGroupId::new(pgid)
            .is_some_and(gflow::platform::process::process_group_exists)
    }

    fn process_start_time(pid: i32) -> Option<u64> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let end = stat.rfind(')')?;
        let mut fields = stat.get(end + 1..)?.split_whitespace();
        let _state = fields.next()?;
        let _ppid = fields.next()?;
        let fields: Vec<_> = fields.collect();
        fields.get(17)?.parse().ok()
    }

    fn process_identity_matches(metadata: &RunnerMetadata) -> bool {
        if !Self::is_alive(metadata.pid) {
            return false;
        }

        let current_pgid = gflow::platform::process::pgid_of(metadata.pid)
            .map(|p| p.get())
            .unwrap_or(-1);
        if current_pgid != metadata.pgid {
            return false;
        }

        metadata
            .start_time
            .map(|expected| Self::process_start_time(metadata.pid) == Some(expected))
            .unwrap_or(true)
    }

    fn write_json_atomic<T: Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("JSON path has no parent: {}", path.display()))?;
        let tmp_path = parent.join(format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("runner"),
            std::process::id()
        ));
        let bytes = serde_json::to_vec(value)?;
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    fn metadata(job_id: u32) -> Result<RunnerMetadata> {
        let path = gflow::paths::get_runner_metadata_path(job_id)?;
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn result(job_id: u32) -> Option<ExecutionResult> {
        let path = gflow::paths::get_runner_result_path(job_id).ok()?;
        let bytes = fs::read(path).ok()?;
        let result = match serde_json::from_slice::<RunnerResultFile>(&bytes) {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(job_id, %error, "Ignoring incomplete runner result file");
                return None;
            }
        };
        if result.job_id != job_id {
            tracing::warn!(
                expected_job_id = job_id,
                result_job_id = result.job_id,
                "Ignoring runner result for a different job"
            );
            return None;
        }
        Some(ExecutionResult {
            job_id,
            exit_code: Some(result.exit_code),
            signal: result.signal,
        })
    }

    fn remove_runner_files(job_id: u32) {
        for path in [
            gflow::paths::get_runner_metadata_path(job_id).ok(),
            gflow::paths::get_runner_result_path(job_id).ok(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(path);
        }
    }

    fn status_from_metadata(&self, job_id: u32) -> ExecutionStatus {
        if let Some(result) = Self::result(job_id) {
            return ExecutionStatus::Finished(result);
        }

        let Ok(metadata) = Self::metadata(job_id) else {
            return self
                .processes
                .lock()
                .unwrap()
                .get(&job_id)
                .filter(|process| Self::is_alive(process.pid))
                .map(|_| ExecutionStatus::Running)
                .unwrap_or(ExecutionStatus::Missing);
        };

        if metadata.version != RUNNER_METADATA_VERSION || metadata.job_id != job_id {
            tracing::warn!(
                job_id,
                "Ignoring runner metadata with an incompatible identity"
            );
            return ExecutionStatus::Missing;
        }

        if Self::process_identity_matches(&metadata) {
            ExecutionStatus::Running
        } else {
            ExecutionStatus::Missing
        }
    }

    pub(super) fn build_user_command(job: &Job) -> Result<String> {
        let mut user_command = String::new();

        if let Some(script) = &job.script {
            if let Some(script_str) = script.to_str() {
                user_command.push_str(&format!("bash {}", shell_escape::escape(script_str.into())));
            }
        } else if let Some(cmd) = &job.command {
            let substituted = substitute_parameters(cmd, &job.parameters)?;
            user_command.push_str(&substituted);
        } else {
            anyhow::bail!("Job {} has neither a script nor a command", job.id);
        }

        if let Some(conda_env) = &job.conda_env {
            user_command = format!(
                "{} && {}",
                conda_activation_command(job, conda_env)?,
                user_command
            );
        }

        Ok(user_command)
    }

    /// Build the detached runner shell. The payload is executed by a nested
    /// bash so `exit` in user input cannot skip the result write performed by
    /// the outer runner.
    pub(super) fn build_runner_command(job: &Job, result_path: &std::path::Path) -> Result<String> {
        let user_command = Self::build_user_command(job)?;
        let payload = shell_escape::escape(user_command.into());
        let result = shell_escape::escape(result_path.to_string_lossy());

        Ok(format!(
            "bash -c {payload}\n\
             status=$?\n\
             finished_at=$(date +%s 2>/dev/null || printf 0)\n\
             tmp={result}.tmp.$$\n\
             printf '{{\"version\":1,\"job_id\":{job_id},\"exit_code\":%s,\"signal\":null,\"finished_at_unix_secs\":%s}}\\n' \"$status\" \"$finished_at\" > \"$tmp\" && mv -f \"$tmp\" {result}\n\
             exit \"$status\"",
            job_id = job.id,
        ))
    }
}

/// Build the shell fragment that activates `conda_env` in the job shell.
///
/// The process runner is a non-interactive, non-login `bash -c`, so it never
/// loads the user's rc files. Source conda's init script explicitly so
/// `conda activate` is available in the shell that runs the payload.
fn conda_activation_command(job: &Job, conda_env: &str) -> Result<String> {
    let root = locate_conda_root().with_context(|| {
        format!(
            "Job {} needs conda environment '{}' but no conda installation was found. \
             gflowd checked $CONDA_EXE, $PATH, $CONDA_PREFIX, and common install locations \
             ($HOME/miniconda3, $HOME/anaconda3, /opt/conda, ...)",
            job.id, conda_env
        )
    })?;
    let init_script = root.join("etc/profile.d/conda.sh");
    Ok(format!(
        "source {} && conda activate {}",
        shell_escape::escape(init_script.to_string_lossy().into_owned().into()),
        shell_escape::escape(conda_env.into())
    ))
}

/// Locate the root of a conda installation, i.e. the directory containing
/// `etc/profile.d/conda.sh`. Detection uses the daemon's inherited
/// environment because the job may start after the submitting shell exits.
/// The order keeps explicit runtime hints ahead of filesystem fallbacks.
#[cfg(not(windows))]
pub(super) fn locate_conda_root() -> Option<PathBuf> {
    locate_conda_root_impl(":")
}

#[cfg(windows)]
pub(super) fn locate_conda_root() -> Option<PathBuf> {
    locate_conda_root_impl(";")
}

fn locate_conda_root_impl(path_sep: &str) -> Option<PathBuf> {
    fn has_conda_init(root: &Path) -> bool {
        root.join("etc/profile.d/conda.sh").is_file()
    }

    /// Validate a candidate and return its canonical path. This also handles
    /// platform aliases such as macOS `/var` -> `/private/var`.
    fn accept(root: &Path) -> Option<PathBuf> {
        has_conda_init(root).then(|| fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
    }

    /// Standard installs expose either `<root>/bin/conda` or the
    /// `<root>/condabin/conda` shell shim. Resolve symlinks before inspecting
    /// the parent so links such as `/usr/bin/conda` still work.
    fn root_of_exe(exe: &Path) -> Option<PathBuf> {
        let resolved = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let bin = resolved.parent()?;
        let bin_name = bin.file_name()?.to_str()?;
        if bin_name != "bin" && bin_name != "condabin" {
            return None;
        }
        Some(bin.parent()?.to_path_buf())
    }

    if let Ok(exe) = env::var("CONDA_EXE") {
        if let Some(root) = root_of_exe(Path::new(&exe)) {
            if let Some(root) = accept(&root) {
                return Some(root);
            }
        }
    }

    if let Ok(paths) = env::var("PATH") {
        for dir in paths.split(path_sep) {
            if dir.is_empty() {
                continue;
            }
            let exe = Path::new(dir).join("conda");
            if let Some(root) = root_of_exe(&exe) {
                if let Some(root) = accept(&root) {
                    return Some(root);
                }
            }
        }
    }

    if let Ok(prefix) = env::var("CONDA_PREFIX") {
        let mut candidate = PathBuf::from(prefix);
        for _ in 0..3 {
            if let Some(root) = accept(&candidate) {
                return Some(root);
            }
            match candidate.parent() {
                Some(parent) => candidate = parent.to_path_buf(),
                None => break,
            }
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(home) = env::var("HOME") {
        for name in [
            "miniconda3",
            "miniforge3",
            "anaconda3",
            "mambaforge",
            "conda",
        ] {
            candidates.push(Path::new(&home).join(name));
        }
    }
    for base in ["/opt", "/usr/local", "/usr/share"] {
        for name in ["conda", "miniconda3", "miniforge3", "anaconda3"] {
            candidates.push(Path::new(base).join(name));
        }
    }
    candidates.iter().find_map(|candidate| accept(candidate))
}

#[cfg(unix)]
fn detach_with_setsid() -> Result<(), std::io::Error> {
    gflow::platform::process::detach_session()
}

impl Executor for ProcessExecutor {
    fn kind(&self) -> &'static str {
        "process"
    }

    fn execute(&self, job: &Job) -> Result<()> {
        // A fast payload can publish its result before the parent writes
        // the PID metadata. Both files need their directory at spawn time.
        let runner_dir = gflow::paths::get_runner_dir()?;
        fs::create_dir_all(&runner_dir).with_context(|| {
            format!("Failed to create runner directory {}", runner_dir.display())
        })?;
        let metadata_path = gflow::paths::get_runner_metadata_path(job.id)?;
        let result_path = gflow::paths::get_runner_result_path(job.id)?;
        let log_path = gflow::paths::prepare_log_file_path(job.id)?;
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Keep command-construction failures visible in the job log. In
        // particular, a missing conda installation is detected before a
        // runner can be spawned.
        let mut log_file = fs::File::create(&log_path)
            .with_context(|| format!("Failed to create log file {}", log_path.display()))?;

        let runner_command = match Self::build_runner_command(job, &result_path) {
            Ok(command) => command,
            Err(error) => {
                let _ = writeln!(
                    log_file,
                    "gflow: failed to prepare job {} for execution: {error:#}",
                    job.id
                );
                return Err(error);
            }
        };
        Self::remove_runner_files(job.id);

        let stderr_file = log_file
            .try_clone()
            .context("Failed to clone log file handle")?;

        let mut command = Command::new("bash");
        command
            .arg("-c")
            .arg(&runner_command)
            .current_dir(&job.run_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file))
            .env("GFLOW_ARRAY_TASK_ID", job.task_id.unwrap_or(0).to_string());

        if let Some(gpu_ids) = &job.gpu_ids {
            command.env(
                "CUDA_VISIBLE_DEVICES",
                gpu_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }

        // Detach the runner into its own session/process group so it survives
        // daemon exit and the whole group can be signalled with kill(-pgid, ...).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `detach_with_setsid` only calls async-signal-safe `setsid()`
            // in the freshly forked single-threaded child before exec.
            unsafe {
                command.pre_exec(detach_with_setsid);
            }
        }

        let mut child = command.spawn().with_context(|| {
            format!(
                "Failed to spawn runner for job {}: bash -c {:?}",
                job.id, runner_command
            )
        })?;
        let pid = child.id() as i32;
        let pgid = pid;
        let metadata = RunnerMetadata {
            version: RUNNER_METADATA_VERSION,
            job_id: job.id,
            pid,
            pgid,
            start_time: Self::process_start_time(pid),
            result_path,
        };

        if let Err(error) = Self::write_json_atomic(&metadata_path, &metadata) {
            if let Some(group) = gflow::platform::process::ProcessGroupId::new(pgid) {
                let _ = gflow::platform::process::signal_group(group, libc::SIGKILL);
            }
            let _ = child.wait();
            return Err(error).context("Failed to persist runner metadata");
        }

        self.processes
            .lock()
            .unwrap()
            .insert(job.id, TrackedProcess { pid: pgid });

        // Reap the runner while this daemon is alive. The result file remains
        // durable until the scheduler transitions the job and calls cleanup.
        let processes = Arc::clone(&self.processes);
        let job_id = job.id;
        std::thread::spawn(move || {
            let _wait_result = child.wait();
            let mut registry = processes.lock().unwrap();
            registry.remove(&job_id);
        });

        tracing::info!(job_id = job.id, pid, "Spawned durable job runner");
        Ok(())
    }

    fn execution_status(&self, job_id: u32, _run_name: Option<&str>) -> ExecutionStatus {
        self.status_from_metadata(job_id)
    }

    fn collect_finished(&self) -> Vec<ExecutionResult> {
        let Ok(dir) = gflow::paths::get_runner_dir() else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };

        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                    || path.file_name()?.to_str()?.contains(".result.")
                {
                    return None;
                }
                let metadata =
                    serde_json::from_slice::<RunnerMetadata>(&fs::read(path).ok()?).ok()?;
                let result = Self::result(metadata.job_id)?;
                Some(result)
            })
            .collect()
    }

    fn terminate(&self, job_id: u32, run_name: Option<&str>) -> Result<()> {
        self.terminate_tracked(job_id, run_name, None).map(drop)
    }

    fn terminate_tracked(
        &self,
        job_id: u32,
        _run_name: Option<&str>,
        wake: Option<Arc<Notify>>,
    ) -> Result<Option<ExitCheck>> {
        let metadata = Self::metadata(job_id).ok();
        let (pid, pgid) = metadata
            .as_ref()
            .map(|metadata| (metadata.pid, metadata.pgid))
            .or_else(|| {
                self.processes
                    .lock()
                    .unwrap()
                    .get(&job_id)
                    .map(|process| (process.pid, process.pid))
            })
            .unwrap_or((0, 0));
        if pid <= 1 || pgid <= 1 {
            anyhow::ensure!(wake.is_none(), "No process identity for job {job_id}");
            return Ok(None);
        }
        if let Some(metadata) = metadata.as_ref() {
            if !Self::process_identity_matches(metadata) {
                // A group leader can exit before its workers. Do not signal
                // an unverified identity, or release its resources early.
                return Ok(group_exit_check(pgid, &wake));
            }
        }

        // SIGTERM to the whole process group, then escalate to SIGKILL after a
        // grace period in the background (never blocks the scheduler).
        let Some(group) = gflow::platform::process::ProcessGroupId::new(pgid) else {
            return Ok(None);
        };
        if let Err(err) = gflow::platform::process::signal_group(group, libc::SIGTERM) {
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(err.into());
        }

        Ok(escalate_group(pgid, &[libc::SIGKILL], wake))
    }

    fn is_running(&self, job_id: u32, run_name: Option<&str>) -> bool {
        matches!(
            self.execution_status(job_id, run_name),
            ExecutionStatus::Running
        )
    }

    fn cleanup(&self, job: &Job) {
        Self::remove_runner_files(job.id);
        if let Ok(mut processes) = self.processes.lock() {
            processes.remove(&job.id);
        }
    }

    fn shutdown(&self) {
        let mut groups: HashMap<i32, i32> = HashMap::new();
        if let Ok(dir) = gflow::paths::get_runner_dir() {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(metadata) = serde_json::from_slice::<RunnerMetadata>(
                        &fs::read(path).unwrap_or_default(),
                    ) {
                        if Self::process_identity_matches(&metadata) {
                            groups.insert(metadata.pgid, metadata.pid);
                        }
                    }
                }
            }
        }
        if let Ok(processes) = self.processes.lock() {
            for process in processes.values() {
                groups.entry(process.pid).or_insert(process.pid);
            }
        }
        if groups.is_empty() {
            return;
        }

        tracing::info!(processes = groups.len(), "Terminating managed job runners");
        for &pgid in groups.keys() {
            if let Some(group) = gflow::platform::process::ProcessGroupId::new(pgid) {
                let _ = gflow::platform::process::signal_group(group, libc::SIGTERM);
            }
        }

        let deadline = Instant::now() + TERMINATE_GRACE;
        while Instant::now() < deadline {
            if groups.keys().all(|pgid| !Self::group_is_alive(*pgid)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        for (pgid, pid) in groups {
            tracing::warn!(pid, pgid, "Process group survived SIGTERM, sending SIGKILL");
            if let Some(group) = gflow::platform::process::ProcessGroupId::new(pgid) {
                let _ = gflow::platform::process::signal_group(group, libc::SIGKILL);
            }
        }
    }
}
