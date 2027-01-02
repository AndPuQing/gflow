use super::*;
use std::sync::atomic::Ordering;

/// Monotonic counter so concurrent write attempts for the same generation
/// never share a temp filename.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Immutable persisted-state snapshot taken under a brief scheduler lock.
struct SavePlan {
    generation: u64,
    scheduler: Scheduler,
    target: SaveTarget,
    owners: HashSet<u32>,
    journal_path: PathBuf,
}

enum SaveTarget {
    State {
        state_dir: PathBuf,
        durable: bool,
        journal_applied: bool,
    },
    Journal,
}

struct WrittenSave {
    generation: u64,
    temp_path: PathBuf,
    target: WrittenTarget,
    owners: HashSet<u32>,
    journal_path: PathBuf,
    truncate_journal: Option<PathBuf>,
}

enum WrittenTarget {
    State {
        state_dir: PathBuf,
        durable: bool,
        bytes_len: usize,
    },
    Journal,
}

struct CommitResult {
    generation: u64,
    committed: bool,
    owners: HashSet<u32>,
    truncate_journal: Option<PathBuf>,
}

impl WrittenSave {
    /// Serialize and atomically replace the durable file while holding the
    /// persistence writer lock, never the scheduler lock.
    fn commit(self, writer: &Mutex<()>, committed_generation: &AtomicU64) -> Result<CommitResult> {
        let _writer = writer.lock().unwrap_or_else(|e| e.into_inner());
        if committed_generation.load(Ordering::SeqCst) >= self.generation {
            let _ = std::fs::remove_file(&self.temp_path);
            return Ok(CommitResult {
                generation: self.generation,
                committed: false,
                owners: self.owners,
                truncate_journal: None,
            });
        }
        let result = match self.target {
            WrittenTarget::State {
                state_dir,
                durable,
                bytes_len,
            } => serialization::finalize_state_temp(
                &self.temp_path,
                &state_dir,
                serialization::SerializationFormat::MessagePack,
                durable,
                bytes_len,
            ),
            WrittenTarget::Journal => {
                let finalize = || -> Result<()> {
                    if let Err(error) = std::fs::rename(&self.temp_path, &self.journal_path) {
                        let _ = std::fs::remove_file(&self.journal_path);
                        std::fs::rename(&self.temp_path, &self.journal_path).with_context(
                            || {
                                format!(
                                "Failed to move journal snapshot from {} to {} (initial error: {})",
                                self.temp_path.display(),
                                self.journal_path.display(),
                                error
                            )
                            },
                        )?;
                    }
                    Ok(())
                };
                finalize()
            }
        };
        if let Err(error) = result {
            let _ = std::fs::remove_file(&self.temp_path);
            return Err(error);
        }
        committed_generation.store(self.generation, Ordering::SeqCst);
        Ok(CommitResult {
            generation: self.generation,
            committed: true,
            owners: self.owners,
            truncate_journal: self.truncate_journal,
        })
    }
}

