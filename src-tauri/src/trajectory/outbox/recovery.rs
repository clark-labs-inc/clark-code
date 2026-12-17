use std::path::Path;

use agent_core::{apply, AgentEvent, RunFailureKind, RunOutcome, RunStatus, Snapshot};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use super::{open, owner_key, sql_error, AppendRequest, RecoveredSnapshot, TrajectoryOutbox};
use crate::trajectory::{
    event_kind, normalize_snapshot_value, reserve_timestamps, Conversation, EventRecord,
};

pub(super) fn recover_sync(
    path: &Path,
    owner_scope: &str,
    conversation_id: &str,
    cloud: Option<(Snapshot, i64)>,
) -> Result<Option<RecoveredSnapshot>, String> {
    let mut conn = open(path)?;
    let owner = owner_key(owner_scope);
    let cached = conn
        .query_row(
            r#"SELECT metadata_json, base_snapshot_json, base_rev, checkpoint_seq, local_live,
                      created_at_ms, updated_at_ms, snapshot_pending, pending_mutation_id
               FROM journal_conversation WHERE owner_key = ?1 AND conversation_id = ?2"#,
            params![owner, conversation_id],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, bool>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;

    let (
        metadata,
        mut snapshot,
        mut checkpoint_seq,
        allow_recovery,
        owned_live,
        base_rev,
        created_at_ms,
        updated_at_ms,
        snapshot_pending,
        pending_mutation_id,
    ) = match (cloud, cached) {
        (Some((snapshot, _)), None) => {
            return Ok(Some(RecoveredSnapshot {
                snapshot,
                pending: false,
                metadata: None,
                needs_snapshot_publication: false,
                pending_mutation_id: None,
            }));
        }
        (
            Some((_, cloud_rev)),
            Some((
                metadata,
                bytes,
                cached_rev,
                checkpoint,
                local_live,
                created_at_ms,
                updated_at_ms,
                snapshot_pending,
                pending_mutation_id,
            )),
        ) if cloud_rev == cached_rev || snapshot_pending => {
            // A local checkpoint may be ahead of the last full cloud snapshot
            // while its individual trajectory events are already durable in
            // cloud. A pending full-snapshot mutation must also remain the read
            // model when the server revision advanced: its first PUT may have
            // committed before the response was lost. Replaying the same
            // mutation ID lets product cloud distinguish that idempotent ack
            // from a genuine cross-device conflict without discarding local
            // state first.
            let snapshot = serde_json::from_value(normalize_snapshot_value(
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            ))
            .map_err(|e| e.to_string())?;
            (
                metadata,
                snapshot,
                checkpoint,
                true,
                local_live,
                cached_rev,
                created_at_ms,
                updated_at_ms,
                snapshot_pending,
                pending_mutation_id,
            )
        }
        (Some((snapshot, cloud_rev)), Some((metadata, _, _, _, _, created_at_ms, _, _, _))) => {
            // Another device advanced the authority. Preserve this device's
            // batches for idempotent trajectory delivery, but never overlay the
            // divergent branch onto the newer cloud snapshot.
            let tx = conn.transaction().map_err(sql_error)?;
            let updated_at_ms = super::now_ms();
            tx.execute(
                r#"UPDATE trajectory_outbox SET replayable = 0
                   WHERE owner_key = ?1 AND conversation_id = ?2"#,
                params![owner, conversation_id],
            )
            .map_err(sql_error)?;
            tx.execute(
                r#"UPDATE journal_conversation
                   SET base_snapshot_json = ?3, base_rev = ?4, checkpoint_seq = 0,
                       local_live = 0, snapshot_pending = 0, pending_mutation_id = NULL,
                       updated_at_ms = ?5
                   WHERE owner_key = ?1 AND conversation_id = ?2"#,
                params![
                    owner,
                    conversation_id,
                    serde_json::to_vec(&snapshot).map_err(|e| e.to_string())?,
                    cloud_rev,
                    updated_at_ms
                ],
            )
            .map_err(sql_error)?;
            tx.commit().map_err(sql_error)?;
            (
                metadata,
                snapshot,
                0,
                false,
                false,
                cloud_rev,
                created_at_ms,
                updated_at_ms,
                false,
                None,
            )
        }
        (
            None,
            Some((
                metadata,
                bytes,
                base_rev,
                checkpoint,
                local_live,
                created_at_ms,
                updated_at_ms,
                snapshot_pending,
                pending_mutation_id,
            )),
        ) => (
            metadata,
            serde_json::from_value(normalize_snapshot_value(
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            ))
            .map_err(|e| e.to_string())?,
            checkpoint,
            true,
            local_live,
            base_rev,
            created_at_ms,
            updated_at_ms,
            snapshot_pending,
            pending_mutation_id,
        ),
        (None, None) => return Ok(None),
    };

    let mut query = conn
        .prepare(
            r#"SELECT local_seq, request_json FROM trajectory_outbox
               WHERE owner_key = ?1 AND conversation_id = ?2
                 AND replayable = 1 AND local_seq > ?3
               ORDER BY local_seq ASC"#,
        )
        .map_err(sql_error)?;
    let rows = query
        .query_map(params![owner, conversation_id, checkpoint_seq], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(sql_error)?;
    let mut replayed = false;
    for row in rows {
        let (local_seq, bytes) = row.map_err(sql_error)?;
        let request: AppendRequest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let mut applied_any = false;
        for record in request.events {
            if record.event_kind.starts_with("trace.") {
                continue;
            }
            let event: AgentEvent = serde_json::from_value(record.payload["event"].clone())
                .map_err(|e| format!("decode journal event: {e}"))?;
            apply(&mut snapshot, &event);
            applied_any = true;
        }
        checkpoint_seq = checkpoint_seq.max(local_seq);
        if applied_any {
            replayed = true;
        }
    }
    drop(query);

    let mut needs_snapshot_publication = replayed || snapshot_pending;
    if allow_recovery && (owned_live || replayed) {
        let events = interrupt_live_runs(
            &mut snapshot,
            "desktop_restart",
            "Clark Code restarted before this run finished. You can continue from the saved history.",
        );
        if !events.is_empty() {
            needs_snapshot_publication = true;
            let conversation: Conversation =
                serde_json::from_slice(&metadata).map_err(|e| e.to_string())?;
            let first_timestamp = reserve_timestamps(events.len());
            let records = events
                .into_iter()
                .enumerate()
                .map(|(offset, event)| {
                    let event_value = serde_json::to_value(event).map_err(|e| e.to_string())?;
                    Ok(EventRecord {
                        event_id: uuid::Uuid::new_v4(),
                        run_id: event_value
                            .get("run")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string),
                        event_kind: event_kind(&event_value),
                        recorded_at_unix_ms: first_timestamp + offset as i64,
                        payload: json!({"schemaVersion": 1, "sessionId": conversation_id,
                            "appVersion": env!("CARGO_PKG_VERSION"),
                            "buildGitSha": crate::trajectory::build_git_sha(),
                            "buildGitDirty": crate::trajectory::build_git_dirty(),
                            "platform": std::env::consts::OS,
                            "arch": std::env::consts::ARCH,
                            "event": event_value}),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let outbox = TrajectoryOutbox::new(path.to_path_buf(), owner_scope, conversation_id);
            checkpoint_seq = outbox
                .enqueue_sync(
                    AppendRequest {
                        conversation,
                        events: records,
                    },
                    true,
                )?
                .local_seq;
            conn.execute(
                r#"UPDATE journal_conversation SET local_live = 0
                   WHERE owner_key = ?1 AND conversation_id = ?2"#,
                params![owner, conversation_id],
            )
            .map_err(sql_error)?;
        }
    }
    snapshot.history_checkpoint = Some(checkpoint_seq);
    let pending = conn
        .query_row(
            r#"SELECT EXISTS(SELECT 1 FROM trajectory_outbox
               WHERE owner_key = ?1 AND conversation_id = ?2 AND acknowledged = 0)"#,
            params![owner, conversation_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql_error)?;
    Ok(Some(RecoveredSnapshot {
        snapshot,
        pending,
        metadata: Some(recovered_metadata(
            &metadata,
            conversation_id,
            base_rev,
            created_at_ms,
            updated_at_ms,
        )?),
        needs_snapshot_publication,
        pending_mutation_id,
    }))
}

fn recovered_metadata(
    bytes: &[u8],
    conversation_id: &str,
    base_rev: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
) -> Result<Value, String> {
    let mut metadata: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let object = metadata
        .as_object_mut()
        .ok_or("decode cached conversation metadata: expected object")?;
    object.insert("id".into(), Value::String(conversation_id.into()));
    object.insert("rev".into(), Value::from(base_rev));
    object.insert("createdAt".into(), Value::from(created_at_ms));
    object.insert("updatedAt".into(), Value::from(updated_at_ms));
    Ok(metadata)
}

/// Turn any active run into durable terminal events.
///
/// Restart recovery and an explicit host-side close use the same transition so
/// neither can leave another device rendering a run as still working. A
/// standing goal remains active: process lifetime is not evidence that the
/// objective is blocked, and reopening can safely continue from the typed
/// transcript plus current workspace state.
pub(crate) fn interrupt_live_runs(
    snapshot: &mut Snapshot,
    stop_reason: &str,
    error: &str,
) -> Vec<AgentEvent> {
    let interrupted_runs = snapshot
        .runs
        .iter()
        .filter(|(_, run)| {
            matches!(
                run.status,
                RunStatus::Queued | RunStatus::Running | RunStatus::AwaitingInput
            )
        })
        .map(|(run, _)| run.clone())
        .collect::<Vec<_>>();
    interrupt_runs(snapshot, &interrupted_runs, stop_reason, error)
}

/// Turn one still-active run into a terminal interruption without disturbing
/// another overlapping run in the same session.
pub(crate) fn interrupt_run(
    snapshot: &mut Snapshot,
    run: &agent_core::RunId,
    stop_reason: &str,
    error: &str,
) -> Vec<AgentEvent> {
    let interrupted_runs = snapshot
        .runs
        .get(run)
        .filter(|run| {
            matches!(
                run.status,
                RunStatus::Queued | RunStatus::Running | RunStatus::AwaitingInput
            )
        })
        .map(|_| vec![run.clone()])
        .unwrap_or_default();
    interrupt_runs(snapshot, &interrupted_runs, stop_reason, error)
}

fn interrupt_runs(
    snapshot: &mut Snapshot,
    interrupted_runs: &[agent_core::RunId],
    stop_reason: &str,
    error: &str,
) -> Vec<AgentEvent> {
    let mut events = interrupted_runs
        .iter()
        .cloned()
        .map(|run| AgentEvent::RunFinished {
            run: run.clone(),
            outcome: RunOutcome {
                status: RunStatus::Failed,
                stop_reason: Some(stop_reason.into()),
                error: Some(error.into()),
                failure_kind: Some(RunFailureKind::RuntimeInterrupted),
                usage: None,
                execution: None,
            },
        })
        .collect::<Vec<_>>();
    for item in snapshot.timeline.clone() {
        let agent_core::TimelineItem::ProviderIncident { run, id } = item else {
            continue;
        };
        if !interrupted_runs.contains(&run) {
            continue;
        }
        let Some(incident) = snapshot.provider_incidents.get(&id) else {
            continue;
        };
        if !matches!(
            incident.status,
            agent_core::ProviderIncidentStatus::Observed
                | agent_core::ProviderIncidentStatus::Retrying
        ) {
            continue;
        }
        let mut interrupted = incident.clone();
        interrupted.status = agent_core::ProviderIncidentStatus::Interrupted;
        // Do not fabricate a completion time from the later reopen boundary.
        interrupted.completed_at_ms = None;
        events.push(AgentEvent::ProviderIncidentUpdated {
            run,
            incident: interrupted,
        });
    }
    for event in &events {
        apply(snapshot, event);
    }
    events
}
