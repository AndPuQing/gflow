use super::escalate_group;
use anyhow::Result;
use gflow::core::executor::{Executor, ExitCheck};
use gflow::core::job::{Job, JobState};
use gflow::utils::substitute_parameters;
use std::fs;
use std::sync::Arc;
use tokio::sync::Notify;

/// Legacy tmux-based executor: creates a detached tmux session per job and
/// injects the command via send-keys. Kept for `gjob attach` / interactive
/// inspection; opt-in via `[executor] type = "tmux"`.
pub struct TmuxExecutor;

impl TmuxExecutor {
    pub(super) fn generate_wrapped_command(&self, job: &Job) -> Result<String> {
        let mut user_command = String::new();

        if let Some(script) = &job.script {
            if let Some(script_str) = script.to_str() {
                user_command.push_str(&format!("bash {script_str}"));
            }
        } else if let Some(cmd) = &job.command {
            // Apply parameter substitution
            let substituted = substitute_parameters(cmd, &job.parameters)?;
            user_command.push_str(&substituted);
        } else {
            anyhow::bail!("Job {} has neither a script nor a command", job.id);
        }

        // Wrap the command in bash -c to ensure && and || operators work
        // regardless of the user's default shell (fish, zsh, etc.).
        // The command is typed into a terminal via tmux send-keys, so it must
        // be escaped for the surrounding shell: backslash, double-quote,
        // dollar sign, backtick.
        let escaped_command = user_command
            .replace('\\', r"\\")
            .replace('"', r#"\""#)
            .replace('$', r"\$")
            .replace('`', r"\`");
        let wrapped_command = format!(
            r#"bash -c "{escaped_command} && gcancel --finish {job_id} || gcancel --fail {job_id}""#,
            job_id = job.id,
        );
        Ok(wrapped_command)
    }
}

impl Executor for TmuxExecutor {
    fn kind(&self) -> &'static str {
        "tmux"
    }

    fn execute(&self, job: &Job) -> Result<()> {
        if let Some(session_name) = job.run_name.as_ref() {
            let session = gflow::tmux::TmuxSession::create(session_name.to_string())?;

            // Enable pipe-pane to capture output to log file
            let log_path = gflow::paths::prepare_log_file_path(job.id)?;
            if let Some(parent) = log_path.parent() {
                fs::create_dir_all(parent)?;
            }
            session.enable_pipe_pane(&log_path)?;

            session.try_send_command(&format!("cd {}", job.run_dir.display()))?;
            session.try_send_command(&format!(
                "export GFLOW_ARRAY_TASK_ID={}",
                job.task_id.unwrap_or(0)
            ))?;
            if let Some(gpu_ids) = &job.gpu_ids {
                session.try_send_command(&format!(
                    "export CUDA_VISIBLE_DEVICES={}",
                    gpu_ids
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                ))?;
            }

            if let Some(conda_env) = &job.conda_env {
                session.try_send_command(&format!("conda activate {conda_env}"))?;
            }

            let wrapped_command = self.generate_wrapped_command(job)?;
            session.try_send_command(&wrapped_command)?;
        }
        Ok(())
    }

    fn terminate(&self, job_id: u32, run_name: Option<&str>) -> Result<()> {
        self.terminate_tracked(job_id, run_name, None).map(drop)
    }

    fn terminate_tracked(
        &self,
        _job_id: u32,
        run_name: Option<&str>,
        wake: Option<Arc<Notify>>,
    ) -> Result<Option<ExitCheck>> {
        if let Some(name) = run_name {
            // Read the job's process group before C-c: the group leader can exit on SIGINT,
            // while background children that ignore SIGINT stay in the group.
            let job_pgid = gflow::tmux::try_foreground_job_pgid(name);
            gflow::tmux::send_ctrl_c(name)?;
            let job_pgid = if wake.is_some() {
                job_pgid?
            } else {
                job_pgid.ok().flatten()
            };
            if let Some(pgid) = job_pgid {
                return Ok(escalate_group(pgid, &[libc::SIGTERM, libc::SIGKILL], wake));
            }
        } else {
            anyhow::ensure!(wake.is_none(), "Missing tmux session name");
        }
        Ok(None)
    }

    fn is_running(&self, _job_id: u32, run_name: Option<&str>) -> bool {
        run_name.map(gflow::tmux::is_session_exist).unwrap_or(false)
    }

    fn annotate_liveness(&self, jobs: &mut [Job]) {
        let mut running = jobs
            .iter_mut()
            .filter(|job| job.state == JobState::Running)
            .peekable();
        let Some(first) = running.next() else {
            return;
        };
        if running.peek().is_none() {
            first.alive = Some(self.is_running(first.id, first.run_name.as_deref()));
            return;
        }

        let sessions = gflow::tmux::get_all_session_names();
        for job in std::iter::once(first).chain(running) {
            job.alive = Some(
                job.run_name
                    .as_deref()
                    .is_some_and(|name| sessions.contains(name)),
            );
        }
    }

    fn cleanup(&self, job: &Job) {
        let Some(run_name) = job.run_name.as_ref() else {
            return;
        };
        if job.state == JobState::Finished {
            if job.auto_close_tmux {
                // Close the session (also disables pipe-pane).
                if let Err(e) = gflow::tmux::kill_session(run_name) {
                    tracing::warn!("Failed to auto-close tmux session '{}': {}", run_name, e);
                }
            } else {
                // Keep the session alive for user inspection, stop pipe-pane.
                gflow::tmux::disable_pipe_pane_for_job(job.id, run_name, false);
            }
        } else {
            // Failed / Cancelled / Timeout: keep the session, stop pipe-pane.
            gflow::tmux::disable_pipe_pane_for_job(job.id, run_name, false);
        }
    }
}