fn write_save_plan(plan: SavePlan) -> Result<WrittenSave> {
    match plan.target {
        SaveTarget::State {
            state_dir,
            durable,
            journal_applied,
        } => {
            let attempt_seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = state_dir.join(format!(
                "state.msgpack.tmp.{}.{}.{}",
                std::process::id(),
                plan.generation,
                attempt_seq
            ));
            let bytes_len = serialization::write_state_temp(
                &plan.scheduler,
                &state_dir,
                serialization::SerializationFormat::MessagePack,
                durable,
                &tmp_path,
            )?;
            Ok(WrittenSave {
                generation: plan.generation,
                temp_path: tmp_path,
                target: WrittenTarget::State {
                    state_dir,
                    durable,
                    bytes_len,
                },
                owners: plan.owners,
                journal_path: plan.journal_path.clone(),
                truncate_journal: journal_applied.then_some(plan.journal_path),
            })
        }
        SaveTarget::Journal => {
            // Serialize the split spec/runtime vectors directly (no clone) instead of
            // materializing a legacy `Vec<Job>`. The deserializer accepts both the
            // split format and the legacy `jobs` array, so this stays backward
            // compatible with journals written by older versions.
            #[derive(serde::Serialize)]
            struct SchedulerSnapshot<'a> {
                version: u32,
                job_specs: &'a [gflow::core::job::JobSpec],
                job_runtimes: &'a [gflow::core::job::JobRuntime],
                state_path: &'a std::path::PathBuf,
                next_job_id: u32,
                allowed_gpu_indices: Option<&'a Vec<u32>>,
                reservations: &'a Vec<gflow::core::reservation::GpuReservation>,
                next_reservation_id: u32,
            }

            #[derive(serde::Serialize)]
            struct JournalEntry<'a> {
                ts: u64,
                kind: &'static str,
                scheduler: SchedulerSnapshot<'a>,
            }

            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let entry = JournalEntry {
                ts,
                kind: "snapshot",
                scheduler: SchedulerSnapshot {
                    version: plan.scheduler.version,
                    job_specs: plan.scheduler.job_specs(),
                    job_runtimes: plan.scheduler.job_runtimes(),
                    state_path: plan.scheduler.state_path(),
                    next_job_id: plan.scheduler.next_job_id(),
                    allowed_gpu_indices: plan.scheduler.allowed_gpu_indices(),
                    reservations: &plan.scheduler.reservations,
                    next_reservation_id: plan.scheduler.next_reservation_id,
                },
            };
            let line =
                serde_json::to_string(&entry).context("Failed to serialize journal entry")?;
            if let Some(parent) = plan.journal_path.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create journal directory {}", parent.display())
                })?;
            }
            let attempt_seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = plan.journal_path.with_extension(format!(
                "jsonl.tmp.{}.{}.{}",
                std::process::id(),
                plan.generation,
                attempt_seq
            ));
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)
                .with_context(|| format!("Failed to create {}", tmp_path.display()))?;
            let write_result = (|| -> Result<()> {
                file.write_all(format!("{line}\n").as_bytes())
                    .with_context(|| format!("Failed to write {}", tmp_path.display()))?;
                file.sync_all()
                    .with_context(|| format!("Failed to fsync {}", tmp_path.display()))?;
                Ok(())
            })();
            drop(file);
            if let Err(error) = write_result {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error);
            }
            Ok(WrittenSave {
                generation: plan.generation,
                temp_path: tmp_path,
                target: WrittenTarget::Journal,
                owners: plan.owners,
                journal_path: plan.journal_path,
                truncate_journal: None,
            })
        }
    }
}

fn run_save_plan(
    plan: SavePlan,
    writer: &Mutex<()>,
    committed_generation: &AtomicU64,
) -> Result<CommitResult> {
    let written = write_save_plan(plan)?;
    written.commit(writer, committed_generation)
}

fn truncate_journal(journal_path: &std::path::Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(journal_path)
        .with_context(|| format!("Failed to truncate journal {}", journal_path.display()))?;
    Ok(())
}

impl SchedulerRuntime {
    fn ensure_save_generation(&mut self) -> u64 {
        if self.dirty_generation == 0 {
            self.dirty_generation = 1;
        }
        self.dirty_generation
    }

