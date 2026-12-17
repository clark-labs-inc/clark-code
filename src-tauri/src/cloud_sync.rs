//! Native single-flight cloud conversation synchronization coordinator.
//!
//! Owns revision monotonicity, bounded live-checkpoint throttling/deferral,
//! FNV-1a payload deduplication, local WAL durability commits, cloud
//! publication retries, conflict/deletion fencing, and account-epoch isolation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_core::{RunStatus, Snapshot, TimelineItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

use crate::commands::{
    publish_staged_conversation, CloudPublicationOutcome, ConversationPublication,
};
use crate::state::AppState;

const LIVE_THROTTLE_BYTES: usize = 1_048_576;
const LIVE_DEFER_BYTES: usize = 8 * 1_048_576;
const LARGE_LIVE_MIN_INTERVAL: Duration = Duration::from_secs(5);
const DELETE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStatus {
    Running,
    Idle,
}

impl SyncStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
        }
    }

    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationSyncEnqueue {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub project: Option<String>,
    pub repository_fingerprint: Option<String>,
    pub remote_host: Option<String>,
    pub mode: Option<String>,
    #[serde(default)]
    pub title_locked: bool,
    pub specialist_context: Option<Value>,
    pub fallback_rev: Option<i64>,
    pub status: SyncStatus,
    pub mutation_id: Option<String>,
    pub snapshot: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedSyncJob {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub project: Option<String>,
    pub repository_fingerprint: Option<String>,
    pub remote_host: Option<String>,
    pub mode: Option<String>,
    pub title_locked: bool,
    pub specialist_context: Option<Value>,
    pub rev: i64,
    pub base_rev: i64,
    pub status: SyncStatus,
    pub mutation_id: String,
    pub checkpoint_seq: i64,
    pub snapshot: Snapshot,
    pub fingerprint: (u64, usize),
    pub force_publish: bool,
}

impl PreparedSyncJob {
    fn metadata_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "provider": self.provider,
            "project": self.project,
            "repositoryFingerprint": self.repository_fingerprint,
            "remoteHost": self.remote_host,
            "mode": self.mode,
            "titleLocked": self.title_locked,
            "specialistContext": self.specialist_context,
            "rev": self.base_rev,
            "archived": false,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyncPublishOutcome {
    Published {
        rev: i64,
        sealed_through: usize,
        large: bool,
    },
    Superseded,
    Retry {
        message: String,
        retry_after_ms: u64,
    },
    Conflict(String),
    Deleted(String),
    Rejected(String),
}

impl From<CloudPublicationOutcome> for SyncPublishOutcome {
    fn from(outcome: CloudPublicationOutcome) -> Self {
        match outcome {
            CloudPublicationOutcome::Published {
                rev,
                sealed_through,
                large,
            } => Self::Published {
                rev,
                sealed_through,
                large,
            },
            CloudPublicationOutcome::Superseded => Self::Superseded,
            CloudPublicationOutcome::Retry {
                message,
                retry_after_ms,
            } => Self::Retry {
                message,
                retry_after_ms,
            },
            CloudPublicationOutcome::Conflict(msg) => Self::Conflict(msg),
            CloudPublicationOutcome::Deleted(msg) => Self::Deleted(msg),
            CloudPublicationOutcome::Rejected(msg) => Self::Rejected(msg),
        }
    }
}

#[async_trait::async_trait]
pub(crate) trait SyncBackend: Send + Sync + 'static {
    async fn commit_pending(&self, owner_scope: &str, job: &PreparedSyncJob) -> Result<(), String>;
    async fn publish(
        &self,
        owner_scope: &str,
        job: &PreparedSyncJob,
        retry_attempt: u32,
    ) -> SyncPublishOutcome;
    fn emit_conflict(&self, conversation_id: &str);
    fn emit_deleted(&self, conversation_id: &str);
    fn emit_warning(&self, message: &str);
    fn emit_synced(&self, conversation_id: &str, rev: i64, sealed_through: usize, large: bool);
}

pub(crate) struct TauriSyncBackend {
    app: AppHandle,
    state: AppState,
}

impl TauriSyncBackend {
    pub(crate) fn new(app: AppHandle, state: AppState) -> Self {
        Self { app, state }
    }
}

#[async_trait::async_trait]
impl SyncBackend for TauriSyncBackend {
    async fn commit_pending(&self, owner_scope: &str, job: &PreparedSyncJob) -> Result<(), String> {
        crate::trajectory::commit_pending_snapshot(
            crate::trajectory::outbox_path(&self.app)?,
            owner_scope.to_string(),
            job.id.clone(),
            job.metadata_json(),
            job.snapshot.clone(),
            job.base_rev,
            job.checkpoint_seq,
            job.status.is_running(),
            job.mutation_id.clone(),
        )
        .await
    }

    async fn publish(
        &self,
        _owner_scope: &str,
        job: &PreparedSyncJob,
        retry_attempt: u32,
    ) -> SyncPublishOutcome {
        let publication = ConversationPublication {
            id: job.id.clone(),
            title: job.title.clone(),
            provider: job.provider.clone(),
            project: job.project.clone(),
            repository_fingerprint: job.repository_fingerprint.clone(),
            remote_host: job.remote_host.clone(),
            mode: job.mode.clone(),
            title_locked: job.title_locked,
            specialist_context: job.specialist_context.clone(),
            rev: job.rev,
            base_rev: job.base_rev,
            status: Some(job.status.as_str().to_string()),
            mutation_id: job.mutation_id.clone(),
            retry_attempt,
        };
        match publish_staged_conversation(&self.app, &self.state, publication).await {
            Ok(outcome) => outcome.into(),
            Err(error) => SyncPublishOutcome::Retry {
                message: error,
                retry_after_ms: backoff_ms(retry_attempt),
            },
        }
    }

    fn emit_conflict(&self, conversation_id: &str) {
        let _ = self
            .app
            .emit("cloud-conversation-conflict", conversation_id);
    }

    fn emit_deleted(&self, conversation_id: &str) {
        let _ = self.app.emit("cloud-conversation-deleted", conversation_id);
    }

    fn emit_warning(&self, message: &str) {
        let _ = self.app.emit("cloud-sync-warning", message);
    }

    fn emit_synced(&self, conversation_id: &str, rev: i64, sealed_through: usize, large: bool) {
        let _ = self.app.emit(
            "cloud-conversation-synced",
            serde_json::json!({
                "id": conversation_id,
                "rev": rev,
                "sealedThrough": sealed_through,
                "large": large,
            }),
        );
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ConversationKey {
    owner_scope: String,
    id: String,
}

impl ConversationKey {
    fn new(owner_scope: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            owner_scope: owner_scope.into(),
            id: id.into(),
        }
    }
}

struct ConversationSyncEntry {
    server_rev: i64,
    assigned_rev: i64,
    sealed_through: usize,
    last_large_live_at: Option<Instant>,
    last_sent_fingerprint: Option<(u64, usize)>,
    pending: Option<PreparedSyncJob>,
    inflight: Option<String>,
    locally_durable_mutations: HashSet<String>,
    conflicted: bool,
    deleting: bool,
    worker_active: bool,
    retry_attempts: u32,
    commit_mutex: Arc<AsyncMutex<()>>,
    wake_notify: Arc<Notify>,
    inflight_done_notify: Arc<Notify>,
}

impl Default for ConversationSyncEntry {
    fn default() -> Self {
        Self {
            server_rev: 0,
            assigned_rev: 0,
            sealed_through: 0,
            last_large_live_at: None,
            last_sent_fingerprint: None,
            pending: None,
            inflight: None,
            locally_durable_mutations: HashSet::new(),
            conflicted: false,
            deleting: false,
            worker_active: false,
            retry_attempts: 0,
            commit_mutex: Arc::new(AsyncMutex::new(())),
            wake_notify: Arc::new(Notify::new()),
            inflight_done_notify: Arc::new(Notify::new()),
        }
    }
}

struct CoordinatorInner {
    epoch: u64,
    entries: HashMap<ConversationKey, ConversationSyncEntry>,
    durable_notify: Arc<Notify>,
    reset_notify: Arc<Notify>,
}

impl Default for CoordinatorInner {
    fn default() -> Self {
        Self {
            epoch: 0,
            entries: HashMap::new(),
            durable_notify: Arc::new(Notify::new()),
            reset_notify: Arc::new(Notify::new()),
        }
    }
}

#[derive(Clone)]
pub struct CloudSyncEngine {
    inner: Arc<StdMutex<CoordinatorInner>>,
}

impl Default for CloudSyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct DeleteGuard {
    inner: Arc<StdMutex<CoordinatorInner>>,
    key: ConversationKey,
    epoch: u64,
    deleted: bool,
}

impl DeleteGuard {
    pub(crate) fn finish_deleted(mut self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.epoch == self.epoch {
            guard.entries.remove(&self.key);
        }
        self.deleted = true;
    }
}

impl Drop for DeleteGuard {
    fn drop(&mut self) {
        if self.deleted {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.epoch == self.epoch {
            if let Some(entry) = guard.entries.get_mut(&self.key) {
                entry.deleting = false;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EnqueueOutcome {
    Queued,
    Deferred,
    Ignored,
}

impl CloudSyncEngine {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(CoordinatorInner::default())),
        }
    }

    pub(crate) fn record_server_rev(&self, owner_scope: &str, id: &str, rev: i64) {
        if rev <= 0 {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard
            .entries
            .entry(ConversationKey::new(owner_scope, id))
            .or_default();
        if rev > entry.server_rev {
            entry.server_rev = rev;
        }
    }

    pub(crate) fn record_loaded(
        &self,
        owner_scope: &str,
        id: &str,
        rev: Option<i64>,
        sealed_through: Option<usize>,
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard
            .entries
            .entry(ConversationKey::new(owner_scope, id))
            .or_default();
        entry.conflicted = false;
        entry.last_sent_fingerprint = None;
        if let Some(rev) = rev {
            if rev > entry.server_rev {
                entry.server_rev = rev;
            }
        }
        if let Some(cursor) = sealed_through {
            entry.sealed_through = entry.sealed_through.max(cursor);
        }
    }

    pub(crate) fn reset(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.epoch = guard.epoch.wrapping_add(1);
        for entry in guard.entries.values() {
            entry.wake_notify.notify_waiters();
            entry.inflight_done_notify.notify_waiters();
        }
        guard.entries.clear();
        guard.durable_notify.notify_waiters();
        guard.reset_notify.notify_waiters();
    }

    pub(crate) async fn enqueue(
        &self,
        owner_scope: &str,
        request: ConversationSyncEnqueue,
        backend: Arc<dyn SyncBackend>,
    ) -> Result<EnqueueOutcome, String> {
        self.enqueue_at(owner_scope, request, backend, now_unix_ms(), Instant::now())
            .await
    }

    async fn enqueue_at(
        &self,
        owner_scope: &str,
        request: ConversationSyncEnqueue,
        backend: Arc<dyn SyncBackend>,
        now_ms: i64,
        now_instant: Instant,
    ) -> Result<EnqueueOutcome, String> {
        let normalized = crate::trajectory::normalize_snapshot_value(request.snapshot);
        let typed_snapshot: Snapshot = serde_json::from_value(normalized)
            .map_err(|error| format!("decode desktop sync snapshot: {error}"))?;
        let checkpoint_seq = typed_snapshot.history_checkpoint.unwrap_or_default();
        let force_publish = request.mutation_id.is_some();
        let mutation_id = request
            .mutation_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let key = ConversationKey::new(owner_scope, &request.id);
        let (spawn_worker, epoch) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let epoch = guard.epoch;
            let entry = guard.entries.entry(key.clone()).or_default();
            if entry.deleting || entry.conflicted {
                return Ok(EnqueueOutcome::Ignored);
            }
            let effective_sealed = entry.sealed_through.max(typed_snapshot.timeline_offset);
            let head = bounded_head_for_live_policy(&typed_snapshot, effective_sealed);
            let head_json = serde_json::to_vec(&head)
                .map_err(|error| format!("serialize bounded sync head: {error}"))?;
            if request.status.is_running() {
                if head_json.len() > LIVE_DEFER_BYTES {
                    return Ok(EnqueueOutcome::Deferred);
                }
                if head_json.len() > LIVE_THROTTLE_BYTES {
                    if let Some(last) = entry.last_large_live_at {
                        if now_instant.saturating_duration_since(last) < LARGE_LIVE_MIN_INTERVAL {
                            return Ok(EnqueueOutcome::Deferred);
                        }
                    }
                    entry.last_large_live_at = Some(now_instant);
                }
            }

            let base_rev = if entry.server_rev > 0 {
                entry.server_rev
            } else {
                request.fallback_rev.unwrap_or(0)
            };
            let rev = now_ms
                .max(base_rev.saturating_add(1))
                .max(entry.assigned_rev.saturating_add(1));
            entry.assigned_rev = rev;

            let fingerprint = compute_fingerprint(
                &request.title,
                &request.provider,
                request.project.as_deref(),
                request.repository_fingerprint.as_deref(),
                request.remote_host.as_deref(),
                request.mode.as_deref(),
                request.title_locked,
                request.status,
                &head_json,
            );
            let job = PreparedSyncJob {
                id: request.id,
                title: request.title,
                provider: request.provider,
                project: request.project,
                repository_fingerprint: request.repository_fingerprint,
                remote_host: request.remote_host,
                mode: request.mode,
                title_locked: request.title_locked,
                specialist_context: request.specialist_context,
                rev,
                base_rev,
                status: request.status,
                mutation_id,
                checkpoint_seq,
                snapshot: typed_snapshot,
                fingerprint,
                force_publish,
            };
            entry.pending = Some(job);
            entry.wake_notify.notify_waiters();
            let should_spawn = !entry.worker_active;
            if should_spawn {
                entry.worker_active = true;
            }
            (should_spawn, epoch)
        };

        if spawn_worker {
            let engine = self.clone();
            tokio::spawn(async move {
                engine.run_conversation_worker(key, epoch, backend).await;
            });
        }

        Ok(EnqueueOutcome::Queued)
    }

    pub(crate) async fn flush_durable(
        &self,
        owner_scope: &str,
        backend: Arc<dyn SyncBackend>,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let (undurable_pending, durable_notify, reset_notify, epoch) = {
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut missing = Vec::new();
                let mut inflight_waiting = false;
                for (key, entry) in &guard.entries {
                    if key.owner_scope != owner_scope || entry.deleting || entry.conflicted {
                        continue;
                    }
                    if let Some(job) = &entry.pending {
                        let same_fingerprint =
                            !job.force_publish && entry.last_sent_fingerprint == Some(job.fingerprint);
                        if !same_fingerprint
                            && !entry.locally_durable_mutations.contains(&job.mutation_id)
                        {
                            missing.push((key.clone(), job.clone(), entry.commit_mutex.clone()));
                        }
                    }
                    if let Some(inflight_id) = &entry.inflight {
                        if !entry.locally_durable_mutations.contains(inflight_id) {
                            inflight_waiting = true;
                        }
                    }
                }
                if missing.is_empty() && !inflight_waiting {
                    return true;
                }
                (
                    missing,
                    guard.durable_notify.clone(),
                    guard.reset_notify.clone(),
                    guard.epoch,
                )
            };

            if !undurable_pending.is_empty() {
                for (key, job, commit_mutex) in undurable_pending {
                    if self
                        .ensure_job_locally_durable(&key, epoch, &job, &commit_mutex, &*backend)
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                continue;
            }

            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            tokio::select! {
                _ = tokio::time::sleep(remaining.min(Duration::from_millis(25))) => {}
                _ = durable_notify.notified() => {}
                _ = reset_notify.notified() => return true,
            }
        }
    }

    pub(crate) async fn begin_delete_and_wait(
        &self,
        owner_scope: &str,
        id: &str,
    ) -> DeleteGuard {
        let key = ConversationKey::new(owner_scope, id);
        let (inflight_done_notify, reset_notify, epoch) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let epoch = guard.epoch;
            let entry = guard.entries.entry(key.clone()).or_default();
            entry.deleting = true;
            entry.pending = None;
            entry.conflicted = false;
            entry.retry_attempts = 0;
            entry.wake_notify.notify_waiters();
            (
                entry.inflight_done_notify.clone(),
                guard.reset_notify.clone(),
                epoch,
            )
        };

        let deadline = Instant::now() + DELETE_WAIT_TIMEOUT;
        loop {
            let done = {
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.epoch != epoch {
                    true
                } else {
                    guard
                        .entries
                        .get(&key)
                        .is_none_or(|entry| entry.inflight.is_none())
                }
            };
            if done || Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = inflight_done_notify.notified() => {}
                _ = reset_notify.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        DeleteGuard {
            inner: self.inner.clone(),
            key,
            epoch,
            deleted: false,
        }
    }

    async fn ensure_job_locally_durable(
        &self,
        key: &ConversationKey,
        epoch: u64,
        job: &PreparedSyncJob,
        commit_mutex: &Arc<AsyncMutex<()>>,
        backend: &dyn SyncBackend,
    ) -> Result<(), String> {
        let _commit_lock = commit_mutex.lock().await;
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.epoch != epoch {
                return Err("cloud account epoch changed".into());
            }
            let Some(entry) = guard.entries.get(key) else {
                return Err("conversation sync entry removed".into());
            };
            if entry.deleting || entry.conflicted {
                return Err("conversation sync cancelled".into());
            }
            if entry.locally_durable_mutations.contains(&job.mutation_id) {
                return Ok(());
            }
        }

        backend.commit_pending(&key.owner_scope, job).await?;

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.epoch != epoch {
            return Err("cloud account epoch changed".into());
        }
        let durable_notify = guard.durable_notify.clone();
        if let Some(entry) = guard.entries.get_mut(key) {
            entry.locally_durable_mutations.insert(job.mutation_id.clone());
        }
        durable_notify.notify_waiters();
        Ok(())
    }

    async fn run_conversation_worker(
        &self,
        key: ConversationKey,
        epoch: u64,
        backend: Arc<dyn SyncBackend>,
    ) {
        loop {
            let next = {
                let mut guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.epoch != epoch {
                    return;
                }
                let durable_notify = guard.durable_notify.clone();
                let Some(entry) = guard.entries.get_mut(&key) else {
                    return;
                };
                if entry.deleting || entry.conflicted {
                    entry.worker_active = false;
                    entry.inflight = None;
                    entry.inflight_done_notify.notify_waiters();
                    durable_notify.notify_waiters();
                    return;
                }
                let Some(mut job) = entry.pending.take() else {
                    entry.worker_active = false;
                    entry.inflight = None;
                    entry.inflight_done_notify.notify_waiters();
                    durable_notify.notify_waiters();
                    return;
                };

                if !job.force_publish && entry.last_sent_fingerprint == Some(job.fingerprint) {
                    entry.retry_attempts = 0;
                    continue;
                }

                // Refresh base_rev at dispatch time in case server_rev advanced
                // from an earlier publish or cloud GET while this job waited.
                if entry.server_rev > 0 {
                    job.base_rev = entry.server_rev;
                }
                if job.rev <= job.base_rev {
                    job.rev = job.base_rev.saturating_add(1);
                    entry.assigned_rev = entry.assigned_rev.max(job.rev);
                }

                entry.inflight = Some(job.mutation_id.clone());
                let retry_attempt = entry.retry_attempts;
                (
                    job,
                    retry_attempt,
                    entry.commit_mutex.clone(),
                    entry.wake_notify.clone(),
                    guard.reset_notify.clone(),
                )
            };

            let (job, retry_attempt, commit_mutex, wake_notify, reset_notify) = next;
            if let Err(error) = self
                .ensure_job_locally_durable(&key, epoch, &job, &commit_mutex, &*backend)
                .await
            {
                let mut guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let durable_notify = guard.durable_notify.clone();
                if guard.epoch == epoch {
                    if let Some(entry) = guard.entries.get_mut(&key) {
                        if entry.inflight.as_deref() == Some(job.mutation_id.as_str()) {
                            entry.inflight = None;
                        }
                        entry.inflight_done_notify.notify_waiters();
                        if !entry.deleting && !entry.conflicted && entry.pending.is_none() {
                            entry.worker_active = false;
                            backend.emit_warning(&format!(
                                "Clark Code could not save this conversation locally: {error}"
                            ));
                            return;
                        }
                    }
                }
                durable_notify.notify_waiters();
                continue;
            }

            let outcome = backend.publish(&key.owner_scope, &job, retry_attempt).await;
            let retry_delay = {
                let mut guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.epoch != epoch {
                    return;
                }
                let durable_notify = guard.durable_notify.clone();
                let Some(entry) = guard.entries.get_mut(&key) else {
                    return;
                };
                if entry.inflight.as_deref() == Some(job.mutation_id.as_str()) {
                    entry.inflight = None;
                }
                entry.inflight_done_notify.notify_waiters();

                let mut wait_duration: Option<Duration> = None;
                match outcome {
                    SyncPublishOutcome::Published {
                        rev,
                        sealed_through,
                        large,
                    } => {
                        entry.server_rev = entry.server_rev.max(rev);
                        entry.sealed_through = entry.sealed_through.max(sealed_through);
                        entry.last_sent_fingerprint = Some(job.fingerprint);
                        entry.retry_attempts = 0;
                        entry.locally_durable_mutations.remove(&job.mutation_id);
                        backend.emit_synced(&job.id, rev, sealed_through, large);
                    }
                    SyncPublishOutcome::Superseded => {
                        entry.retry_attempts = 0;
                        entry.locally_durable_mutations.remove(&job.mutation_id);
                    }
                    SyncPublishOutcome::Conflict(_) => {
                        entry.conflicted = true;
                        entry.pending = None;
                        entry.retry_attempts = 0;
                        entry.locally_durable_mutations.remove(&job.mutation_id);
                        entry.worker_active = false;
                        durable_notify.notify_waiters();
                        backend.emit_conflict(&job.id);
                        return;
                    }
                    SyncPublishOutcome::Deleted(_) => {
                        entry.pending = None;
                        entry.retry_attempts = 0;
                        entry.locally_durable_mutations.remove(&job.mutation_id);
                        entry.worker_active = false;
                        durable_notify.notify_waiters();
                        backend.emit_deleted(&job.id);
                        backend.emit_warning(
                            "This conversation was deleted on another device, so Clark Code stopped syncing it here.",
                        );
                        return;
                    }
                    SyncPublishOutcome::Rejected(message) => {
                        entry.pending = None;
                        entry.retry_attempts = 0;
                        entry.locally_durable_mutations.remove(&job.mutation_id);
                        entry.worker_active = false;
                        durable_notify.notify_waiters();
                        backend.emit_warning(&format!("This conversation could not sync: {message}"));
                        return;
                    }
                    SyncPublishOutcome::Retry {
                        message,
                        retry_after_ms,
                    } => {
                        tracing::debug!(
                            conversation_id = %job.id,
                            attempt = retry_attempt,
                            %message,
                            "conversation snapshot publish deferred for retry"
                        );
                        if !entry.deleting && !entry.conflicted {
                            if entry.pending.is_none() {
                                entry.pending = Some(job);
                                entry.retry_attempts = entry.retry_attempts.saturating_add(1);
                                wait_duration = Some(Duration::from_millis(
                                    retry_after_ms.max(10).min(30_000),
                                ));
                            } else {
                                // A newer snapshot already superseded this retry.
                                entry.retry_attempts = 0;
                            }
                        }
                    }
                }
                durable_notify.notify_waiters();
                wait_duration
            };

            if let Some(delay) = retry_delay {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = wake_notify.notified() => {}
                    _ = reset_notify.notified() => return,
                }
            }
        }
    }
}

fn backoff_ms(attempt: u32) -> u64 {
    (1_000u64 << attempt.min(5)).min(30_000)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(1)
}

/// Mirror `historyFingerprintHead`: bound size checks and FNV-1a hashing to the
/// retained unsealed tail without mutating durable state.
fn bounded_head_for_live_policy(snapshot: &Snapshot, already_sealed_through: usize) -> Snapshot {
    let base = snapshot.timeline_offset;
    let Some(local_start) = already_sealed_through.checked_sub(base) else {
        return snapshot.clone();
    };
    if local_start > snapshot.timeline.len() {
        return snapshot.clone();
    }
    let active = snapshot.starting
        || snapshot.runs.values().any(|run| {
            matches!(
                run.status,
                RunStatus::Queued | RunStatus::Running | RunStatus::AwaitingInput
            )
        });
    let checkpoint = snapshot
        .model_context_checkpoint
        .as_ref()
        .map(|value| value.timeline_index);
    let compacted_end = checkpoint
        .unwrap_or(base)
        .saturating_sub(base)
        .min(snapshot.timeline.len());
    let seal_end = if active {
        local_start
    } else {
        local_start.max(compacted_end.saturating_sub(agent_core::TRANSCRIPT_TAIL_ITEMS))
    };
    if seal_end == 0 {
        return snapshot.clone();
    }

    let mut head = snapshot.clone();
    head.timeline.drain(..seal_end);
    head.timeline_offset = base + seal_end;
    let tool_ids: HashSet<_> = head
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let artifact_ids: HashSet<_> = head
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::Artifact { id } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let incident_ids: HashSet<_> = head
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::ProviderIncident { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    head.tool_calls.retain(|id, _| tool_ids.contains(id));
    head.artifacts
        .retain(|artifact| artifact_ids.contains(&artifact.id));
    head.provider_incidents
        .retain(|id, _| incident_ids.contains(id));
    head
}

#[allow(clippy::too_many_arguments)]
fn compute_fingerprint(
    title: &str,
    provider: &str,
    project: Option<&str>,
    repository_fingerprint: Option<&str>,
    remote_host: Option<&str>,
    mode: Option<&str>,
    title_locked: bool,
    status: SyncStatus,
    head_json: &[u8],
) -> (u64, usize) {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut len: usize = 0;
    let feed = |bytes: &[u8], h: &mut u64, total: &mut usize| {
        for &byte in bytes {
            *h ^= u64::from(byte);
            *h = h.wrapping_mul(0x100000001b3);
        }
        *total += bytes.len();
    };
    for field in [
        title.as_bytes(),
        b"\x00",
        provider.as_bytes(),
        b"\x00",
        project.unwrap_or("").as_bytes(),
        b"\x00",
        repository_fingerprint.unwrap_or("").as_bytes(),
        b"\x00",
        remote_host.unwrap_or("").as_bytes(),
        b"\x00",
        mode.unwrap_or("").as_bytes(),
        b"\x00",
        if title_locked { b"1" } else { b"0" },
        b"\x00",
        status.as_str().as_bytes(),
        b"\x00",
        head_json,
    ] {
        feed(field, &mut hash, &mut len);
    }
    (hash, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::projection::RunView;
    use agent_core::{ContentBlock, Role, RunId};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct ScriptedBackend {
        commits: StdMutex<Vec<(String, String, i64)>>,
        publishes: StdMutex<Vec<(String, i64, i64, String, u32)>>,
        scripted_outcomes: StdMutex<VecDeque<SyncPublishOutcome>>,
        publish_gate: StdMutex<Option<Arc<Notify>>>,
        publish_started: Arc<Notify>,
        fail_commit: AtomicBool,
        conflicts: StdMutex<Vec<String>>,
        deletions: StdMutex<Vec<String>>,
        warnings: StdMutex<Vec<String>>,
        synced: StdMutex<Vec<(String, i64, usize, bool)>>,
        publish_calls: AtomicUsize,
    }

    impl ScriptedBackend {
        fn new(outcomes: impl IntoIterator<Item = SyncPublishOutcome>) -> Self {
            Self {
                commits: StdMutex::new(Vec::new()),
                publishes: StdMutex::new(Vec::new()),
                scripted_outcomes: StdMutex::new(outcomes.into_iter().collect()),
                publish_gate: StdMutex::new(None),
                publish_started: Arc::new(Notify::new()),
                fail_commit: AtomicBool::new(false),
                conflicts: StdMutex::new(Vec::new()),
                deletions: StdMutex::new(Vec::new()),
                warnings: StdMutex::new(Vec::new()),
                synced: StdMutex::new(Vec::new()),
                publish_calls: AtomicUsize::new(0),
            }
        }

        fn block_publish(&self) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            *self.publish_gate.lock().unwrap() = Some(gate.clone());
            gate
        }
    }

    #[async_trait::async_trait]
    impl SyncBackend for ScriptedBackend {
        async fn commit_pending(
            &self,
            owner_scope: &str,
            job: &PreparedSyncJob,
        ) -> Result<(), String> {
            if self.fail_commit.load(Ordering::SeqCst) {
                return Err("disk full".into());
            }
            self.commits
                .lock()
                .unwrap()
                .push((owner_scope.to_string(), job.mutation_id.clone(), job.rev));
            Ok(())
        }

        async fn publish(
            &self,
            _owner_scope: &str,
            job: &PreparedSyncJob,
            retry_attempt: u32,
        ) -> SyncPublishOutcome {
            self.publish_calls.fetch_add(1, Ordering::SeqCst);
            self.publishes.lock().unwrap().push((
                job.id.clone(),
                job.rev,
                job.base_rev,
                job.mutation_id.clone(),
                retry_attempt,
            ));
            let gate = self.publish_gate.lock().unwrap().take();
            self.publish_started.notify_waiters();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.scripted_outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(SyncPublishOutcome::Published {
                    rev: job.rev,
                    sealed_through: job.snapshot.timeline_offset,
                    large: false,
                })
        }

        fn emit_conflict(&self, conversation_id: &str) {
            self.conflicts
                .lock()
                .unwrap()
                .push(conversation_id.to_string());
        }

        fn emit_deleted(&self, conversation_id: &str) {
            self.deletions
                .lock()
                .unwrap()
                .push(conversation_id.to_string());
        }

        fn emit_warning(&self, message: &str) {
            self.warnings.lock().unwrap().push(message.to_string());
        }

        fn emit_synced(&self, conversation_id: &str, rev: i64, sealed_through: usize, large: bool) {
            self.synced
                .lock()
                .unwrap()
                .push((conversation_id.to_string(), rev, sealed_through, large));
        }
    }

    fn sync_req(id: &str, status: SyncStatus, text: &str) -> ConversationSyncEnqueue {
        let mut snapshot = Snapshot::new();
        if status.is_running() {
            snapshot.runs.insert(
                RunId::new("run-1"),
                RunView {
                    id: RunId::new("run-1"),
                    status: RunStatus::Running,
                    usage: None,
                    outcome: None,
                    checkpoint: None,
                },
            );
        }
        if !text.is_empty() {
            snapshot.timeline.push(TimelineItem::Message {
                run: RunId::new("run-1"),
                role: Role::Agent,
                blocks: vec![ContentBlock::text(text)],
                phase: None,
                stream_boundary: false,
            });
        }
        ConversationSyncEnqueue {
            id: id.into(),
            title: "Test chat".into(),
            provider: "local".into(),
            project: None,
            repository_fingerprint: None,
            remote_host: None,
            mode: None,
            title_locked: false,
            specialist_context: None,
            fallback_rev: None,
            status,
            mutation_id: None,
            snapshot: serde_json::to_value(snapshot).unwrap(),
        }
    }

    #[tokio::test]
    async fn coalesces_rapid_enqueues_to_latest_single_flight() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let gate = backend.block_publish();

        engine
            .enqueue("owner", sync_req("c1", SyncStatus::Running, "first"), backend.clone())
            .await
            .unwrap();
        backend.publish_started.notified().await;

        engine
            .enqueue("owner", sync_req("c1", SyncStatus::Running, "second"), backend.clone())
            .await
            .unwrap();
        engine
            .enqueue("owner", sync_req("c1", SyncStatus::Idle, "third"), backend.clone())
            .await
            .unwrap();

        gate.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.publish_calls.load(Ordering::SeqCst) < 2
                || backend.synced.lock().unwrap().len() < 2
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("coalesced second publish should finish");

        let publishes = backend.publishes.lock().unwrap();
        assert_eq!(publishes.len(), 2);
        assert!(publishes[1].1 > publishes[0].1);
        assert_eq!(backend.commits.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn skips_byte_identical_redelivery_via_fingerprint() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));

        engine
            .enqueue("owner", sync_req("c1", SyncStatus::Idle, "same"), backend.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.synced.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        engine
            .enqueue("owner", sync_req("c1", SyncStatus::Idle, "same"), backend.clone())
            .await
            .unwrap();
        assert!(engine.flush_durable("owner", backend.clone(), Duration::from_millis(200)).await);
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(backend.publish_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.commits.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn assigns_strictly_monotonic_revisions_within_same_millisecond() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let now_instant = Instant::now();

        for i in 0..3 {
            engine
                .enqueue_at(
                    "owner",
                    sync_req("c-mono", SyncStatus::Idle, &format!("msg-{i}")),
                    backend.clone(),
                    10_000,
                    now_instant,
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while backend.synced.lock().unwrap().len() <= i {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        let revs: Vec<i64> = backend.publishes.lock().unwrap().iter().map(|p| p.1).collect();
        assert_eq!(revs, vec![10_000, 10_001, 10_002]);
    }

    #[tokio::test]
    async fn live_bounds_allow_first_large_live_throttle_5s_and_defer_above_8mib() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let start = Instant::now();

        let first_1_5mib = sync_req("c-bounds", SyncStatus::Running, &"a".repeat(1_500_000));
        let second_1_5mib = sync_req("c-bounds", SyncStatus::Running, &"b".repeat(1_500_000));
        let third_1_5mib = sync_req("c-bounds", SyncStatus::Running, &"c".repeat(1_500_000));
        let huge_9mib = sync_req("c-bounds", SyncStatus::Running, &"d".repeat(9_000_000));
        let idle_9mib = sync_req("c-bounds", SyncStatus::Idle, &"d".repeat(9_000_000));

        assert_eq!(
            engine
                .enqueue_at("owner", first_1_5mib, backend.clone(), 1000, start)
                .await
                .unwrap(),
            EnqueueOutcome::Queued
        );
        assert_eq!(
            engine
                .enqueue_at(
                    "owner",
                    second_1_5mib,
                    backend.clone(),
                    2000,
                    start + Duration::from_secs(2)
                )
                .await
                .unwrap(),
            EnqueueOutcome::Deferred
        );
        assert_eq!(
            engine
                .enqueue_at(
                    "owner",
                    third_1_5mib,
                    backend.clone(),
                    7000,
                    start + Duration::from_secs(6)
                )
                .await
                .unwrap(),
            EnqueueOutcome::Queued
        );
        assert_eq!(
            engine
                .enqueue_at(
                    "owner",
                    huge_9mib,
                    backend.clone(),
                    13000,
                    start + Duration::from_secs(12)
                )
                .await
                .unwrap(),
            EnqueueOutcome::Deferred
        );
        assert_eq!(
            engine
                .enqueue_at(
                    "owner",
                    idle_9mib,
                    backend.clone(),
                    14000,
                    start + Duration::from_secs(13)
                )
                .await
                .unwrap(),
            EnqueueOutcome::Queued
        );
    }

    #[tokio::test]
    async fn flush_durable_commits_and_returns_true_while_publish_is_inflight() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let gate = backend.block_publish();

        engine
            .enqueue("owner", sync_req("c-flush", SyncStatus::Idle, "one"), backend.clone())
            .await
            .unwrap();
        backend.publish_started.notified().await;

        engine
            .enqueue("owner", sync_req("c-flush", SyncStatus::Idle, "two"), backend.clone())
            .await
            .unwrap();

        let durable = engine
            .flush_durable("owner", backend.clone(), Duration::from_secs(1))
            .await;
        assert!(durable);
        assert_eq!(backend.commits.lock().unwrap().len(), 2);

        gate.notify_waiters();
    }

    #[tokio::test]
    async fn retries_transient_failure_with_same_mutation_id_and_succeeds() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([
            SyncPublishOutcome::Retry {
                message: "offline".into(),
                retry_after_ms: 15,
            },
            SyncPublishOutcome::Published {
                rev: 42,
                sealed_through: 0,
                large: false,
            },
        ]));

        engine
            .enqueue("owner", sync_req("c-retry", SyncStatus::Idle, "hello"), backend.clone())
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.synced.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let publishes = backend.publishes.lock().unwrap();
        assert_eq!(publishes.len(), 2);
        assert_eq!(publishes[0].3, publishes[1].3);
        assert_eq!(publishes[0].4, 0);
        assert_eq!(publishes[1].4, 1);
        assert_eq!(backend.commits.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn conflict_stops_retries_emits_event_and_clears_on_record_loaded() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([
            SyncPublishOutcome::Conflict("stale rev".into()),
            SyncPublishOutcome::Published {
                rev: 12,
                sealed_through: 0,
                large: false,
            },
        ]));

        engine
            .enqueue("owner", sync_req("c-conf", SyncStatus::Idle, "a"), backend.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.conflicts.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(
            engine
                .enqueue("owner", sync_req("c-conf", SyncStatus::Idle, "b"), backend.clone())
                .await
                .unwrap(),
            EnqueueOutcome::Ignored
        );

        engine.record_loaded("owner", "c-conf", Some(11), Some(0));
        assert_eq!(
            engine
                .enqueue("owner", sync_req("c-conf", SyncStatus::Idle, "c"), backend.clone())
                .await
                .unwrap(),
            EnqueueOutcome::Queued
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.synced.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(backend.publishes.lock().unwrap().last().unwrap().2, 11);
    }

    #[tokio::test]
    async fn deleted_and_rejected_stop_retries_and_emit_events() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([
            SyncPublishOutcome::Deleted("gone".into()),
            SyncPublishOutcome::Rejected("too large".into()),
        ]));

        engine
            .enqueue("owner", sync_req("c-del", SyncStatus::Idle, "a"), backend.clone())
            .await
            .unwrap();
        engine
            .enqueue("owner", sync_req("c-rej", SyncStatus::Idle, "b"), backend.clone())
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.warnings.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(backend.deletions.lock().unwrap().as_slice(), ["c-del"]);
        assert!(backend
            .warnings
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.contains("deleted on another device")));
        assert!(backend
            .warnings
            .lock()
            .unwrap()
            .iter()
            .any(|w| w.contains("could not sync: too large")));
    }

    #[tokio::test]
    async fn delete_waits_for_inflight_publish_and_blocks_new_enqueues() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let gate = backend.block_publish();

        engine
            .enqueue("owner", sync_req("c-delwait", SyncStatus::Idle, "a"), backend.clone())
            .await
            .unwrap();
        backend.publish_started.notified().await;

        let engine_for_del = engine.clone();
        let mut wait_task =
            tokio::spawn(async move { engine_for_del.begin_delete_and_wait("owner", "c-delwait").await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut wait_task)
                .await
                .is_err(),
            "delete must wait for inflight publish"
        );
        assert_eq!(
            engine
                .enqueue("owner", sync_req("c-delwait", SyncStatus::Idle, "b"), backend.clone())
                .await
                .unwrap(),
            EnqueueOutcome::Ignored
        );

        gate.notify_waiters();
        let guard = wait_task.await.unwrap();
        guard.finish_deleted();
    }

    #[tokio::test]
    async fn reset_fences_inflight_worker_across_account_epoch() {
        let engine = CloudSyncEngine::new();
        let backend = Arc::new(ScriptedBackend::new([]));
        let gate = backend.block_publish();

        engine
            .enqueue("owner-a", sync_req("c-epoch", SyncStatus::Idle, "a"), backend.clone())
            .await
            .unwrap();
        backend.publish_started.notified().await;

        engine.reset();
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            backend.synced.lock().unwrap().is_empty(),
            "fenced old worker must not emit synced event into new epoch"
        );
        // Existing test json helper check keeps unused import warning away.
        let _ = json!({});
    }
}
