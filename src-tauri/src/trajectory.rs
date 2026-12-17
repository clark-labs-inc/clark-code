use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_core::{AgentEvent, EventDurability};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

use crate::state::AppState;

// Clark's cloud trajectory endpoint accepts at most 1,000 events per append.
// Keep a conservative JSON ceiling below the host's request-body limit too:
// individual durable batches remain intact, but the network no longer pays
// one request/transaction for every tiny streaming projection batch.
const MAX_CLOUD_APPEND_EVENTS: usize = 1_000;
const MAX_CLOUD_APPEND_JSON_BYTES: usize = 1_000_000;

mod cloud_boundary;
mod cloud_compaction;
mod outbox;
use cloud_boundary::{ProductTrajectoryCloudBoundary, TrajectoryCloudBoundary};
pub(crate) use outbox::PublicationSnapshot;
pub(crate) use outbox::{
    acknowledge_snapshot_publication, commit_pending_snapshot, delete_conversation,
    interrupt_live_runs, interrupt_run, mark_staged_artifact_uploaded, merge_local_summaries,
    migrate_legacy_database, publication_snapshot, quarantine_snapshot_branch, recover_snapshot,
    set_archived, stage_artifact, staged_artifact,
};

const BUILD_GIT_SHA: &str = env!("CLARK_BUILD_GIT_SHA");
const BUILD_GIT_DIRTY: &str = env!("CLARK_BUILD_GIT_DIRTY");
const AUTH_REFRESH_WAIT: Duration = Duration::from_secs(60);
const CLOUD_AUTH_EXPIRED_PREFIX: &str = "cloud_auth_expired:";

pub(crate) fn build_git_sha() -> &'static str {
    BUILD_GIT_SHA
}

pub(crate) fn build_git_dirty() -> bool {
    BUILD_GIT_DIRTY == "true"
}

pub(crate) fn outbox_path(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|path| path.join("cloud-history-outbox.sqlite3"))
        .map_err(|error| format!("resolve cloud history outbox: {error}"))
}

/// Normalize snapshots written by the pre-checklist planning schema before
/// they cross a native deserialization boundary. Cloud history is durable
/// across desktop releases, so this must live here as well as in the WebView:
/// native recovery can inspect a cloud snapshot before TypeScript sees it.
///
/// The old wire form used a top-level `plan` and timeline items tagged
/// `{"item":"plan"}`. Current snapshots use `execution_checklist` for both.
/// Unknown legacy phase statuses are intentionally coerced to `pending`; an
/// old label must never make an otherwise readable conversation unopenable.
pub(crate) fn normalize_snapshot_value(snapshot: Value) -> Value {
    agent_core::normalize_snapshot_value(snapshot)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudTrajectoryConfig {
    pub title: String,
    pub provider: String,
    pub project: Option<String>,
    pub repository_fingerprint: Option<String>,
    pub remote_host: Option<String>,
    pub mode: Option<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Clone)]
