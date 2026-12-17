use super::cloud_authority::current_account_access;
use super::*;
use serde::Deserialize;
use tauri::Emitter;

pub(crate) enum ProductCloudOutcome {
    Ok(Value),
    Unauthorized(String),
    NotFound(String),
    Conflict(String),
    Unavailable(String),
    Rejected(String),
}

struct ConversationListSource {
    rows: Vec<Value>,
    cloud_available: bool,
    auth_expired: bool,
}

fn conversation_list_source(cloud: ProductCloudOutcome) -> Result<ConversationListSource, String> {
    match cloud {
        ProductCloudOutcome::Ok(Value::Array(rows)) => Ok(ConversationListSource {
            rows,
            cloud_available: true,
            auth_expired: false,
        }),
        ProductCloudOutcome::Ok(_) => Err("product cloud conversation list is not an array".into()),
        ProductCloudOutcome::Unavailable(_) => Ok(ConversationListSource {
            rows: Vec::new(),
            cloud_available: false,
            auth_expired: false,
        }),
        ProductCloudOutcome::Unauthorized(_) => Ok(ConversationListSource {
            rows: Vec::new(),
            cloud_available: false,
            auth_expired: true,
        }),
        ProductCloudOutcome::NotFound(error)
        | ProductCloudOutcome::Conflict(error)
        | ProductCloudOutcome::Rejected(error) => Err(error),
    }
}

pub(crate) async fn product_cloud_request(
    operation: &str,
    payload: Value,
    app: &AppHandle,
    state: &AppState,
) -> Result<ProductCloudOutcome, String> {
    let response = super::product::dispatch_product_request(operation, payload, app, state).await?;
    let object = response
        .as_object()
        .ok_or("product cloud response must be an object")?;
    let outcome = object
        .get("outcome")
        .and_then(Value::as_str)
        .ok_or("product cloud response has no outcome")?;
    let error = object
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("product cloud request failed")
        .to_string();
    match outcome {
        "ok" => Ok(ProductCloudOutcome::Ok(
            object.get("value").cloned().unwrap_or(Value::Null),
        )),
        "unauthorized" => Ok(ProductCloudOutcome::Unauthorized(error)),
        "not_found" => Ok(ProductCloudOutcome::NotFound(error)),
        "conflict" => Ok(ProductCloudOutcome::Conflict(error)),
        "unavailable" => Ok(ProductCloudOutcome::Unavailable(error)),
        "rejected" => Ok(ProductCloudOutcome::Rejected(error)),
        _ => Err("product cloud response has an invalid outcome".into()),
    }
}

/// List the signed-in user's desktop conversations (metadata only). The cloud
/// response is authoritative; the account-scoped SQLite cache only fills rows
/// that have not reached the cloud yet or keeps history available offline.
#[tauri::command]
pub async fn desktop_conv_list(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let access = current_account_access(state.inner()).await?;
    let cloud = product_cloud_request(
        "conversation.list",
        serde_json::json!({}),
        &app,
        state.inner(),
    )
    .await?;
    let cloud_unavailable = matches!(&cloud, ProductCloudOutcome::Unavailable(_));
    let source = conversation_list_source(cloud)?;
    if source.auth_expired {
        let _ = app.emit("cloud-auth-expired", ());
        tracing::warn!(
            "desktop cloud list authorization expired; refreshing and using local acknowledged cache"
        );
    } else if cloud_unavailable {
        tracing::warn!("desktop cloud list unavailable; using local acknowledged cache");
    }
    let merged = crate::trajectory::merge_local_summaries(
        crate::trajectory::outbox_path(&app)?,
        access.owner_scope.clone(),
        source.rows,
        source.cloud_available,
    )
    .await?;
    for row in &merged {
        if let (Some(id), Some(rev)) = (
            row.get("id").and_then(Value::as_str),
            row.get("rev").and_then(Value::as_i64),
        ) {
            state
                .cloud_sync
                .record_server_rev(&access.owner_scope, id, rev);
        }
    }
    Ok(Value::Array(merged))
}

