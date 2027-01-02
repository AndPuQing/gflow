use super::{lifecycle, DaemonStartOptions};
use crate::multicall::shared::{self, Membership, Queue, Role};
use anyhow::{ensure, Context, Result};
use std::{fs, time::Duration};

pub(super) fn selected_owner() -> Result<bool> {
    if let Some(queue) = Queue::selected()? {
        ensure!(
            queue.owner == shared::uid(),
            "Only {} can manage this daemon. Use 'gflowd leave' to return to your personal queue.",
            shared::username(queue.owner)
        );
        return Ok(true);
    }
    Ok(false)
}

fn check_personal() -> Result<()> {
    ensure!(
        shared::uid() != 0,
        "Use your own account for shared scheduling"
    );
    ensure!(
        !super::systemd::active_managed().unwrap_or(false)
            && !super::systemd::active_transient().unwrap_or(false)
            && lifecycle::direct_daemon_pid().is_none()
            && !super::host::legacy_tmux_running(),
        "A personal daemon is running. Stop it first with 'gflowd down'."
    );
    Ok(())
}

fn warn_logout() {
    let result = std::process::Command::new("busctl")
        .args([
            "--system",
            "--timeout=2s",
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "KillUserProcesses",
        ])
        .output();
    if result.is_ok_and(|out| {
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "b true"
    }) {
        eprintln!("Warning: logind can terminate jobs and local runners on logout (KillUserProcesses=yes). Keep the submitting session open.");
    }
}

pub(super) async fn join(owner: &str) -> Result<()> {
    let id = shared::user_id(owner)?;
    ensure!(
        id != shared::uid(),
        "Use 'gflowd up --share' to host your own queue"
    );
    let selected = Queue::selected()?;
    if let Some(q) = selected {
        ensure!(
            q.owner == id,
            "Already using another queue. Run 'gflowd leave' first"
        );
    } else {
        check_personal()?;
    }
    gflow::tls::ensure_rustls_provider_installed();
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([])
        .build()?;
    let request = client.post(format!("http://localhost{}", shared::JOIN));
    let target = Queue {
        owner: id,
        id: uuid::Uuid::nil(),
    };
    let info: Membership = tokio::time::timeout(Duration::from_secs(5), async {
        target
            .send(request)
            .await?
            .error_for_status()?
            .json()
            .await
            .map_err(anyhow::Error::from)
    })
    .await??;
    ensure!(
        info.queue.owner == id && selected.is_none_or(|q| q == info.queue),
        "Unexpected queue identity. Check the owner before joining again."
    );
    eprintln!("Trusting {owner}'s scheduler with job commands and submission environments. While your runner is connected, it can run commands supplied by {owner} as your Linux user.");
    info.queue.select()?;
    if info.role == Role::Pending {
        println!(
            "Access requested. Ask {owner} to run 'gctl approve {}'. No need to join again.",
            shared::username(shared::uid())
        );
    } else {
        println!("Using {owner}'s queue ({:?}).", info.role);
        if info.has_active_jobs || shared::runner::has_local_leases(info.queue) {
            match shared::runner::wake(info.queue).await {
                Ok(()) => println!(
                    "Triggered local runner recovery for active jobs.                      Check 'gflowd status' or 'gqueue' to confirm."
                ),
                Err(error) => eprintln!(
                    "Warning: joined {owner}'s queue, but could not start the local runner                      ({error:#}). Retry 'gflowd join {owner}' after fixing the problem."
                ),
            }
        }
    }
    warn_logout();
    Ok(())
}

pub(super) fn leave() -> Result<()> {
    if let Some(queue) = Queue::selected()? {
        ensure!(
            queue.owner != shared::uid()
                || (!lifecycle::daemon_lock_held()
                    && !super::systemd::active_managed().unwrap_or(false)
                    && !super::systemd::active_transient().unwrap_or(false)),
            "Stop your shared daemon with 'gflowd down' before leaving"
        );
        Queue::leave()?;
    }
    println!("Using personal mode. Existing shared jobs are unchanged.");
    Ok(())
}

fn owner_queue() -> Result<Queue> {
    let dir = shared::queue_dir()?;
    shared::private_dir(&dir)?;
    let path = dir.join("queue.json");
    let owner = shared::uid();
    // Serialize first-time identity creation across concurrent 'up' commands.
    let directory = fs::File::open(&dir)?;
    directory.lock()?;
    if !path.try_exists()? {
        ensure!(
            !dir.join("state.msgpack").try_exists()?,
            "Missing identity for an existing shared queue"
        );
        let queue = Queue {
            owner,
            id: uuid::Uuid::new_v4(),
        };
        shared::write_json(&path, &queue)?;
    }
    let queue: Queue = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(queue.owner == owner, "Unexpected queue owner");
    Ok(queue)
}

pub(super) fn prepare_owner_queue_for_install() -> Result<Queue> {
    let selected = selected_owner()?;
    if !selected {
        check_personal()?;
    }
    let queue = owner_queue()?;
    if !selected {
        queue.select()?;
    }
    Ok(queue)
}

pub(super) async fn start(options: &DaemonStartOptions<'_>) -> Result<()> {
    let config = options.config_path.map(|p| p.to_owned());
    super::validate_daemon_startup_config(&config, options)?;
    let queue = prepare_owner_queue_for_install()?;
    let client = gflow::create_client(&config)?;
    ensure!(client.queue == Some(queue), "Shared queue identity changed");
    if super::host::ensure_systemd_mode_matches(super::systemd::UnitMode::Shared)? {
        if !super::systemd::is_active()? {
            println!("Starting shared queue via systemd user service...");
            super::systemd::start()?;
        }
    } else if !super::systemd::active_transient().unwrap_or(false)
        && lifecycle::direct_daemon_pid().is_none()
    {
        super::up::start_daemon_auto(options, true)?;
    }
    for _ in 0..50 {
        if client.is_ready().await.unwrap_or(false) {
            println!(
                "Shared queue ready. Other users can run 'gflowd join {}'.",
                shared::username(shared::uid())
            );
            let has_local = shared::runner::has_local_leases(queue);
            let has_active = if has_local {
                true
            } else {
                client
                    .list_jobs_with_query(
                        None,
                        Some(shared::username(shared::uid())),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .ok()
                    .is_some_and(|jobs| jobs.iter().any(|j| !j.state.is_final()))
            };
            if has_active
                && shared::runner::probe(queue).await == shared::runner::RunnerState::NotRunning
            {
                match shared::runner::wake(queue).await {
                    Ok(()) => println!(
                        "Triggered local runner recovery for your active jobs.                          Check 'gflowd status' or 'gqueue' to confirm."
                    ),
                    Err(error) => eprintln!(
                        "Warning: shared queue is ready, but could not start your local runner                          ({error:#})."
                    ),
                }
            }
            warn_logout();
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!(
        "Shared queue did not become ready. Check {}",
        gflow::paths::get_data_dir()?
            .join("logs/daemon.out.log")
            .display()
    )
}

pub(super) async fn stop() -> Result<()> {
    ensure!(selected_owner()?, "No shared queue selected");
    if super::systemd::active_managed().unwrap_or(false) {
        super::systemd::stop().context("Cannot stop shared scheduler")?;
        println!("gflowd stopped.");
    } else if super::systemd::active_transient().unwrap_or(false) {
        super::down::stop_transient()
            .await
            .context("Cannot stop shared scheduler")?;
    } else if lifecycle::direct_daemon_pid().is_some() {
        super::down::stop_direct()
            .await
            .context("Cannot stop shared scheduler")?;
    } else {
        println!("gflowd is not running.");
    }
    Ok(())
}