    /// A shared mutation must be durable before responding to the client.
    pub(in crate::multicall::gflowd) fn persist_shared_changes(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.state_writable && !self.journal_applied,
            "Cannot safely dispatch during journal recovery"
        );
        if !self.dirty {
            return Ok(());
        }
        let generation = self.ensure_save_generation();
        // Environment snapshots can contain sensitive data. A retry inherits
        // its batch ID, so keep a snapshot only while a job still needs it.
        let (live, owners): (HashSet<_>, HashSet<_>) = self
            .job_specs()
            .iter()
            .zip(self.job_runtimes())
            .filter(|(_, rt)| !rt.state.is_final())
            .filter_map(|(spec, _)| {
                spec.shared
                    .as_ref()
                    .map(|s| (s.environment_id, s.owner_uid))
            })
            .unzip();
        self.scheduler
            .environments
            .retain(|key, _| live.contains(key));
        let dir = self
            .scheduler
            .state_path()
            .parent()
            .context("Missing state directory")?;
        let saved = {
            let _writer = self
                .persistence_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let saved = serialization::save_state(
                &self.scheduler,
                dir,
                serialization::SerializationFormat::MessagePack,
                true,
            );
            if saved.is_ok() {
                self.committed_generation
                    .store(generation, Ordering::SeqCst);
            }
            saved
        };
        #[cfg(target_os = "linux")]
        if saved.is_err() {
            // Reconnect for a fresh, durable snapshot. Otherwise a missed
            // grant or stop could stay unsent after storage recovers.
            self.runners.clear();
            self.pending_stop_notifications.clear();
        }
        saved?;
        self.dirty = false;
        self.last_saved_generation = self.last_saved_generation.max(generation);
        #[cfg(target_os = "linux")]
        {
            self.notify_idle_runners(&owners);
            self.drain_ready_stop_notifications();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = owners;
        Ok(())
    }

    /// Build a lock-free persistence plan from the current state.
    fn prepare_save_plan(&mut self, force: bool) -> Result<Option<SavePlan>> {
        if self.is_shared() {
            anyhow::ensure!(
                self.state_writable && !self.journal_applied,
                "Cannot safely dispatch during journal recovery"
            );
        }
        let needs_journal_truncate = self.journal_applied && self.state_writable;
        if !force && !self.dirty && !needs_journal_truncate {
            return Ok(None);
        }
        let committed = self.committed_generation.load(Ordering::SeqCst);
        if !force && self.dirty && !needs_journal_truncate && committed >= self.dirty_generation {
            self.last_saved_generation = self.last_saved_generation.max(committed);
            self.dirty = false;
            #[cfg(target_os = "linux")]
            if self.is_shared() {
                self.drain_ready_stop_notifications();
            }
            return Ok(None);
        }
        if (force || needs_journal_truncate) && (!self.dirty || committed >= self.dirty_generation)
        {
            self.dirty_generation = self.dirty_generation.max(committed).wrapping_add(1).max(1);
        }
        let generation = self.ensure_save_generation();
        if self.is_shared() {
            let (live, owners): (HashSet<_>, HashSet<_>) = self
                .job_specs()
                .iter()
                .zip(self.job_runtimes())
                .filter(|(_, rt)| !rt.state.is_final())
                .filter_map(|(spec, _)| {
                    spec.shared
                        .as_ref()
                        .map(|s| (s.environment_id, s.owner_uid))
                })
                .unzip();
            self.scheduler
                .environments
                .retain(|key, _| live.contains(key));
            let state_dir = self
                .scheduler
                .state_path()
                .parent()
                .context("Missing state directory")?
                .to_path_buf();
            let journal_applied = self.journal_applied;
            return Ok(Some(SavePlan {
                generation,
                scheduler: self.scheduler.persistence_snapshot(),
                target: SaveTarget::State {
                    state_dir,
                    durable: true,
                    journal_applied,
                },
                owners,
                journal_path: self.journal_path.clone(),
            }));
        }
        if self.state_writable {
            let state_dir = self
                .scheduler
                .state_path()
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            let journal_applied = self.journal_applied;
            return Ok(Some(SavePlan {
                generation,
                scheduler: self.scheduler.persistence_snapshot(),
                target: SaveTarget::State {
                    state_dir,
                    durable: false,
                    journal_applied,
                },
                owners: HashSet::new(),
                journal_path: self.journal_path.clone(),
            }));
        }
        if self.journal_writable {
            return Ok(Some(SavePlan {
                generation,
                scheduler: self.scheduler.persistence_snapshot(),
                target: SaveTarget::Journal,
                owners: HashSet::new(),
                journal_path: self.journal_path.clone(),
            }));
        }
        anyhow::bail!(
            "Refusing to persist state: state.json is not writable and journal is not writable"
        );
    }