#[cfg(test)]
mod tests {
    use super::{conversation_list_source, ProductCloudOutcome};
    use serde_json::json;

    #[test]
    fn expired_list_authorization_uses_cache_and_requests_refresh() {
        let source = conversation_list_source(ProductCloudOutcome::Unauthorized("expired".into()))
            .expect("expired authorization should preserve readable local history");

        assert!(source.rows.is_empty());
        assert!(!source.cloud_available);
        assert!(source.auth_expired);
    }

    #[test]
    fn successful_list_remains_cloud_authoritative() {
        let source = conversation_list_source(ProductCloudOutcome::Ok(json!([
            { "id": "conversation-1" }
        ])))
        .expect("cloud list should decode");

        assert_eq!(source.rows, vec![json!({ "id": "conversation-1" })]);
        assert!(source.cloud_available);
        assert!(!source.auth_expired);
    }

    #[test]
    fn rejected_list_does_not_masquerade_as_offline_recovery() {
        let error = conversation_list_source(ProductCloudOutcome::Rejected("forbidden".into()))
            .err()
            .expect("permanent rejection should remain terminal");

        assert_eq!(error, "forbidden");
    }
}

/// Fetch one desktop conversation including its full snapshot blob.
#[tauri::command]
pub async fn desktop_conv_get(
    app: AppHandle,
    id: String,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let access = current_account_access(state.inner()).await?;
    let cloud = product_cloud_request(
        "conversation.get",
        serde_json::json!({ "id": id }),
        &app,
        state.inner(),
    )
    .await?;
    let mut cloud_detail = match cloud {
        ProductCloudOutcome::Ok(detail) => Some(detail),
        ProductCloudOutcome::Unauthorized(error) => {
            let _ = app.emit("cloud-auth-expired", ());
            return Err(error);
        }
        ProductCloudOutcome::Unavailable(error) => {
            tracing::warn!(%error, conversation_id = %id, "desktop cloud get temporarily unavailable; using local acknowledged cache");
            None
        }
        ProductCloudOutcome::NotFound(error)
        | ProductCloudOutcome::Conflict(error)
        | ProductCloudOutcome::Rejected(error) => return Err(error),
    };
    let cloud_snapshot = cloud_detail.as_ref().and_then(|detail| {
        let raw = crate::trajectory::normalize_snapshot_value(detail.get("snapshot")?.clone());
        let snapshot = serde_json::from_value(raw).ok()?;
        let rev = detail
            .get("rev")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        Some((snapshot, rev))
    });
    let cloud_timeline_offset = cloud_detail.as_ref().map(|detail| {
        detail
            .get("snapshot")
            .and_then(|snapshot| snapshot.get("timeline_offset"))
            .and_then(Value::as_u64)
            .and_then(|offset| usize::try_from(offset).ok())
            .unwrap_or_default()
    });
    if let (Some(detail), Some(cursor)) = (cloud_detail.as_mut(), cloud_timeline_offset) {
        detail["sealedThrough"] = cursor.into();
    }
    let outbox_path = crate::trajectory::outbox_path(&app)?;
    let owner_scope = access.owner_scope.clone();
    let loaded_rev = cloud_detail
        .as_ref()
        .and_then(|detail| detail.get("rev").and_then(Value::as_i64));
    state.cloud_sync.record_loaded(
        &owner_scope,
        &id,
        loaded_rev,
        cloud_timeline_offset,
    );
    let recovered = crate::trajectory::recover_snapshot(
        outbox_path.clone(),
        owner_scope.clone(),
        id.clone(),
        cloud_snapshot,
    )
    .await?;
    if let Some(cursor) = cloud_timeline_offset.or_else(|| {
        recovered
            .as_ref()
            .map(|recovered| recovered.snapshot.timeline_offset)
    }) {
        state
            .history_cursors
            .lock()
            .await
            .entry((access.owner_scope, id.clone()))
            .and_modify(|current| *current = (*current).max(cursor))
            .or_insert(cursor);
    }
    match (cloud_detail, recovered) {
        (Some(mut detail), Some(recovered)) => {
            if recovered.pending {
                trigger_recovery_outbox_flush(
                    &app,
                    state.inner(),
                    outbox_path,
                    owner_scope,
                    &id,
                    &detail,
                );
            }
            let snapshot_recovery_required = recovered.needs_snapshot_publication;
            let mut snapshot =
                serde_json::to_value(recovered.snapshot).map_err(|e| e.to_string())?;
            if recovered.pending {
                snapshot["sync_pending"] = true.into();
            }
            detail["snapshot"] = snapshot;
            // A trajectory batch can be acknowledged before this recovered full
            // snapshot is checkpointed. Tell the WebView to publish the exact
            // recovered projection rather than inferring cross-device durability
            // from the local snapshot's `sync_pending` warning marker.
            detail["snapshotRecoveryRequired"] = snapshot_recovery_required.into();
            if let Some(mutation_id) = recovered.pending_mutation_id {
                detail["snapshotPendingMutationId"] = mutation_id.into();
            }
            Ok(detail)
        }
        (Some(detail), None) => Ok(detail),
        (None, Some(recovered)) => {
            // Only a local cache can yield this branch. Its persisted metadata is
            // required for the WebView's recovery PUT; without it, returning a
            // bare snapshot would look usable but could never converge to cloud.
            let mut detail = recovered.metadata.ok_or_else(|| {
                format!("desktop conversation {id} recovery is missing cached metadata")
            })?;
            if recovered.pending {
                trigger_recovery_outbox_flush(
                    &app,
                    state.inner(),
                    outbox_path,
                    owner_scope,
                    &id,
                    &detail,
                );
            }
            let mut snapshot =
                serde_json::to_value(recovered.snapshot).map_err(|e| e.to_string())?;
            if recovered.pending {
                snapshot["sync_pending"] = true.into();
            }
            detail["snapshot"] = snapshot;
            detail["snapshotRecoveryRequired"] = recovered.needs_snapshot_publication.into();
            if let Some(mutation_id) = recovered.pending_mutation_id {
                detail["snapshotPendingMutationId"] = mutation_id.into();
            }
            Ok(detail)
        }
        (None, None) => Err(format!(
            "desktop conversation {id} is unavailable locally and in product cloud"
        )),
    }
}

