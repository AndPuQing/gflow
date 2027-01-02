use gflow::core::job::Job;

#[derive(Clone, Copy)]
pub(super) struct Peer(pub u32);

impl Peer {
    pub(super) fn owns(self, job: &Job) -> bool {
        job.shared
            .as_ref()
            .is_some_and(|shared| shared.owner_uid == self.0)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn bind(self, jobs: &mut [Job]) -> anyhow::Result<uuid::Uuid> {
        use anyhow::{ensure, Context};
        use nix::unistd::{Uid, User};
        let user = User::from_uid(Uid::from_raw(self.0))?.context("Unknown submitting account")?;
        let environment_id = uuid::Uuid::new_v4();
        for job in jobs {
            ensure!(
                job.run_dir.is_absolute(),
                "Expected an absolute working directory"
            );
            ensure!(
                job.command.is_some() || job.script.is_some(),
                "Missing job command"
            );
            let shared = job.shared.as_mut().context("Missing shared job settings")?;
            // Only the server allocates execution identities and environment references.
            shared.owner_uid = self.0;
            shared.token = uuid::Uuid::new_v4();
            shared.environment_id = environment_id;
            shared.umask &= 0o777;
            shared.attempt = None;
            job.submitted_by = user.name.as_str().into();
            job.redone_from = None;
            job.retried_from = None;
            job.alive = None;
        }
        Ok(environment_id)
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn bind(self, _: &mut [Job]) -> anyhow::Result<uuid::Uuid> {
        anyhow::bail!("Shared queues require Linux")
    }

    pub(super) fn visible(self, job: Job) -> Job {
        if self.owns(&job) {
            return job;
        }
        Job {
            id: job.id,
            state: job.state,
            submitted_by: job.submitted_by,
            gpus: job.gpus,
            submitted_at: job.submitted_at,
            started_at: job.started_at,
            finished_at: job.finished_at,
            ..Job::default()
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use linux::serve;

#[cfg(target_os = "linux")]
mod linux {
    use super::super::{state::ServerState, StateSaverHandle};
    use super::Peer;
    use crate::multicall::shared::stream::{Channel, Update, GRACE, PROTOCOL};
    use crate::multicall::shared::{
        self, ChangeMember, LeaseReport, Membership, Queue, Report, Role,
    };
    use anyhow::{ensure, Result};
    use axum::{
        extract::{connect_info::Connected, ConnectInfo, Path, Request, State},
        http::{Method, StatusCode},
        middleware::{self, Next},
        response::{IntoResponse, Response},
        routing::post,
        serve::IncomingStream,
        Extension, Json, Router,
    };
    use gflow::core::executor::Executor;
    use std::{collections::BTreeMap, sync::Arc};
    use tokio::{net::UnixListener, sync::Mutex};

    impl Connected<IncomingStream<'_, UnixListener>> for Peer {
        fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
            Self(stream.io().peer_cred().map_or(u32::MAX, |cred| cred.uid()))
        }
    }

    type Members = BTreeMap<u32, Role>;

    struct Access {
        queue: Queue,
        roles: Mutex<Members>,
        server: ServerState,
    }

    impl Access {
        fn save(&self, next: &Members) -> Result<()> {
            shared::write_json(&shared::queue_dir()?.join("members.json"), next)
        }
        async fn join(&self, peer: Peer) -> Result<Membership> {
            let role = {
                let mut roles = self.roles.lock().await;
                if !roles.contains_key(&peer.0) {
                    let mut next = roles.clone();
                    next.insert(peer.0, Role::Pending);
                    self.save(&next)?;
                    *roles = next;
                }
                roles[&peer.0]
            };
            let has_active_jobs = if role == Role::Pending {
                false
            } else {
                let rt = self.server.scheduler.read().await;
                rt.job_specs().iter().zip(rt.job_runtimes()).any(|(s, r)| {
                    !r.state.is_final() && s.shared.as_ref().is_some_and(|j| j.owner_uid == peer.0)
                })
            };
            Ok(Membership {
                queue: self.queue,
                role,
                has_active_jobs,
            })
        }
        async fn change(&self, peer: Peer, change: Option<ChangeMember>) -> Result<Members> {
            let mut roles = self.roles.lock().await;
            let owner = self.queue.owner == peer.0;
            ensure!(
                owner || roles.get(&peer.0) == Some(&Role::Admin),
                "Administrator required"
            );
            if let Some(change) = change {
                let id = change.uid;
                ensure!(
                    id != 0 && id != self.queue.owner,
                    "Cannot change the owner or root"
                );
                ensure!(
                    owner
                        || (roles.get(&id) != Some(&Role::Admin)
                            && change.role != Some(Role::Admin)),
                    "Only the queue owner may manage administrators"
                );
                let mut next = roles.clone();
                match change.role {
                    Some(role @ (Role::Member | Role::Admin)) => {
                        ensure!(
                            nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(id))?.is_some(),
                            "Unknown local account"
                        );
                        next.insert(id, role);
                    }
                    None => {
                        ensure!(next.remove(&id).is_some(), "Unknown member");
                        let rt = self.server.scheduler.read().await;
                        ensure!(
                            !rt.job_specs()
                                .iter()
                                .zip(rt.job_runtimes())
                                .any(|(s, r)| !r.state.is_final()
                                    && s.shared.as_ref().is_some_and(|j| j.owner_uid == id)),
                            "Cancel or finish this member's jobs before revoking access"
                        );
                    }
                    _ => anyhow::bail!("Invalid role"),
                }
                self.save(&next)?;
                *roles = next;
            }
            Ok(roles.clone())
        }
    }

    pub(in crate::multicall::gflowd::server) async fn serve(
        listener: UnixListener,
        app: Router,
        state: ServerState,
        saver: StateSaverHandle,
        executor: Arc<dyn Executor>,
        queue: Queue,
    ) -> Result<()> {
        let path = shared::queue_dir()?.join("members.json");
        let mut roles: Members = if path.try_exists()? {
            serde_json::from_slice(&std::fs::read(path)?)?
        } else {
            Members::new()
        };
        roles.insert(queue.owner, Role::Owner);
        let access = Arc::new(Access {
            queue,
            roles: Mutex::new(roles),
            server: state,
        });
        let routes = Router::new()
            .route(shared::JOIN, post(join))
            .route(shared::MEMBERS, post(members))
            .route(shared::LEASE, post(lease))
            .route("/queue/reclaim/{id}", post(reclaim))
            .with_state(access.clone());
        let app = app
            .merge(routes)
            .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(access, authorize));
        axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
            .with_graceful_shutdown(super::super::create_shutdown_signal(saver, executor))
            .await?;
        Ok(())
    }

    async fn authorize(
        State(access): State<Arc<Access>>,
        ConnectInfo(peer): ConnectInfo<Peer>,
        mut request: Request,
        next: Next,
    ) -> Response {
        if matches!(peer.0, 0 | u32::MAX) {
            return (StatusCode::FORBIDDEN, "Expected a regular Linux account").into_response();
        }
        let headers = request.headers();
        if headers
            .get("x-gflow-version")
            .is_none_or(|v| v != shared::VERSION)
        {
            return (
                StatusCode::UPGRADE_REQUIRED,
                "Incompatible shared protocol. Update runqd.",
            )
                .into_response();
        }
        let method = request.method();
        let path = request.uri().path();
        let joining = path == shared::JOIN && method == Method::POST;
        if !joining
            && headers
                .get("x-gflow-queue")
                .is_none_or(|v| v != access.queue.id.to_string().as_str())
        {
            return (
                StatusCode::CONFLICT,
                "Queue identity changed. Leave and join again.",
            )
                .into_response();
        }
        let role = access.roles.lock().await.get(&peer.0).copied();
        if !joining && matches!(role, None | Some(Role::Pending)) {
            return (
                StatusCode::FORBIDDEN,
                format!(
                    "Access pending. Ask {} to run 'gctl approve {}'",
                    shared::username(access.queue.owner),
                    shared::username(peer.0)
                ),
            )
                .into_response();
        }
        let admin = matches!(role, Some(Role::Owner | Role::Admin));
        let allowed = match (method, path) {
            (&Method::POST, shared::JOIN | shared::LEASE | "/jobs/batch") => true,
            (
                &Method::GET,
                "/health" | "/status" | "/info" | "/jobs" | "/reservations" | "/quotas",
            ) => true,
            (&Method::GET, "/stats" | "/jobs/resolve-dependency") => {
                let field = if path == "/stats" { "user" } else { "username" };
                axum::extract::Query::<BTreeMap<String, String>>::try_from_uri(request.uri())
                    .is_ok_and(|query| query.get(field) == Some(&shared::username(peer.0)))
            }
            (_, path) if path.starts_with("/jobs/") => {
                let mut parts = path[6..].split('/');
                let id = parts.next().and_then(|s| s.parse::<u32>().ok());
                let op = parts.next();
                let own = if let Some(id) = id {
                    access
                        .server
                        .scheduler
                        .read()
                        .await
                        .get_job(id)
                        .is_some_and(|j| peer.owns(&j))
                } else {
                    false
                };
                parts.next().is_none()
                    && match (method, op) {
                        (&Method::GET | &Method::PATCH, None) => own,
                        (&Method::POST, Some("cancel")) => own || admin,
                        (&Method::POST, Some("hold" | "release")) => own,
                        _ => false,
                    }
            }
            (&Method::POST, shared::MEMBERS | "/gpus" | "/reservations") => admin,
            (_, "/quotas") => admin,
            (_, p)
                if p.starts_with("/queue/reclaim/")
                    || p.starts_with("/reservations/")
                    || p.starts_with("/groups/") =>
            {
                admin
            }
            _ => false,
        };
        if !allowed {
            return (StatusCode::FORBIDDEN, "Not permitted in this shared queue").into_response();
        }
        // Membership and lease RPCs have their own durability points. Persist
        // ordinary shared mutations (submit, hold, release, update, cancel,
        // quota changes) before acknowledging them, even between scheduler ticks.
        let mutation = method != Method::GET && !path.starts_with("/queue/");
        request.extensions_mut().insert(peer);
        let response = next.run(request).await;
        if mutation && response.status().is_success() {
            let saved = crate::multicall::gflowd::scheduler_runtime::persist_pending_state(
                &access.server.scheduler,
                false,
            )
            .await;
            if !saved {
                tracing::error!("Could not persist shared queue change");
                return (
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Cannot persist queue change",
                )
                    .into_response();
            }
        }
        response
    }

    fn reply<T: serde::Serialize>(result: Result<T>) -> Response {
        match result {
            Ok(value) => Json(value).into_response(),
            Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        }
    }

    async fn join(State(access): State<Arc<Access>>, Extension(peer): Extension<Peer>) -> Response {
        reply(access.join(peer).await)
    }
    async fn members(
        State(access): State<Arc<Access>>,
        Extension(peer): Extension<Peer>,
        Json(change): Json<Option<ChangeMember>>,
    ) -> Response {
        reply(access.change(peer, change).await)
    }
    async fn reclaim(State(access): State<Arc<Access>>, Path(id): Path<u32>) -> Response {
        reply(
            crate::multicall::gflowd::scheduler_runtime::reclaim_async(
                &access.server.scheduler,
                id,
                &access.server.event_bus,
            )
            .await,
        )
    }
    async fn lease(
        State(access): State<Arc<Access>>,
        Extension(peer): Extension<Peer>,
        mut request: Request,
    ) -> Response {
        if request
            .headers()
            .get("upgrade")
            .is_none_or(|v| v != PROTOCOL)
        {
            return StatusCode::UPGRADE_REQUIRED.into_response();
        }
        let upgrade = hyper::upgrade::on(&mut request);
        tokio::spawn(async move {
            if let Err(error) = serve_runner(&access, peer, upgrade).await {
                tracing::debug!(uid = peer.0, %error, "Runner disconnected");
            }
            access
                .server
                .scheduler
                .read()
                .await
                .runner_disconnected(peer.0, &access.server.event_bus);
        });
        (
            StatusCode::SWITCHING_PROTOCOLS,
            [("connection", "upgrade"), ("upgrade", PROTOCOL)],
        )
            .into_response()
    }

    async fn serve_runner(
        access: &Access,
        peer: Peer,
        upgrade: hyper::upgrade::OnUpgrade,
    ) -> Result<()> {
        let stream = tokio::time::timeout(GRACE, upgrade).await??;
        let mut channel = Channel::new(hyper_util::rt::TokioIo::new(stream));
        let server = &access.server;
        let mut wake = server
            .scheduler
            .write()
            .await
            .attach_runner(peer.0, &server.event_bus);
        let mut last_seen = tokio::time::Instant::now();
        let mut push = true;
        loop {
            if push {
                let work = loop {
                    let saved = crate::multicall::gflowd::scheduler_runtime::persist_pending_state(
                        &server.scheduler,
                        false,
                    )
                    .await;
                    ensure!(saved, "Could not persist shared state");
                    let mut rt = server.scheduler.write().await;
                    ensure!(!wake.is_closed(), "Runner connection replaced");
                    if rt.is_dirty() {
                        // A mutation landed after the snapshot; persist the
                        // newer state before handing work to the runner.
                        drop(rt);
                        tokio::task::yield_now().await;
                        continue;
                    }
                    break rt.work_unpersisted(peer.0)?;
                };
                let idle = !work.pending && work.assignments.is_empty();
                channel.send(&Update::Work(work)).await?;
                if idle {
                    return Ok(());
                }
            }
            push = tokio::select! {
                _ = tokio::time::sleep_until(last_seen + GRACE) => return Ok(()),
                signal = wake.recv() => {
                    ensure!(signal.is_some(), "Runner connection replaced");
                    true
                }
                message = channel.receive::<Vec<LeaseReport>>() => {
                    let reports = message?;
                    last_seen = tokio::time::Instant::now();
                    let needs_sample = reports
                        .iter()
                        .any(|report| matches!(report.report, Report::Exited(_)));
                    let observations = if needs_sample {
                        crate::multicall::gflowd::scheduler_runtime::sample_observations(
                            &server.scheduler,
                        )
                        .await
                    } else {
                        None
                    };
                    let (changed, deferred_events, schedule_requested) = {
                        let mut rt = server.scheduler.write().await;
                        ensure!(!wake.is_closed(), "Runner connection replaced");
                        let (exited, events, schedule_requested, _dirty) = rt
                            .apply_reports_unpersisted(
                                peer.0,
                                reports,
                                observations.as_ref(),
                            )
                            .await?;
                        (exited, events, schedule_requested)
                    };
                    let saved =
                        crate::multicall::gflowd::scheduler_runtime::persist_pending_state(
                            &server.scheduler,
                            false,
                        )
                        .await;
                    ensure!(saved, "Could not persist shared report");
                    for event in deferred_events {
                        server.event_bus.publish(event);
                    }
                    if schedule_requested {
                        server
                            .event_bus
                            .publish(crate::multicall::gflowd::events::SchedulerEvent::ScheduleRequested);
                    }
                    if !changed {
                        channel.send(&Update::Ack).await?;
                    }
                    changed
                }
            };
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use gflow::core::job::SharedJob;
    use uuid::Uuid;

    #[test]
    fn batch_identity_and_snapshot_references_are_assigned_by_the_server() {
        let user = crate::multicall::shared::uid();
        let peer = Peer(user);
        let supplied = Uuid::new_v4();
        let mut job = Job::builder().run_dir("/").command("echo hello").build();
        job.shared = Some(Box::new(SharedJob {
            owner_uid: user + 1,
            environment_id: supplied,
            token: supplied,
            ..Default::default()
        }));
        let mut jobs = [job.clone(), job];
        let key = peer.bind(&mut jobs).unwrap();
        assert_ne!(key, supplied);
        let [first, second] = jobs.each_ref().map(|job| job.shared.as_ref().unwrap());
        assert_ne!(first.token, second.token);
        for shared in [first, second] {
            assert_eq!(shared.owner_uid, user);
            assert_eq!(shared.environment_id, key);
            assert_ne!(shared.token, supplied);
        }
        let redacted = Peer(user + 1).visible(jobs[0].clone());
        assert!(redacted.shared.is_none() && redacted.command.is_none());
    }
}
