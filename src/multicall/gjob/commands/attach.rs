use anyhow::Result;
use gflow::tmux::{attach_to_session, is_session_exist};

pub async fn handle_attach(
    config_path: &Option<std::path::PathBuf>,
    job_id_str: &str,
) -> Result<()> {
    let client = gflow::create_client(config_path)?;

    // Resolve job ID (handle @ shorthand)
    let job_id = crate::multicall::gjob::utils::resolve_job_id(&client, job_id_str).await?;

    // Get the job from the daemon
    let Some(job) = gflow::client::get_job_or_warn(&client, job_id).await? else {
        return Ok(());
    };

    #[cfg(target_os = "linux")]
    if let Some(shared) = job.shared.as_ref() {
        use std::os::unix::process::CommandExt;
        anyhow::ensure!(
            shared.tmux && shared.attempt.is_some(),
            "No tmux session for job {job_id}"
        );
        anyhow::ensure!(
            job.state == gflow::core::job::JobState::Running,
            "Job {job_id} is not running"
        );
        let socket = crate::multicall::shared::socket(shared.token, job_id);
        let err = std::process::Command::new("tmux")
            .env_remove("TMUX_TMPDIR")
            .env_remove("TMUX")
            .args(["-L", &socket, "attach-session", "-t", "main"])
            .exec();
        return Err(err.into());
    }
    // Check if the job has a tmux session
    let session_name = match job.run_name {
        Some(ref name) => name,
        None => {
            eprintln!(
                "Error: Job {} does not have an associated tmux session",
                job_id
            );
            return Ok(());
        }
    };

    // Check if the tmux session exists
    if !is_session_exist(session_name) {
        eprintln!(
            "Error: Tmux session '{}' for job {} does not exist",
            session_name, job_id
        );
        return Ok(());
    }

    // Attach to the tmux session
    println!(
        "Attaching to tmux session '{}' for job {}...",
        session_name, job_id
    );
    attach_to_session(session_name)?;

    Ok(())
}