    #[cfg(target_os = "linux")]
    fn drain_ready_stop_notifications(&mut self) {
        if !self.is_shared() {
            return;
        }
        let saved = self.last_saved_generation;
        let ready: Vec<u32> = self
            .pending_stop_notifications
            .iter()
            .filter(|(_, &req_gen)| req_gen <= saved)
            .map(|(&id, _)| id)
            .collect();
        for id in ready {
            self.pending_stop_notifications.remove(&id);
            self.notify(id);
        }
    }

    fn apply_commit_result(&mut self, commit: &CommitResult) {
        if commit.committed {
            self.last_saved_generation = self.last_saved_generation.max(commit.generation);
            if self.dirty_generation == commit.generation {
                self.dirty = false;
            }
            #[cfg(target_os = "linux")]
            if self.is_shared() {
                self.notify_idle_runners(&commit.owners);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = &commit.owners;
        } else {
            let committed = self.committed_generation.load(Ordering::SeqCst);
            self.last_saved_generation = self.last_saved_generation.max(committed);
            if self.dirty_generation <= self.last_saved_generation {
                self.dirty = false;
            }
        }
        #[cfg(target_os = "linux")]
        self.drain_ready_stop_notifications();
    }

    fn recover_save_failure(&mut self) {
        #[cfg(target_os = "linux")]
        if self.is_shared() {
            // Reconnect for a fresh, durable snapshot. Otherwise a missed
            // grant or stop could stay unsent after storage recovers.
            self.runners.clear();
            self.pending_stop_notifications.clear();
        }
    }

    /// Save scheduler state using a snapshot and a blocking writer thread.
    #[allow(dead_code)]
    pub async fn save_state(&mut self) {
        let plan = match self.prepare_save_plan(true) {
            Ok(Some(plan)) => plan,
            Ok(None) => return,
            Err(error) => {
                tracing::error!("Failed to prepare state save: {error}");
                return;
            }
        };
        let writer = Arc::clone(&self.persistence_writer);
        let committed = Arc::clone(&self.committed_generation);
        let result =
            tokio::task::spawn_blocking(move || run_save_plan(plan, &writer, &committed)).await;
        match result {
            Ok(Ok(commit)) => {
                self.apply_commit_result(&commit);
                if let Some(journal_path) = commit.truncate_journal {
                    let truncated =
                        tokio::task::spawn_blocking(move || truncate_journal(&journal_path)).await;
                    match truncated {
                        Ok(Ok(())) => self.journal_applied = false,
                        Ok(Err(error)) => {
                            tracing::warn!("Failed to truncate journal file: {error}");
                        }
                        Err(error) => {
                            tracing::warn!("Journal truncate task failed: {error}");
                        }
                    }
                }
            }
            Ok(Err(error)) => {
                tracing::error!("Failed to save scheduler state: {error}");
                if !self.state_writable {
                    self.journal_writable = false;
                    self.journal_error = Some(error.to_string());
                }
                self.recover_save_failure();
            }
            Err(error) => {
                tracing::error!("State save task panicked: {error}");
                self.recover_save_failure();
            }
        }
    }

    /// Mark state as dirty without saving immediately
    pub(super) fn mark_dirty(&mut self) {
        if !(self.state_writable || self.journal_writable) {
            return;
        }
        self.dirty = true;
        self.dirty_generation = self.dirty_generation.wrapping_add(1);
        if self.dirty_generation == 0 {
            self.dirty_generation = 1;
        }
        self.deadlines_changed.notify_one();
        if let Some(ref saver) = self.state_saver {
            saver.mark_dirty();
        }
    }

    /// Save state only if dirty flag is set, then clear flag
    #[allow(dead_code)]
    pub async fn save_state_if_dirty(&mut self) {
        if self.dirty {
            if self.is_shared() {
                if let Err(error) = self.persist_shared_changes() {
                    tracing::error!(%error, "Shared state save failed");
                }
                return;
            }
            self.save_state().await;
        }
    }

    /// Set the state saver handle for async background persistence
    pub fn set_state_saver(&mut self, saver: StateSaverHandle) {
        let should_kick = self.dirty;
        self.state_saver = Some(saver);
        if should_kick {
            if let Some(ref saver) = self.state_saver {
                saver.mark_dirty();
            }
        }
    }

    /// Load scheduler state from disk
    pub fn load_state(&mut self) {
        self.state_writable = true;
        self.state_load_error = None;
        self.state_backup_path = None;
        self.journal_applied = false;

        let state_dir = self
            .scheduler
            .state_path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let mut loaded: Option<Scheduler> = None;

        match serialization::load_state_auto(&state_dir) {
            Ok(Some(loaded_scheduler)) => {
                match gflow::core::migrations::migrate_state(loaded_scheduler) {
                    Ok(migrated) => {
                        loaded = Some(migrated);
                    }
                    Err(e) => {
                        let json_path = state_dir.join("state.json");
                        let msgpack_path = state_dir.join("state.msgpack");
                        let backup_path = if msgpack_path.exists() {
                            &msgpack_path
                        } else {
                            &json_path
                        };

                        let (backup_result, backup_err) = backup_state_file(backup_path, "backup");
                        if let Some(err) = backup_err {
                            tracing::error!("Failed to backup state file: {}", err);
                        }

                        self.state_writable = false;
                        self.state_load_error = Some(format!(
                        "State migration failed: {e}. gflowd entered recovery mode (journal) to avoid overwriting your state file."
                    ));
                        self.state_backup_path = backup_result;
                        tracing::error!("{}", self.state_load_error.as_deref().unwrap());

                        if let Ok(Some(scheduler)) = serialization::load_state_auto(&state_dir) {
                            loaded = Some(scheduler);
                        }
                    }
                }
            }
            Ok(None) => {
                tracing::info!(
                    "No existing state file found in {}, starting fresh",
                    state_dir.display()
                );
            }
            Err(e) => {
                let json_path = state_dir.join("state.json");
                let msgpack_path = state_dir.join("state.msgpack");
                let failed_path = if msgpack_path.exists() {
                    &msgpack_path
                } else {
                    &json_path
                };

                let (backup_result, backup_err) = backup_state_file(failed_path, "corrupt");
                if let Some(err) = backup_err {
                    tracing::error!("Failed to backup corrupted state file: {}", err);
                }

                self.state_writable = false;
                self.state_load_error = Some(format!(
                    "Failed to load state file from {}: {e}. gflowd entered recovery mode (journal) to avoid overwriting your state file.",
                    state_dir.display()
                ));
                self.state_backup_path = backup_result;
                tracing::error!("{}", self.state_load_error.as_deref().unwrap());

                self.scheduler.set_next_job_id(2_000_000_000);
            }
        }

        let legacy_json_path = state_dir.join("state.json");
        if should_apply_journal(&legacy_json_path, &self.journal_path) {
            if let Some((snapshot, ts)) = load_last_journal_snapshot(&self.journal_path) {
                tracing::warn!(
                    "Loading scheduler state from journal snapshot (ts={}) at {}",
                    ts,
                    self.journal_path.display()
                );
                loaded = Some(snapshot);
                self.journal_applied = true;
                if self.state_writable {
                    self.dirty = true;
                    self.dirty_generation = self.dirty_generation.wrapping_add(1).max(1);
                }
            }
        }

        if let Some(scheduler) = loaded {
            self.apply_loaded_scheduler(scheduler);
        }

        // The hardware inventory and topology were discovered together at
        // startup. Restoring jobs only changes the available host memory.
        self.scheduler.refresh_available_memory();
    }

    pub(super) fn init_journal(&mut self) {
        self.journal_writable = false;
        self.journal_error = None;

        if let Some(parent) = self.journal_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                self.journal_error = Some(format!("Failed to create journal dir: {e}"));
                tracing::error!("{}", self.journal_error.as_deref().unwrap());
                return;
            }
        }

        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.journal_path)
        {
            Ok(_) => {
                self.journal_writable = true;
            }
            Err(e) => {
                self.journal_error = Some(format!(
                    "Failed to open journal file {}: {e}",
                    self.journal_path.display()
                ));
                tracing::error!("{}", self.journal_error.as_deref().unwrap());
            }
        }
    }

    fn apply_loaded_scheduler(&mut self, loaded: Scheduler) {
        self.scheduler.apply_persisted_state(loaded);
        self.scheduler.rebuild_user_jobs_index();
    }
}