pub struct CloudTrajectoryClient {
    conversation_id: String,
    owner_scope: String,
    config: CloudTrajectoryConfig,
    /// Atomic native account state, read per attempt so refresh reaches every
    /// request without mixing a bearer and account from different generations.
    state: AppState,
    cloud: Arc<dyn TrajectoryCloudBoundary>,
    outbox: outbox::TrajectoryOutbox,
    flush_lock: Arc<Mutex<()>>,
    flush_scheduled: Arc<AtomicBool>,
    flush_retry_scheduled: Arc<AtomicBool>,
    flush_retry_attempt: Arc<AtomicUsize>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Conversation {
    title: String,
    provider: String,
    project: Option<String>,
    repository_fingerprint: Option<String>,
    remote_host: Option<String>,
    mode: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EventRecord {
    event_id: uuid::Uuid,
    run_id: Option<String>,
    event_kind: String,
    recorded_at_unix_ms: i64,
    payload: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AppendRequest {
    conversation: Conversation,
    events: Vec<EventRecord>,
}

struct PendingDelivery {
    request: AppendRequest,
    batch_ids: Vec<String>,
    approximate_json_bytes: usize,
}

impl CloudTrajectoryClient {
    pub fn new(
        conversation_id: String,
        config: CloudTrajectoryConfig,
        owner_scope: String,
        state: AppState,
        app: AppHandle,
        outbox_path: std::path::PathBuf,
    ) -> Result<Self, String> {
        let cloud = Arc::new(ProductTrajectoryCloudBoundary::new(app, state.clone()));
        Ok(Self::with_cloud_boundary(
            conversation_id,
            config,
            owner_scope,
            state,
            cloud,
            outbox_path,
        ))
    }

    fn with_cloud_boundary(
        conversation_id: String,
        config: CloudTrajectoryConfig,
        owner_scope: String,
        state: AppState,
        cloud: Arc<dyn TrajectoryCloudBoundary>,
        outbox_path: std::path::PathBuf,
    ) -> Self {
        let outbox = outbox::TrajectoryOutbox::new(outbox_path, &owner_scope, &conversation_id);
        Self {
            conversation_id,
            owner_scope,
            config,
            state,
            cloud,
            outbox,
            flush_lock: Arc::new(Mutex::new(())),
            flush_scheduled: Arc::new(AtomicBool::new(false)),
            flush_retry_scheduled: Arc::new(AtomicBool::new(false)),
            flush_retry_attempt: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub async fn initialize(
        &self,
        base: &agent_core::Snapshot,
        base_rev: i64,
    ) -> Result<(), String> {
        self.outbox.initialize(&self.config, base, base_rev).await?;
        // A prior process may have exited after SQLite commit but before cloud
        // acknowledgement. Stable event IDs make this replay harmless.
        self.trigger_flush();
        Ok(())
    }

    /// Durably enqueue events, then trigger a single-flight background cloud
    /// flush. The render path waits only for SQLite, never for network backoff.
    pub async fn append(&self, events: &[AgentEvent]) -> Result<i64, String> {
        let persistable: Vec<&AgentEvent> = events
            .iter()
            .filter(|event| event.durability() != EventDurability::Ephemeral)
            .collect();
        if persistable.is_empty() {
            return Ok(0);
        }
        let replayable = persistable
            .iter()
            .any(|event| event.durability() == EventDurability::Durable);
        let first_timestamp = reserve_timestamps(persistable.len());
        let records = persistable
            .iter()
            .enumerate()
            .map(|(offset, event)| {
                let mut event_value = serde_json::to_value(event)
                    .map_err(|error| format!("serialize trajectory event: {error}"))?;
                let event_kind = event_kind(&event_value);
                cloud_compaction::compact_event(&event_kind, &mut event_value);
                let run_id = event_value
                    .get("run")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Ok(EventRecord {
                    event_id: uuid::Uuid::new_v4(),
                    run_id,
                    event_kind,
                    recorded_at_unix_ms: first_timestamp + offset as i64,
                    payload: json!({
                        "schemaVersion": 1,
                        "sessionId": self.conversation_id,
                        "appVersion": env!("CARGO_PKG_VERSION"),
                        "buildGitSha": build_git_sha(),
                        "buildGitDirty": build_git_dirty(),
                        "platform": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "metadata": self.config.metadata.clone(),
                        "event": event_value,
                    }),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let conversation = Conversation {
            title: self.config.title.clone(),
            provider: self.config.provider.clone(),
            project: self.config.project.clone(),
            repository_fingerprint: self.config.repository_fingerprint.clone(),
            remote_host: self.config.remote_host.clone(),
            mode: self.config.mode.clone(),
        };
        let mut last_local_seq = 0;
        for chunk in records.chunks(MAX_CLOUD_APPEND_EVENTS) {
            let request = AppendRequest {
                conversation: conversation.clone(),
                events: chunk.to_vec(),
            };
            let batch = self.outbox.enqueue(&request, replayable).await?;
            last_local_seq = batch.local_seq;
        }
        self.trigger_flush();
        Ok(last_local_seq)
    }

    pub(crate) fn flush_pending_in_background(&self) {
        self.trigger_flush();
    }

    fn trigger_flush(&self) {
        if self.flush_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            let _single_flight = client.flush_lock.lock().await;
            let result = client.flush_pending().await;
            client.flush_scheduled.store(false, Ordering::SeqCst);
            if let Err(error) = result {
                tracing::warn!(%error, "cloud trajectory flush deferred");
                if error.starts_with("cloud_deleted:") {
                    client
                        .cloud
                        .emit_conversation_deleted(&client.conversation_id);
                } else if should_emit_cloud_sync_warning(&error) {
                    client.cloud.emit_sync_warning(
                        "Clark Code saved this run locally and will sync it when the cloud is reachable.",
                    );
                }
                if !error.starts_with("cloud_account_changed:")
                    && !error.starts_with("cloud_deleted:")
                {
                    client.schedule_flush_retry();
                }
            } else if client
                .outbox
                .pending()
                .await
                .is_ok_and(|pending| !pending.is_empty())
            {
                client.flush_retry_attempt.store(0, Ordering::SeqCst);
                client.trigger_flush();
            } else {
                client.flush_retry_attempt.store(0, Ordering::SeqCst);
            }
        });
    }

    /// A durable batch must eventually retry even when no later provider event
    /// arrives. Otherwise a recovered terminal snapshot can wait forever at the
    /// full-snapshot durability barrier after a temporary network outage.
    fn schedule_flush_retry(&self) {
        if self.flush_retry_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let attempt = self.flush_retry_attempt.fetch_add(1, Ordering::SeqCst);
        let delay = Duration::from_secs((2_u64.saturating_pow(attempt.min(4) as u32)).min(30));
        let client = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            client.flush_retry_scheduled.store(false, Ordering::SeqCst);
            if client
                .outbox
                .pending()
                .await
                .is_ok_and(|pending| !pending.is_empty())
            {
                client.trigger_flush();
            }
        });
    }

    async fn flush_pending(&self) -> Result<(), String> {
        let plan = plan_pending_flush(self.outbox.pending().await?)?;
        if !plan.empty_batch_ids.is_empty() {
            self.outbox.acknowledge_many(&plan.empty_batch_ids).await?;
        }
        for delivery in plan.deliveries {
            self.deliver(&delivery.request).await?;
            if !delivery.batch_ids.is_empty() {
                self.outbox.acknowledge_many(&delivery.batch_ids).await?;
            }
        }
        Ok(())
    }

    async fn deliver(&self, request: &AppendRequest) -> Result<(), String> {
        // Transient transport failures use only the short prefix of this
        // schedule. A 401 instead asks the frontend to refresh, then waits for
        // the native account generation to rotate before re-reading the token.
        let mut last_error = String::new();
        let mut auth_retry = false;
        for (attempt, delay) in [0_u64, 250, 1_000, 2_000, 3_000, 4_000]
            .into_iter()
            .enumerate()
        {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let account_generation = self.state.runtime_registry.cloud_account_generation();
            let current_account = self
                .state
                .runtime_registry
                .cloud_account()
                .await
                .filter(|account| account.account.as_str() == self.owner_scope)
                .ok_or_else(|| {
                    "cloud_account_changed: Clark Code signed out or changed accounts before this pending run could sync"
                        .to_string()
                })?;
            drop(current_account);
            match self.cloud.append(&self.conversation_id, request).await? {
                crate::commands::ProductCloudOutcome::Ok(_) => return Ok(()),
                crate::commands::ProductCloudOutcome::Unauthorized(error) => {
                    last_error = format!("{CLOUD_AUTH_EXPIRED_PREFIX} {error}");
                    if auth_retry {
                        return Err(last_error);
                    }
                    auth_retry = true;
                    self.cloud.emit_auth_expired();
                    if !self
                        .state
                        .runtime_registry
                        .wait_for_cloud_account_generation_change(
                            account_generation,
                            AUTH_REFRESH_WAIT,
                        )
                        .await
                    {
                        return Err(last_error);
                    }
                }
                crate::commands::ProductCloudOutcome::NotFound(_) => {
                    return Err(
                        "cloud_deleted: this conversation was deleted on another device".into(),
                    );
                }
                crate::commands::ProductCloudOutcome::Conflict(error)
                | crate::commands::ProductCloudOutcome::Rejected(error) => return Err(error),
                crate::commands::ProductCloudOutcome::Unavailable(error) => {
                    last_error = error;
                }
            }
            if !auth_retry && attempt == 2 {
                break;
            }
        }
        Err(last_error)
    }
}

struct PendingFlushPlan {
    empty_batch_ids: Vec<String>,
    deliveries: Vec<PendingDelivery>,
}

fn split_batch_if_oversized(
    batch: outbox::PendingBatch,
) -> Result<Vec<(AppendRequest, Option<String>, usize)>, String> {
    let total_bytes = serde_json::to_vec(&batch.request)
        .map_err(|error| format!("serialize pending trajectory batch: {error}"))?
        .len();
    if batch.request.events.len() <= MAX_CLOUD_APPEND_EVENTS
        && total_bytes <= MAX_CLOUD_APPEND_JSON_BYTES
    {
        return Ok(vec![(batch.request, Some(batch.batch_id), total_bytes)]);
    }

    let conversation_overhead = serde_json::to_vec(&AppendRequest {
        conversation: batch.request.conversation.clone(),
        events: Vec::new(),
    })
    .map_err(|error| format!("serialize pending trajectory conversation: {error}"))?
    .len();

    let mut chunks = Vec::new();
    let mut current_events = Vec::new();
    let mut current_bytes = conversation_overhead;
    for record in batch.request.events {
        let record_bytes = serde_json::to_vec(&record)
            .map_err(|error| format!("serialize pending trajectory event: {error}"))?
            .len()
            + 2;
        let would_exceed = !current_events.is_empty()
            && (current_events.len() >= MAX_CLOUD_APPEND_EVENTS
                || current_bytes.saturating_add(record_bytes) > MAX_CLOUD_APPEND_JSON_BYTES);
        if would_exceed {
            chunks.push((
                AppendRequest {
                    conversation: batch.request.conversation.clone(),
                    events: std::mem::take(&mut current_events),
                },
                None,
                current_bytes,
            ));
            current_bytes = conversation_overhead;
        }
        current_bytes = current_bytes.saturating_add(record_bytes);
        current_events.push(record);
    }
    if !current_events.is_empty() {
        chunks.push((
            AppendRequest {
                conversation: batch.request.conversation,
                events: current_events,
            },
            Some(batch.batch_id),
            current_bytes,
        ));
    }
    Ok(chunks)
}

fn plan_pending_flush(batches: Vec<outbox::PendingBatch>) -> Result<PendingFlushPlan, String> {
    let mut empty_batch_ids = Vec::new();
    let mut deliveries = Vec::new();
    let mut current: Option<PendingDelivery> = None;

    for batch in batches {
        if batch.request.events.is_empty() {
            empty_batch_ids.push(batch.batch_id);
            continue;
        }
        for (request, maybe_batch_id, batch_bytes) in split_batch_if_oversized(batch)? {
            let should_flush = current.as_ref().is_some_and(|delivery| {
                delivery.request.conversation != request.conversation
                    || delivery.request.events.len() + request.events.len()
                        > MAX_CLOUD_APPEND_EVENTS
                    || delivery.approximate_json_bytes.saturating_add(batch_bytes)
                        > MAX_CLOUD_APPEND_JSON_BYTES
            });
            if should_flush {
                deliveries.push(current.take().expect("checked current delivery"));
            }

            match &mut current {
                Some(delivery) => {
                    delivery.request.events.extend(request.events);
                    if let Some(batch_id) = maybe_batch_id {
                        delivery.batch_ids.push(batch_id);
                    }
                    delivery.approximate_json_bytes =
                        delivery.approximate_json_bytes.saturating_add(batch_bytes);
                }
                None => {
                    current = Some(PendingDelivery {
                        request,
                        batch_ids: maybe_batch_id.into_iter().collect(),
                        approximate_json_bytes: batch_bytes,
                    });
                }
            }
        }
    }

    if let Some(delivery) = current {
        deliveries.push(delivery);
    }
    Ok(PendingFlushPlan {
        empty_batch_ids,
        deliveries,
    })
}

#[cfg(test)]
fn coalesce_pending_batches(
    batches: Vec<outbox::PendingBatch>,
) -> Result<Vec<PendingDelivery>, String> {
    Ok(plan_pending_flush(batches)?.deliveries)
}

static LAST_EVENT_TIMESTAMP_MS: AtomicI64 = AtomicI64::new(0);

fn reserve_timestamps(count: usize) -> i64 {
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let width = i64::try_from(count.max(1)).unwrap_or(i64::MAX);
    loop {
        let last = LAST_EVENT_TIMESTAMP_MS.load(Ordering::Relaxed);
        let first = wall.max(last.saturating_add(1));
        let next = first.saturating_add(width.saturating_sub(1));
        if LAST_EVENT_TIMESTAMP_MS
            .compare_exchange(last, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            return first;
        }
    }
}

fn event_kind(event: &Value) -> String {
    let outer = event
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if outer != "trace" {
        return outer.to_string();
    }
    let source = event
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("provider");
    let inner = event
        .pointer("/payload/type")
        .and_then(Value::as_str)
        .unwrap_or("event");
    format!("trace.{source}.{inner}")
}

fn should_emit_cloud_sync_warning(error: &str) -> bool {
    !error.starts_with(CLOUD_AUTH_EXPIRED_PREFIX) && !error.starts_with("cloud_account_changed:")
}

#[cfg(test)]
mod auth_refresh_e2e;

#[cfg(test)]
mod tests {
    use super::{
        build_git_dirty, build_git_sha, coalesce_pending_batches, event_kind,
        normalize_snapshot_value, plan_pending_flush, should_emit_cloud_sync_warning,
        AppendRequest, Conversation, EventRecord,
    };
    use crate::trajectory::outbox::PendingBatch;
    use serde_json::json;

    fn pending_batch(id: usize, event_count: usize, payload_bytes: usize) -> PendingBatch {
        let conversation = Conversation {
            title: "Coalescing fixture".into(),
            provider: "local".into(),
            project: None,
            repository_fingerprint: None,
            remote_host: None,
            mode: None,
        };
        let events = (0..event_count)
            .map(|offset| EventRecord {
                event_id: uuid::Uuid::new_v4(),
                run_id: Some("run-coalesce".into()),
                event_kind: "message_chunk".into(),
                recorded_at_unix_ms: i64::try_from(id * 1_000 + offset).unwrap(),
                payload: json!({"padding": "x".repeat(payload_bytes)}),
            })
            .collect();
        PendingBatch {
            local_seq: i64::try_from(id).unwrap(),
            batch_id: format!("batch-{id}"),
            request: AppendRequest {
                conversation,
                events,
            },
        }
    }

    #[test]
    fn trace_kind_preserves_provider_event_type() {
        assert_eq!(
            event_kind(&json!({
                "event": "trace",
                "source": "agent_loop",
                "payload": {"type": "context_transform_applied"}
            })),
            "trace.agent_loop.context_transform_applied"
        );
    }

    #[test]
    fn build_provenance_is_always_available_to_trajectory_envelopes() {
        let revision = build_git_sha();
        assert!(
            revision == "unknown"
                || (revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()))
        );
        assert_eq!(build_git_dirty(), env!("CLARK_BUILD_GIT_DIRTY") == "true");
    }

    #[test]
    fn auth_refresh_does_not_masquerade_as_a_cloud_outage() {
        assert!(!should_emit_cloud_sync_warning(
            "cloud_auth_expired: request returned 401"
        ));
        assert!(!should_emit_cloud_sync_warning(
            "cloud_account_changed: signed out"
        ));
        assert!(should_emit_cloud_sync_warning(
            "Clark cloud transport failed: connection reset"
        ));
    }

    #[test]
    fn legacy_plan_snapshot_is_normalized_before_deserialization() {
        let normalized = normalize_snapshot_value(json!({
            "runs": {},
            "timeline": [{
                "item": "plan",
                "run": "run-1",
                "plan": {"phases": [
                    {"title": "Inspect", "status": "done", "priority": "high"},
                    {"title": "Implement", "status": "in-progress"}
                ]}
            }],
            "plan": {"phases": [{"title": "Inspect", "status": "completed"}]},
            "tool_calls": {},
            "artifacts": []
        }));

        assert_eq!(normalized["timeline"][0]["item"], "execution_checklist");
        assert_eq!(
            normalized["timeline"][0]["checklist"]["steps"][0]["status"],
            "completed"
        );
        assert_eq!(
            normalized["timeline"][0]["checklist"]["steps"][1]["status"],
            "in_progress"
        );
        assert!(normalized.get("plan").is_none());
        assert!(serde_json::from_value::<agent_core::Snapshot>(normalized).is_ok());
    }

    #[test]
    fn legacy_plan_without_phases_does_not_block_session_open() {
        let normalized = normalize_snapshot_value(json!({
            "runs": {},
            "timeline": [{"item": "plan"}],
            "plan": {},
            "tool_calls": {},
            "artifacts": []
        }));

        assert_eq!(normalized["timeline"][0]["checklist"]["steps"], json!([]));
        assert!(serde_json::from_value::<agent_core::Snapshot>(normalized).is_ok());
    }

    #[test]
    fn tiny_durable_batches_share_one_bounded_cloud_append() {
        let batches = (0..250).map(|id| pending_batch(id, 4, 8)).collect();
        let deliveries = coalesce_pending_batches(batches).unwrap();

        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].request.events.len(), 1_000);
        assert_eq!(deliveries[0].batch_ids.len(), 250);
    }

    #[test]
    fn cloud_appends_split_at_event_and_body_contracts() {
        let event_bounded = coalesce_pending_batches(vec![
            pending_batch(1, 600, 1),
            pending_batch(2, 400, 1),
            pending_batch(3, 1, 1),
        ])
        .unwrap();
        assert_eq!(
            event_bounded
                .iter()
                .map(|delivery| delivery.request.events.len())
                .collect::<Vec<_>>(),
            vec![1_000, 1]
        );

        let byte_bounded = coalesce_pending_batches(vec![
            pending_batch(4, 1, 600_000),
            pending_batch(5, 1, 600_000),
        ])
        .unwrap();
        assert_eq!(byte_bounded.len(), 2);
    }

    #[test]
    fn oversized_legacy_batch_splits_across_deliveries_and_acks_only_last() {
        let plan = plan_pending_flush(vec![
            pending_batch(1, 0, 1),
            pending_batch(2, 2_500, 8),
        ])
        .unwrap();

        assert_eq!(plan.empty_batch_ids, vec!["batch-1"]);
        assert_eq!(
            plan.deliveries
                .iter()
                .map(|delivery| delivery.request.events.len())
                .collect::<Vec<_>>(),
            vec![1_000, 1_000, 500]
        );
        assert!(plan.deliveries[0].batch_ids.is_empty());
        assert!(plan.deliveries[1].batch_ids.is_empty());
        assert_eq!(plan.deliveries[2].batch_ids, vec!["batch-2"]);
    }

    struct CountingCloudBoundary {
        appends: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl super::TrajectoryCloudBoundary for CountingCloudBoundary {
        async fn append(
            &self,
            _conversation_id: &str,
            _request: &AppendRequest,
        ) -> Result<crate::commands::ProductCloudOutcome, String> {
            self.appends
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::commands::ProductCloudOutcome::Unavailable(
                "offline in test".into(),
            ))
        }
        fn emit_auth_expired(&self) {}
        fn emit_sync_warning(&self, _message: &str) {}
        fn emit_conversation_deleted(&self, _conversation_id: &str) {}
    }

    fn test_client(
        path: std::path::PathBuf,
    ) -> (
        super::CloudTrajectoryClient,
        std::sync::Arc<CountingCloudBoundary>,
    ) {
        let boundary = std::sync::Arc::new(CountingCloudBoundary {
            appends: std::sync::atomic::AtomicUsize::new(0),
        });
        let client = super::CloudTrajectoryClient::with_cloud_boundary(
            "conv-durability".into(),
            super::CloudTrajectoryConfig {
                title: "Durability".into(),
                provider: "local".into(),
                project: None,
                repository_fingerprint: None,
                remote_host: None,
                mode: None,
                metadata: json!({}),
            },
            "owner".into(),
            crate::state::AppState::new(),
            boundary.clone(),
            path,
        );
        (client, boundary)
    }

    #[tokio::test]
    async fn ephemeral_tool_deltas_and_fanout_do_not_write_to_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.sqlite3");
        let (client, boundary) = test_client(path);
        client
            .initialize(&agent_core::Snapshot::new(), 0)
            .await
            .unwrap();

        let seq = client
            .append(&[
                agent_core::AgentEvent::ToolCallUpdate {
                    run: agent_core::RunId::new("run-1"),
                    id: agent_core::ToolCallId::new("call-1"),
                    patch: agent_core::ToolCallPatch {
                        status: Some(agent_core::ToolStatus::InProgress),
                        append_content: vec![agent_core::ContentBlock::text("line 1\r\n")],
                        ..Default::default()
                    },
                },
                agent_core::AgentEvent::ToolCallUpdate {
                    run: agent_core::RunId::new("run-1"),
                    id: agent_core::ToolCallId::new("call-1"),
                    patch: agent_core::ToolCallPatch {
                        append_input: "{\"k\":1}".into(),
                        ..Default::default()
                    },
                },
                agent_core::AgentEvent::FanOut {
                    run: agent_core::RunId::new("run-1"),
                    parent: agent_core::ToolCallId::new("map-1"),
                    agent: agent_core::FanOutAgent {
                        id: "child-1".into(),
                        label: "worker".into(),
                        status: agent_core::FanOutStatus::Running,
                        objective: None,
                        activity: None,
                        result: None,
                        attempt: None,
                        started_at_ms: None,
                        updated_at_ms: None,
                    },
                },
            ])
            .await
            .unwrap();

        assert_eq!(seq, 0);
        assert!(client.outbox.pending().await.unwrap().is_empty());
        assert_eq!(boundary.appends.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pure_trace_batch_is_marked_non_replayable_at_enqueue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.sqlite3");
        let (client, _) = test_client(path.clone());
        client
            .initialize(&agent_core::Snapshot::new(), 0)
            .await
            .unwrap();

        let seq = client
            .append(&[agent_core::AgentEvent::Trace {
                run: Some(agent_core::RunId::new("run-1")),
                source: "agent_loop".into(),
                payload: json!({"type": "note"}),
            }])
            .await
            .unwrap();
        assert!(seq > 0);
        let conn = crate::trajectory::outbox::open_for_test(&path);
        let replayable: bool = conn
            .query_row(
                "SELECT replayable FROM trajectory_outbox WHERE local_seq = ?1",
                rusqlite::params![seq],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!replayable);
    }

    #[tokio::test]
    async fn durable_terminal_tool_update_still_writes_replayable_outbox_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.sqlite3");
        let (client, _) = test_client(path.clone());
        client
            .initialize(&agent_core::Snapshot::new(), 0)
            .await
            .unwrap();

        let seq = client
            .append(&[agent_core::AgentEvent::ToolCallUpdate {
                run: agent_core::RunId::new("run-1"),
                id: agent_core::ToolCallId::new("call-1"),
                patch: agent_core::ToolCallPatch {
                    status: Some(agent_core::ToolStatus::Completed),
                    replace_content: Some(vec![agent_core::ContentBlock::text("done")]),
                    ..Default::default()
                },
            }])
            .await
            .unwrap();
        assert!(seq > 0);
        let conn = crate::trajectory::outbox::open_for_test(&path);
        let replayable: bool = conn
            .query_row(
                "SELECT replayable FROM trajectory_outbox WHERE local_seq = ?1",
                rusqlite::params![seq],
                |row| row.get(0),
            )
            .unwrap();
        assert!(replayable);
    }
}
