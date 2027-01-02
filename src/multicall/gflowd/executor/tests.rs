use super::process::*;
use super::*;
use crate::test_support::enter_with_paths;
use gflow::core::executor::{ExecutionStatus, Executor};
use gflow::core::job::Job;
use gflow::core::job::JobState;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

fn job_with_command(id: u32, command: &str) -> Job {
    Job {
        id,
        command: Some(command.into()),
        state: JobState::Queued,
        run_dir: std::env::current_dir().unwrap(),
        ..Default::default()
    }
}

#[test]
fn tmux_batch_liveness_matches_full_session_names() {
    if !crate::test_support::enter_with_tmux(&mut Command::new("tmux")) {
        return;
    }
    let prefix = format!("gflow-test-batch-liveness-{}", std::process::id());
    let requested = format!("{prefix}\nsibling");
    let created = match Command::new("tmux")
        .args([
            "new-session",
            "-dP",
            "-F",
            "#{session_id}\t#{session_name}",
            "-s",
            &requested,
            "sleep",
            "20",
        ])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => {
            eprintln!("Skipping tmux batch liveness test: tmux not usable");
            return;
        }
    };
    // Newer tmux releases escape control characters in stored names.
    let created = std::str::from_utf8(&created.stdout).unwrap();
    let (session_id, session_name) = created
        .strip_suffix('\n')
        .and_then(|line| line.split_once('\t'))
        .expect("tmux should print the session ID and name");

    let mut jobs = [
        Job {
            id: 1,
            state: JobState::Running,
            run_name: Some(prefix.into()),
            ..Job::default()
        },
        Job {
            id: 2,
            state: JobState::Running,
            run_name: Some(session_name.into()),
            ..Job::default()
        },
    ];
    TmuxExecutor.annotate_liveness(&mut jobs);
    let cleanup = Command::new("tmux")
        .args(["kill-session", "-t", session_id])
        .output()
        .unwrap();
    assert!(cleanup.status.success(), "{cleanup:?}");

    assert_eq!(jobs[0].alive, Some(false));
    assert_eq!(jobs[1].alive, Some(true));
}

/// A process group may contain only zombies after its live processes are
/// stopped, especially when PID 1 does not reap orphans promptly. `kill(-pgid,
/// 0)` still succeeds for zombies, so use this for the test's liveness checks.
fn group_has_live_processes(pgid: i32) -> bool {
    let output = Command::new("ps").args(["-eo", "pgid=,stat="]).output();
    let Ok(output) = output else {
        return ProcessExecutor::group_is_alive(pgid);
    };
    if !output.status.success() {
        return ProcessExecutor::group_is_alive(pgid);
    }
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        let mut fields = line.split_whitespace();
        let group = fields.next().and_then(|value| value.parse::<i32>().ok());
        let state = fields.next();
        group == Some(pgid) && state.is_some_and(|state| !state.starts_with('Z'))
    })
}

/// Kill the session and any captured process group if the test panics before
/// its normal cleanup.
struct TmuxTestGuard {
    name: String,
    pgid: Option<i32>,
}

impl TmuxTestGuard {
    fn new(name: String) -> Self {
        Self { name, pgid: None }
    }
}

impl Drop for TmuxTestGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            // SAFETY: `pgid` was captured from this test's spawned tmux session
            // leader and is negated to target only that test process group.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = gflow::tmux::kill_session(&self.name);
    }
}

#[test]
fn test_tmux_terminate_stops_background_children_that_ignore_sigint() {
    if !crate::test_support::enter_with_tmux(&mut Command::new("tmux")) {
        return;
    }
    let name = format!(
        "gflow-test-cancel-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    let session = match gflow::tmux::TmuxSession::create(name.clone()) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("Skipping the tmux cancel test: {error}");
            return;
        }
    };
    let mut guard = TmuxTestGuard::new(name.clone());
    // A non-interactive shell starts background commands with SIGINT ignored,
    // as in a job script that starts workers with `&`.
    session
        .try_send_command("bash -c 'sleep 300 & sleep 300 & wait'")
        .unwrap();

    // The shell and the job may take a while to start on a loaded CI runner.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut pgid = None;
    while pgid.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        pgid = gflow::tmux::foreground_job_pgid(&name);
    }
    let pgid = pgid.expect("the job command did not start in the pane");
    guard.pgid = Some(pgid);
    assert!(group_has_live_processes(pgid));

    TmuxExecutor.terminate(0, Some(name.as_str())).unwrap();

    let deadline = Instant::now() + 2 * TERMINATE_GRACE + Duration::from_secs(2);
    while group_has_live_processes(pgid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let alive = group_has_live_processes(pgid);
    assert!(!alive, "the job's background children survived the cancel");
}