/// Snapshot dirty scheduler state under a brief lock, then serialize and write
/// it on a Tokio blocking thread without holding the scheduler lock.
///
/// The write and post-commit reconciliation run in a detached task so dropping
/// a caller future (e.g. an HTTP disconnect) cannot orphan `apply_commit_result`,
/// journal truncation, or failure recovery.
pub(crate) async fn persist_pending_state(state: &SharedState, force: bool) -> bool {
    let (plan, writer, committed) = {
        let mut guard = state.write().await;
        match guard.prepare_save_plan(force) {
            Ok(Some(plan)) => (
                plan,
                Arc::clone(&guard.persistence_writer),
                Arc::clone(&guard.committed_generation),
            ),
            Ok(None) => return true,
            Err(error) => {
                tracing::error!("Failed to prepare state save: {error}");
                return false;
            }
        }
    };
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let result =
            tokio::task::spawn_blocking(move || run_save_plan(plan, &writer, &committed)).await;
        match result {
            Ok(Ok(commit)) => {
                let journal_to_truncate = commit.truncate_journal.clone();
                {
                    let mut guard = state.write().await;
                    guard.apply_commit_result(&commit);
                }
                if let Some(journal_path) = journal_to_truncate {
                    let truncated =
                        tokio::task::spawn_blocking(move || truncate_journal(&journal_path)).await;
                    match truncated {
                        Ok(Ok(())) => {
                            state.write().await.journal_applied = false;
                        }
                        Ok(Err(error)) => {
                            tracing::warn!("Failed to truncate journal file: {error}");
                            state.write().await.mark_dirty();
                        }
                        Err(error) => {
                            tracing::warn!("Journal truncate task failed: {error}");
                            state.write().await.mark_dirty();
                        }
                    }
                }
                true
            }
            Ok(Err(error)) => {
                tracing::error!("Failed to save scheduler state: {error}");
                let mut guard = state.write().await;
                if !guard.state_writable {
                    guard.journal_writable = false;
                    guard.journal_error = Some(error.to_string());
                }
                guard.recover_save_failure();
                false
            }
            Err(error) => {
                tracing::error!("State save task panicked: {error}");
                state.write().await.recover_save_failure();
                false
            }
        }
    })
    .await
    .unwrap_or_else(|error| {
        tracing::error!("State save coordinator task failed: {error}");
        false
    })
}