fn trigger_recovery_outbox_flush(
    app: &AppHandle,
    state: &AppState,
    outbox_path: std::path::PathBuf,
    owner_scope: String,
    id: &str,
    detail: &Value,
) {
    let string_field = |key: &str| {
        detail
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let config = CloudTrajectoryConfig {
        title: string_field("title").unwrap_or_default(),
        provider: string_field("provider").unwrap_or_else(|| "local".to_string()),
        project: string_field("project"),
        repository_fingerprint: string_field("repositoryFingerprint"),
        remote_host: string_field("remoteHost"),
        mode: string_field("mode"),
        metadata: detail
            .get("specialistContext")
            .cloned()
            .filter(|value| !value.is_null())
            .map(|specialist| serde_json::json!({ "specialistContext": specialist }))
            .unwrap_or(Value::Null),
    };
    if let Ok(trajectory) = CloudTrajectoryClient::new(
        id.to_string(),
        config,
        owner_scope,
        state.clone(),
        app.clone(),
        outbox_path,
    ) {
        trajectory.flush_pending_in_background();
    }
}

/// Fetch a bounded immutable transcript window. The WebView receives only the
/// requested pages; native and service layers never reconstruct full history.
#[tauri::command]
pub async fn desktop_conv_transcript_pages(
    app: AppHandle,
    id: String,
    before_index: usize,
    limit: usize,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let _access = current_account_access(state.inner()).await?;
    match product_cloud_request(
        "conversation.transcript_pages",
        serde_json::json!({
            "id": id,
            "beforeIndex": before_index,
            "limit": limit.clamp(1, 8),
        }),
        &app,
        state.inner(),
    )
    .await?
    {
        ProductCloudOutcome::Ok(pages) => Ok(pages),
        ProductCloudOutcome::Unauthorized(error) => {
            let _ = app.emit("cloud-auth-expired", ());
            Err(error)
        }
        ProductCloudOutcome::NotFound(error)
        | ProductCloudOutcome::Conflict(error)
        | ProductCloudOutcome::Unavailable(error)
        | ProductCloudOutcome::Rejected(error) => Err(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingConversationCommit {
    id: String,
    title: String,
    provider: String,
    project: Option<String>,
    repository_fingerprint: Option<String>,
    remote_host: Option<String>,
    mode: Option<String>,
    title_locked: bool,
    specialist_context: Option<Value>,
    base_rev: i64,
    snapshot: Value,
    status: Option<String>,
    mutation_id: String,
}

/// Commit the renderer's exact pending full snapshot before attempting cloud
/// delivery. The account-scoped FULL-synchronous journal is the process-restart
/// boundary; product cloud remains the cross-device authority and receives the
/// same stable mutation id during asynchronous replay.
#[tauri::command]
pub async fn desktop_conv_commit_pending(
    app: AppHandle,
    commit: PendingConversationCommit,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let access = current_account_access(state.inner()).await?;
    let checkpoint_seq = commit
        .snapshot
        .get("history_checkpoint")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let snapshot = crate::trajectory::normalize_snapshot_value(commit.snapshot);
    let typed_snapshot: Snapshot = serde_json::from_value(snapshot)
        .map_err(|error| format!("local checkpoint desktop snapshot: {error}"))?;
    let metadata = serde_json::json!({
        "id": commit.id,
        "title": commit.title,
        "provider": commit.provider,
        "project": commit.project,
        "repositoryFingerprint": commit.repository_fingerprint,
        "remoteHost": commit.remote_host,
        "mode": commit.mode,
        "titleLocked": commit.title_locked,
        "specialistContext": commit.specialist_context,
        "rev": commit.base_rev,
        "archived": false,
    });
    crate::trajectory::commit_pending_snapshot(
        crate::trajectory::outbox_path(&app)?,
        access.owner_scope,
        commit.id,
        metadata,
        typed_snapshot,
        commit.base_rev,
        checkpoint_seq,
        commit.status.as_deref() == Some("running"),
        commit.mutation_id,
    )
    .await
}

#[tauri::command]
pub async fn desktop_conv_sync_enqueue(
    app: AppHandle,
    request: crate::cloud_sync::ConversationSyncEnqueue,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let access = current_account_access(state.inner()).await?;
    let backend = Arc::new(crate::cloud_sync::TauriSyncBackend::new(
        app,
        state.inner().clone(),
    ));
    let _ = state
        .cloud_sync
        .enqueue(&access.owner_scope, request, backend)
        .await?;
    Ok(())
}

#[tauri::command]
pub async fn desktop_conv_sync_flush(
    app: AppHandle,
    timeout_ms: Option<u64>,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let access = current_account_access(state.inner()).await?;
    let backend = Arc::new(crate::cloud_sync::TauriSyncBackend::new(
        app,
        state.inner().clone(),
    ));
    let timeout = std::time::Duration::from_millis(timeout_ms.unwrap_or(5_000));
    Ok(state
        .cloud_sync
        .flush_durable(&access.owner_scope, backend, timeout)
        .await)
}

#[tauri::command]
pub async fn desktop_conv_sync_reset(state: State<'_, AppState>) -> Result<(), String> {
    state.cloud_sync.reset();
    state.mobile_remote.stop();
    Ok(())
}