#[test]
fn test_runner_command_records_exit_code_without_http_reporting() {
    let job = job_with_command(123, "echo hello");
    let result_path = PathBuf::from("/tmp/runner.result.json");
    let command = ProcessExecutor::build_runner_command(&job, &result_path).unwrap();
    assert!(command.contains("bash -c"));
    assert!(command.contains("exit_code"));
    assert!(command.contains("runner.result.json"));
    assert!(!command.contains("gcancel"));
}

#[test]
fn test_runner_command_isolates_payload_exit() {
    let job = job_with_command(456, "exit 7");
    let command =
        ProcessExecutor::build_runner_command(&job, PathBuf::from("/tmp/result").as_path())
            .unwrap();
    assert!(command.contains("bash -c 'exit 7'"));
    assert!(command.contains("exit \"$status\""));
}

#[test]
fn test_runner_command_rejects_empty_job() {
    let job = Job {
        id: 1,
        state: JobState::Queued,
        run_dir: std::env::current_dir().unwrap(),
        ..Default::default()
    };
    assert!(
        ProcessExecutor::build_runner_command(&job, PathBuf::from("/tmp/result").as_path())
            .is_err()
    );
}

#[test]
fn test_tmux_wrapped_command_still_escapes_for_terminal_injection() {
    let executor = TmuxExecutor;
    let job = job_with_command(100, r#"echo "hello world""#);
    let wrapped = executor.generate_wrapped_command(&job).unwrap();
    assert_eq!(
        wrapped,
        r#"bash -c "echo \"hello world\" && gcancel --finish 100 || gcancel --fail 100""#
    );
}

// ── conda environment tests ─────────────────────────────────────────────

fn make_fake_conda_root(init_extra: &str) -> PathBuf {
    let root = PathBuf::from("fakeroot");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join("etc/profile.d")).unwrap();
    fs::write(root.join("bin/conda"), "#!/bin/sh\n").unwrap();
    fs::write(
        root.join("etc/profile.d/conda.sh"),
        format!("# fake conda init\n{init_extra}\n"),
    )
    .unwrap();
    fs::canonicalize(&root).unwrap_or(root)
}

#[test]
fn test_conda_root_located_from_conda_exe() {
    if !enter_with_paths(&[("CONDA_EXE", "fakeroot/bin/conda")]) {
        return;
    }
    let root = make_fake_conda_root("");
    assert_eq!(locate_conda_root().unwrap(), root);
}

#[test]
fn test_conda_root_located_from_path() {
    if !enter_with_paths(&[("PATH", "fakeroot/bin")]) {
        return;
    }
    let root = make_fake_conda_root("");
    assert_eq!(locate_conda_root().unwrap(), root);
}

#[test]
fn test_conda_root_located_from_condabin_on_path() {
    if !enter_with_paths(&[("PATH", "fakeroot/condabin")]) {
        return;
    }
    let root = PathBuf::from("fakeroot");
    fs::create_dir_all(root.join("condabin")).unwrap();
    fs::create_dir_all(root.join("etc/profile.d")).unwrap();
    fs::write(root.join("condabin/conda"), "#!/bin/sh\n").unwrap();
    fs::write(root.join("etc/profile.d/conda.sh"), "# fake\n").unwrap();
    assert_eq!(
        locate_conda_root().unwrap(),
        fs::canonicalize(root).unwrap()
    );
}

#[test]
fn test_conda_root_located_from_conda_prefix() {
    if !enter_with_paths(&[("CONDA_PREFIX", "fakeroot/envs/nested"), ("PATH", "empty")]) {
        return;
    }
    let root = make_fake_conda_root("");
    fs::create_dir_all(root.join("envs/nested")).unwrap();
    assert_eq!(locate_conda_root().unwrap(), root);
}