fn should_apply_journal(state_path: &std::path::Path, journal_path: &std::path::Path) -> bool {
    let Ok(j_meta) = std::fs::metadata(journal_path) else {
        return false;
    };
    if j_meta.len() == 0 {
        return false;
    }
    let Ok(j_mtime) = j_meta.modified() else {
        return true;
    };

    let Ok(s_meta) = std::fs::metadata(state_path) else {
        return true;
    };
    let Ok(s_mtime) = s_meta.modified() else {
        return true;
    };

    j_mtime >= s_mtime
}

fn load_last_journal_snapshot(journal_path: &std::path::Path) -> Option<(Scheduler, u64)> {
    #[derive(serde::Deserialize)]
    struct Entry {
        ts: u64,
        kind: String,
        scheduler: Scheduler,
    }

    let content = std::fs::read_to_string(journal_path).ok()?;
    let line = content.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let entry = serde_json::from_str::<Entry>(line).ok()?;
    if entry.kind != "snapshot" {
        return None;
    }
    Some((entry.scheduler, entry.ts))
}

fn backup_state_file(
    path: &std::path::Path,
    kind: &str,
) -> (Option<PathBuf>, Option<anyhow::Error>) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let backup_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!("{name}.{kind}.{ts}"),
        None => format!("state.{kind}.{ts}"),
    };
    let backup_path = path.with_file_name(backup_name);
    match std::fs::copy(path, &backup_path) {
        Ok(_) => (Some(backup_path), None),
        Err(e) => (None, Some(anyhow::anyhow!(e))),
    }
}