#[cfg(unix)]
#[test]
fn test_conda_root_located_through_symlink() {
    if !enter_with_paths(&[("PATH", "links")]) {
        return;
    }
    let root = make_fake_conda_root("");
    fs::create_dir("links").unwrap();
    std::os::unix::fs::symlink(root.join("bin/conda"), "links/conda").unwrap();
    assert_eq!(locate_conda_root().unwrap(), root);
}

#[test]
fn test_runner_command_sources_conda_init_and_quotes_env() {
    if !enter_with_paths(&[("CONDA_EXE", "fakeroot/bin/conda")]) {
        return;
    }
    let root = make_fake_conda_root("");
    let job = Job {
        conda_env: Some("myenv; printf injected".into()),
        ..job_with_command(777, "python --version")
    };
    let command = ProcessExecutor::build_user_command(&job).unwrap();
    let expected_activation = format!(
        "source {} && conda activate {}",
        shell_escape::escape(
            root.join("etc/profile.d/conda.sh")
                .to_string_lossy()
                .into_owned()
                .into()
        ),
        shell_escape::escape("myenv; printf injected".into())
    );
    assert!(command.starts_with(&expected_activation));
    assert!(command.ends_with("&& python --version"));
    assert!(!command.contains("conda activate myenv; printf injected"));
}

#[test]
fn test_runner_command_quotes_script_path() {
    let job = Job {
        id: 42,
        script: Some(PathBuf::from("/tmp/my script.sh").into()),
        state: JobState::Queued,
        run_dir: std::env::current_dir().unwrap(),
        ..Default::default()
    };
    let command = ProcessExecutor::build_user_command(&job).unwrap();
    assert_eq!(command, "bash '/tmp/my script.sh'");
}

// ── live process tests (Linux) ─────────────────────────────────────────

fn with_isolated_data_dir(f: impl FnOnce()) {
    if crate::test_support::enter() {
        f();
    }
}

#[test]
fn test_process_executor_tracks_and_terminates_process_group() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        let job = job_with_command(9001, "sleep 30");

        executor.execute(&job).unwrap();
        assert!(executor.is_running(9001, None));

        // The child must be a session leader so its pid == pgid.
        let pid = executor.processes.lock().unwrap().get(&9001).unwrap().pid;
        // SAFETY: `getpgid` only queries the kernel for the process group ID
        // of the child PID spawned by this test and has no memory-safety preconditions.
        let pgid = unsafe { libc::getpgid(pid) };
        assert_eq!(pgid, pid, "child should be its own process group leader");

        executor.terminate(9001, None).unwrap();

        // Wait for the reaper to reap the child and drop the registry entry
        // (the definitive "process is gone" signal).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if !executor.processes.lock().unwrap().contains_key(&9001) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !executor.processes.lock().unwrap().contains_key(&9001),
            "registry entry should be removed after the child exits"
        );
        assert!(!executor.is_running(9001, None));
    })
}

#[test]
fn test_process_executor_re_adopts_runner_and_collects_exit_code() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        let job = job_with_command(9004, "sleep 1; exit 7");
        executor.execute(&job).unwrap();

        let metadata_path = gflow::paths::get_runner_metadata_path(job.id).unwrap();
        assert!(metadata_path.exists(), "runner metadata should be durable");
        assert!(executor.is_running(job.id, None));

        // A fresh executor has no in-memory registry, but it must still be
        // able to adopt the live runner from metadata.
        drop(executor);
        let adopted = ProcessExecutor::new();
        assert!(adopted.is_running(job.id, None));

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let result = loop {
            if let Some(result) = adopted
                .collect_finished()
                .into_iter()
                .find(|result| result.job_id == job.id)
            {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "runner did not persist an exit result"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.succeeded());
        assert!(matches!(
            adopted.execution_status(job.id, None),
            ExecutionStatus::Finished(_)
        ));

        adopted.cleanup(&job);
        assert!(!metadata_path.exists());
    })
}

#[test]
fn test_process_executor_sigkill_after_grace() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        // `trap '' TERM` makes the process ignore SIGTERM, forcing SIGKILL.
        // `echo READY` after the trap guarantees the trap is installed before
        // the test sends SIGTERM (otherwise the signal could arrive first).
        let job = job_with_command(9002, "trap '' TERM; echo READY; sleep 30");
        executor.execute(&job).unwrap();

        let log_path = gflow::paths::get_log_file_path(9002).unwrap();
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if std::fs::read_to_string(&log_path)
                .map(|content| content.contains("READY"))
                .unwrap_or(false)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < ready_deadline,
                "job never became ready (trap not installed)"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(executor.is_running(9002, None));

        let exited = executor
            .terminate_tracked(9002, None, Some(Arc::new(Notify::new())))
            .unwrap()
            .unwrap();
        assert!(!exited(), "SIGTERM alone does not confirm exit");

        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if !executor.is_running(9002, None) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !executor.is_running(9002, None),
            "process ignoring SIGTERM should be SIGKILLed after the grace period"
        );
    })
}

#[test]
fn test_process_executor_terminate_is_idempotent() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        let job = job_with_command(9003, "sleep 30");
        executor.execute(&job).unwrap();
        executor.terminate(9003, None).unwrap();

        // Second terminate on the same job: registry entry may be gone or the
        // group may already be dead; either way it must not error.
        executor.terminate(9003, None).unwrap();
        executor.terminate(9003, None).unwrap();
        executor.terminate(99999, None).unwrap(); // unknown job

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if !executor.is_running(9003, None) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!executor.is_running(9003, None));
    })
}

#[test]
fn test_process_executor_shutdown_kills_all() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        executor
            .execute(&job_with_command(9101, "sleep 30"))
            .unwrap();
        executor
            .execute(&job_with_command(9102, "sleep 30"))
            .unwrap();
        assert!(executor.is_running(9101, None));
        assert!(executor.is_running(9102, None));

        executor.shutdown();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if !executor.is_running(9101, None) && !executor.is_running(9102, None) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!executor.is_running(9101, None));
        assert!(!executor.is_running(9102, None));
    })
}

#[test]
fn unavailable_runner_directory_prevents_launch_before_log_rotation() {
    with_isolated_data_dir(|| {
        let job = job_with_command(9203, "true");
        let log = gflow::paths::get_log_file_path(job.id).unwrap();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "prior attempt").unwrap();
        fs::write(gflow::paths::get_runner_dir().unwrap(), "not a directory").unwrap();

        let executor = ProcessExecutor::new();
        assert!(executor.execute(&job).is_err());
        assert_eq!(fs::read_to_string(log).unwrap(), "prior attempt");
    });
}

#[test]
fn test_process_executor_conda_env_activation_end_to_end() {
    if !enter_with_paths(&[("CONDA_EXE", "fakeroot/bin/conda")]) {
        return;
    }
    let init_extra = r#"
conda() {
if [ "${1:-}" = "activate" ]; then
    CONDA_DEFAULT_ENV="${2:-}"
    export CONDA_DEFAULT_ENV
    printf 'FAKE_CONDA_ACTIVATED %s\n' "${2:-}"
    return 0
fi
return 0
}
"#;
    make_fake_conda_root(init_extra);
    let job = Job {
        id: 9201,
        command: Some("true".into()),
        conda_env: Some("myenv".into()),
        state: JobState::Queued,
        run_dir: std::env::current_dir().unwrap(),
        ..Default::default()
    };

    let executor = ProcessExecutor::new();
    executor.execute(&job).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let result = loop {
        if let Some(result) = executor
            .collect_finished()
            .into_iter()
            .find(|result| result.job_id == job.id)
        {
            break result;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "runner did not finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    let log = fs::read_to_string(gflow::paths::get_log_file_path(job.id).unwrap()).unwrap();
    assert!(
        log.contains("FAKE_CONDA_ACTIVATED myenv"),
        "conda env was not activated in the runner; log: {log}"
    );
    executor.cleanup(&job);

    assert_eq!(result.exit_code, Some(0));
    assert!(result.succeeded());
}

#[test]
fn test_process_executor_build_failure_is_written_to_job_log() {
    with_isolated_data_dir(|| {
        let executor = ProcessExecutor::new();
        let job = Job {
            id: 9202,
            state: JobState::Queued,
            run_dir: std::env::current_dir().unwrap(),
            ..Default::default()
        };
        let error = executor.execute(&job).unwrap_err();

        let log = fs::read_to_string(gflow::paths::get_log_file_path(job.id).unwrap()).unwrap();
        assert!(log.contains("failed to prepare job 9202"), "log: {log}");
        assert!(log.contains("neither a script nor a command"), "log: {log}");
        assert!(error.to_string().contains("neither a script nor a command"));
        executor.cleanup(&job);
    })
}
