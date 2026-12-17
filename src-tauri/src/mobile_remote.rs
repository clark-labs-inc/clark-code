//! Native headless Mobile Remote Control host.
//!
//! Runs host presence registration and 25-second command long-polling natively
//! inside Tokio instead of relying on a 500ms browser timer. Commands targeting
//! live sessions execute directly in Rust when safe (`cancel_run`, `steer_run`,
//! `compact_conversation`, `resolve_permission` without policy change), while
//! UI-bound commands (`start_session`, cold opens, edits) are handed off once
//! to the WebView until settled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_core::{
    ClientResponse, ContentBlock, PermissionOptionKind, PermissionRequest, RunStatus, Snapshot,
    TimelineItem,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::commands::{
    cancel_live_run, compact_live_session, dispatch_product_request, respond_live_session,
    steer_live_run,
};
use crate::desktop_identity::resolve_desktop_identity;
use crate::runtime_registry::SessionKey;
use crate::state::AppState;

const PRESENCE_INTERVAL: Duration = Duration::from_secs(30);
const COMMAND_POLL_WAIT_MS: u64 = 25_000;
const COMMAND_POLL_LIMIT: usize = 8;
const COMMAND_POLL_IDLE_PAUSE: Duration = Duration::from_millis(100);
const AUTH_REFRESH_WAIT: Duration = Duration::from_secs(30);
const IN_FLIGHT_UI_TTL: Duration = Duration::from_secs(120);
const MIN_RETRY_DELAY_MS: u64 = 1_000;
const MAX_RETRY_DELAY_MS: u64 = 30_000;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MobileRemoteConfig {
    pub account_scope: String,
    pub projects: Vec<Value>,
    pub models: Vec<Value>,
    pub capabilities: Vec<String>,
    pub protocol_version: u32,
    #[serde(default)]
    pub os: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RemoteCommand {
    pub command_id: String,
    pub host_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub desktop_id: Option<String>,
    pub command_type: String,
    #[serde(default)]
    pub request: Value,
    #[serde(default)]
    pub status: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

struct DirectFailure {
    code: &'static str,
    message: String,
    retryable: bool,
}

impl DirectFailure {
    fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    fn into_receipt(self) -> Value {
        let message: String = self.message.chars().take(800).collect();
        json!({
            "error": message,
            "error_code": self.code,
            "retryable": self.retryable,
            "failed_at": iso8601_now(),
        })
    }
}

#[async_trait::async_trait]
pub(crate) trait MobileRemoteTransport: Send + Sync + 'static {
    async fn resolve_identity(&self) -> Result<(String, String), String>;
    async fn host_upsert(
        &self,
        host_id: &str,
        display_name: &str,
        config: &MobileRemoteConfig,
    ) -> Result<(), String>;
    async fn preferences_get(&self) -> Result<Option<Value>, String>;
    async fn command_poll(
        &self,
        host_id: &str,
        instance_id: &str,
        limit: usize,
        wait_ms: u64,
    ) -> Result<Vec<RemoteCommand>, String>;
    async fn command_ack(
        &self,
        command_id: &str,
        host_id: &str,
        instance_id: &str,
        status: &str,
        response: Value,
    ) -> Result<Option<String>, String>;
    async fn live_session_snapshot(&self, session_id: &str) -> Option<Snapshot>;
    async fn cancel_run(&self, session_id: &str, run_id: &str) -> Result<(), String>;
    async fn steer_run(&self, session_id: &str, text: &str) -> Result<(), String>;
    async fn compact_session(&self, session_id: &str) -> Result<(), String>;
    async fn respond_permission(
        &self,
        session_id: &str,
        response: ClientResponse,
    ) -> Result<(), String>;
    fn emit_status(&self, registration_failed: bool, polling_failed: bool);
    fn emit_preferences(&self, prefs: Value);
    fn emit_ui_command(&self, host_id: &str, instance_id: &str, command: RemoteCommand);
}

pub(crate) struct TauriMobileRemoteTransport {
    app: AppHandle,
    state: AppState,
}

impl TauriMobileRemoteTransport {
    pub(crate) fn new(app: AppHandle, state: AppState) -> Self {
        Self { app, state }
    }

    async fn call_product(&self, operation: &str, payload: Value) -> Result<Value, String> {
        let account_generation = self.state.runtime_registry.cloud_account_generation();
        match dispatch_product_request(operation, payload.clone(), &self.app, &self.state).await {
            Ok(value) => Ok(value),
            Err(error) if is_auth_expired_error(&error) => {
                let _ = self.app.emit("cloud-auth-expired", ());
                if self
                    .state
                    .runtime_registry
                    .wait_for_cloud_account_generation_change(account_generation, AUTH_REFRESH_WAIT)
                    .await
                {
                    dispatch_product_request(operation, payload, &self.app, &self.state).await
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }
}

fn is_auth_expired_error(error: &str) -> bool {
    error.contains("session_expired") || error.contains("401")
}

#[async_trait::async_trait]
impl MobileRemoteTransport for TauriMobileRemoteTransport {
    async fn resolve_identity(&self) -> Result<(String, String), String> {
        let identity = resolve_desktop_identity().await?;
        Ok((identity.id, identity.name))
    }

    async fn host_upsert(
        &self,
        host_id: &str,
        display_name: &str,
        config: &MobileRemoteConfig,
    ) -> Result<(), String> {
        let app_version = self.app.package_info().version.to_string();
        let os_name = config
            .os
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(std::env::consts::OS);
        self.call_product(
            "mobile.host_upsert",
            json!({
                "hostId": host_id,
                "displayName": display_name,
                "osName": os_name,
                "arch": std::env::consts::ARCH,
                "appVersion": app_version,
                "protocolVersion": config.protocol_version,
                "capabilities": config.capabilities,
                "projects": config.projects,
                "models": config.models,
            }),
        )
        .await?;
        Ok(())
    }

    async fn preferences_get(&self) -> Result<Option<Value>, String> {
        let value = self.call_product("mobile.preferences_get", json!({})).await?;
        Ok((!value.is_null()).then_some(value))
    }

    async fn command_poll(
        &self,
        host_id: &str,
        instance_id: &str,
        limit: usize,
        wait_ms: u64,
    ) -> Result<Vec<RemoteCommand>, String> {
        let response = self
            .call_product(
                "mobile.command_poll",
                json!({
                    "hostId": host_id,
                    "instanceId": instance_id,
                    "limit": limit,
                    "waitMs": wait_ms,
                }),
            )
            .await?;
        let commands = response
            .get("commands")
            .cloned()
            .unwrap_or_else(|| json!([]));
        serde_json::from_value(commands)
            .map_err(|error| format!("decode mobile command poll response: {error}"))
    }

    async fn command_ack(
        &self,
        command_id: &str,
        host_id: &str,
        instance_id: &str,
        status: &str,
        response: Value,
    ) -> Result<Option<String>, String> {
        let receipt = self
            .call_product(
                "mobile.command_ack",
                json!({
                    "commandId": command_id,
                    "hostId": host_id,
                    "instanceId": instance_id,
                    "status": status,
                    "response": response,
                }),
            )
            .await?;
        Ok(receipt
            .get("command")
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    async fn live_session_snapshot(&self, session_id: &str) -> Option<Snapshot> {
        let session_key = SessionKey::parse(session_id.to_string()).ok()?;
        let entry = self
            .state
            .runtime_registry
            .current_session_entry(&session_key)
            .await?;
        let session = entry.lock().await;
        Some(session.snapshot.clone())
    }

    async fn cancel_run(&self, session_id: &str, run_id: &str) -> Result<(), String> {
        cancel_live_run(&self.state, session_id.to_string(), run_id.to_string()).await
    }

    async fn steer_run(&self, session_id: &str, text: &str) -> Result<(), String> {
        steer_live_run(
            &self.app,
            &self.state,
            session_id.to_string(),
            vec![ContentBlock::text(text)],
        )
        .await
    }

    async fn compact_session(&self, session_id: &str) -> Result<(), String> {
        compact_live_session(&self.app, &self.state, session_id.to_string()).await
    }

    async fn respond_permission(
        &self,
        session_id: &str,
        response: ClientResponse,
    ) -> Result<(), String> {
        respond_live_session(&self.state, session_id.to_string(), response).await
    }

    fn emit_status(&self, registration_failed: bool, polling_failed: bool) {
        let _ = self.app.emit(
            "mobile-remote-status",
            json!({
                "registrationFailed": registration_failed,
                "pollingFailed": polling_failed,
            }),
        );
    }

    fn emit_preferences(&self, prefs: Value) {
        let _ = self.app.emit("mobile-remote-preferences", prefs);
    }

    fn emit_ui_command(&self, host_id: &str, instance_id: &str, command: RemoteCommand) {
        let _ = self.app.emit(
            "mobile-remote-command",
            json!({
                "hostId": host_id,
                "instanceId": instance_id,
                "command": command,
            }),
        );
    }
}

struct HostInner {
    instance_id: String,
    generation: u64,
    config: Option<MobileRemoteConfig>,
    identity: Option<(String, String)>,
    in_flight_ui: HashMap<String, Instant>,
    registration_failed: bool,
    polling_failed: bool,
    presence_wake: Arc<Notify>,
    poll_wake: Arc<Notify>,
    stop_notify: Arc<Notify>,
}

impl Default for HostInner {
    fn default() -> Self {
        Self {
            instance_id: Uuid::new_v4().to_string(),
            generation: 0,
            config: None,
            identity: None,
            in_flight_ui: HashMap::new(),
            registration_failed: false,
            polling_failed: false,
            presence_wake: Arc::new(Notify::new()),
            poll_wake: Arc::new(Notify::new()),
            stop_notify: Arc::new(Notify::new()),
        }
    }
}

#[derive(Clone)]
pub struct MobileRemoteHost {
    inner: Arc<StdMutex<HostInner>>,
    poll_wait_ms: u64,
}

impl Default for MobileRemoteHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileRemoteHost {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(HostInner::default())),
            poll_wait_ms: COMMAND_POLL_WAIT_MS,
        }
    }

    #[cfg(test)]
    fn with_poll_wait_ms(poll_wait_ms: u64) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(HostInner::default())),
            poll_wait_ms,
        }
    }

    pub(crate) fn configure(
        &self,
        config: MobileRemoteConfig,
        transport: Arc<dyn MobileRemoteTransport>,
    ) {
        let (spawn_gen, presence_wake, poll_wake, stop_notify) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let same_account = guard
                .config
                .as_ref()
                .is_some_and(|existing| existing.account_scope == config.account_scope);
            guard.config = Some(config);
            if same_account {
                guard.presence_wake.notify_waiters();
                return;
            }
            guard.generation = guard.generation.wrapping_add(1);
            guard.in_flight_ui.clear();
            guard.registration_failed = false;
            guard.polling_failed = false;
            guard.stop_notify.notify_waiters();
            (
                guard.generation,
                guard.presence_wake.clone(),
                guard.poll_wake.clone(),
                guard.stop_notify.clone(),
            )
        };

        let presence_host = self.clone();
        let presence_transport = transport.clone();
        let presence_stop = stop_notify.clone();
        tokio::spawn(async move {
            presence_host
                .run_presence_loop(spawn_gen, presence_transport, presence_wake, presence_stop)
                .await;
        });

        let poll_host = self.clone();
        tokio::spawn(async move {
            poll_host
                .run_command_loop(spawn_gen, transport, poll_wake, stop_notify)
                .await;
        });
    }

    pub(crate) fn stop(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        guard.config = None;
        guard.in_flight_ui.clear();
        guard.registration_failed = false;
        guard.polling_failed = false;
        guard.stop_notify.notify_waiters();
    }

    pub(crate) fn refresh_now(&self) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.presence_wake.notify_waiters();
        guard.poll_wake.notify_waiters();
    }

    pub(crate) fn mark_ui_command_settled(&self, command_id: &str) {
        let guard_notify = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.in_flight_ui.remove(command_id);
            guard.poll_wake.clone()
        };
        guard_notify.notify_waiters();
    }

    fn current_config_and_instance(
        &self,
        expected_gen: u64,
    ) -> Option<(MobileRemoteConfig, String, Option<(String, String)>)> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation != expected_gen {
            return None;
        }
        Some((
            guard.config.clone()?,
            guard.instance_id.clone(),
            guard.identity.clone(),
        ))
    }

    fn still_active(&self, expected_gen: u64) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.generation == expected_gen && guard.config.is_some()
    }

    fn cache_identity(&self, id: String, name: String) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.identity = Some((id, name));
    }

    fn set_registration_failed(&self, expected_gen: u64, failed: bool, transport: &dyn MobileRemoteTransport) {
        let changed = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.generation != expected_gen {
                return;
            }
            let changed = guard.registration_failed != failed;
            guard.registration_failed = failed;
            changed.then_some((guard.registration_failed, guard.polling_failed))
        };
        if let Some((reg_failed, poll_failed)) = changed {
            transport.emit_status(reg_failed, poll_failed);
        }
    }

    fn set_polling_failed(&self, expected_gen: u64, failed: bool, transport: &dyn MobileRemoteTransport) {
        let changed = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.generation != expected_gen {
                return;
            }
            let changed = guard.polling_failed != failed;
            guard.polling_failed = failed;
            changed.then_some((guard.registration_failed, guard.polling_failed))
        };
        if let Some((reg_failed, poll_failed)) = changed {
            transport.emit_status(reg_failed, poll_failed);
        }
    }

    async fn resolve_cached_identity(
        &self,
        expected_gen: u64,
        transport: &dyn MobileRemoteTransport,
    ) -> Result<(String, String), String> {
        if let Some((_, _, Some(cached))) = self.current_config_and_instance(expected_gen) {
            return Ok(cached);
        }
        let (id, name) = transport.resolve_identity().await?;
        self.cache_identity(id.clone(), name.clone());
        Ok((id, name))
    }

    async fn run_presence_loop(
        &self,
        expected_gen: u64,
        transport: Arc<dyn MobileRemoteTransport>,
        wake: Arc<Notify>,
        stop: Arc<Notify>,
    ) {
        loop {
            let Some((config, _, _)) = self.current_config_and_instance(expected_gen) else {
                return;
            };
            let ok = match self.resolve_cached_identity(expected_gen, &*transport).await {
                Ok((host_id, display_name)) => {
                    match transport.host_upsert(&host_id, &display_name, &config).await {
                        Ok(()) => {
                            if self.still_active(expected_gen) {
                                if let Ok(Some(prefs)) = transport.preferences_get().await {
                                    if self.still_active(expected_gen) {
                                        transport.emit_preferences(prefs);
                                    }
                                }
                            }
                            true
                        }
                        Err(error) => {
                            tracing::debug!(%error, "mobile remote host registration deferred");
                            false
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "mobile remote host identity unavailable");
                    false
                }
            };
            self.set_registration_failed(expected_gen, !ok, &*transport);

            if !self.still_active(expected_gen) {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(PRESENCE_INTERVAL) => {}
                _ = wake.notified() => {}
                _ = stop.notified() => return,
            }
        }
    }

    async fn run_command_loop(
        &self,
        expected_gen: u64,
        transport: Arc<dyn MobileRemoteTransport>,
        wake: Arc<Notify>,
        stop: Arc<Notify>,
    ) {
        let mut consecutive_failures: u32 = 0;
        loop {
            let Some((_, instance_id, _)) = self.current_config_and_instance(expected_gen) else {
                return;
            };
            let host_id = match self.resolve_cached_identity(expected_gen, &*transport).await {
                Ok((id, _)) => id,
                Err(_) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures >= 3 {
                        self.set_polling_failed(expected_gen, true, &*transport);
                    }
                    let delay = Duration::from_millis(retry_delay_ms(consecutive_failures));
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => continue,
                        _ = wake.notified() => continue,
                        _ = stop.notified() => return,
                    }
                }
            };

            match transport
                .command_poll(&host_id, &instance_id, COMMAND_POLL_LIMIT, self.poll_wait_ms)
                .await
            {
                Ok(commands) => {
                    consecutive_failures = 0;
                    self.set_polling_failed(expected_gen, false, &*transport);
                    for command in commands {
                        if !self.still_active(expected_gen) {
                            return;
                        }
                        self.dispatch_command(expected_gen, &host_id, &instance_id, command, &*transport)
                            .await;
                    }
                    if !self.still_active(expected_gen) {
                        return;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(COMMAND_POLL_IDLE_PAUSE) => {}
                        _ = wake.notified() => {}
                        _ = stop.notified() => return,
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "mobile remote command poll failed");
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures >= 3 {
                        self.set_polling_failed(expected_gen, true, &*transport);
                    }
                    let delay = Duration::from_millis(retry_delay_ms(consecutive_failures));
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = wake.notified() => {}
                        _ = stop.notified() => return,
                    }
                }
            }
        }
    }

    async fn dispatch_command(
        &self,
        expected_gen: u64,
        host_id: &str,
        instance_id: &str,
        command: RemoteCommand,
        transport: &dyn MobileRemoteTransport,
    ) {
        if self.is_ui_inflight(expected_gen, &command.command_id) {
            return;
        }
        let live_snapshot = match command.desktop_id.as_deref() {
            Some(desktop_id) => transport.live_session_snapshot(desktop_id).await,
            None => None,
        };
        if waits_for_target_idle(&command, live_snapshot.as_ref()) {
            return;
        }

        if let Some(desktop_id) = command.desktop_id.as_deref() {
            if let Some(snapshot) = live_snapshot.as_ref() {
                if can_execute_directly(&command) {
                    self.execute_direct_command(
                        expected_gen,
                        host_id,
                        instance_id,
                        desktop_id,
                        snapshot,
                        &command,
                        transport,
                    )
                    .await;
                    return;
                }
            }
        }

        if self.mark_ui_inflight(expected_gen, &command.command_id) {
            transport.emit_ui_command(host_id, instance_id, command);
        }
    }

    fn is_ui_inflight(&self, expected_gen: u64, command_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation != expected_gen {
            return true;
        }
        guard
            .in_flight_ui
            .retain(|_, started| now.saturating_duration_since(*started) < IN_FLIGHT_UI_TTL);
        guard.in_flight_ui.contains_key(command_id)
    }

    fn mark_ui_inflight(&self, expected_gen: u64, command_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation != expected_gen || guard.in_flight_ui.contains_key(command_id) {
            return false;
        }
        guard.in_flight_ui.insert(command_id.to_string(), now);
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_direct_command(
        &self,
        expected_gen: u64,
        host_id: &str,
        instance_id: &str,
        desktop_id: &str,
        snapshot: &Snapshot,
        command: &RemoteCommand,
        transport: &dyn MobileRemoteTransport,
    ) {
        let accepted = match transport
            .command_ack(
                &command.command_id,
                host_id,
                instance_id,
                "accepted",
                json!({
                    "accepted_at": iso8601_now(),
                    "command_type": command.command_type,
                }),
            )
            .await
        {
            Ok(Some(status)) if status == "accepted" => true,
            _ => false,
        };
        if !accepted || !self.still_active(expected_gen) {
            return;
        }

        match self
            .run_direct_action(desktop_id, snapshot, command, transport)
            .await
        {
            Ok(response) => {
                if !self.still_active(expected_gen) {
                    return;
                }
                let _ = transport
                    .command_ack(
                        &command.command_id,
                        host_id,
                        instance_id,
                        "completed",
                        response,
                    )
                    .await;
            }
            Err(failure) => {
                if !self.still_active(expected_gen) {
                    return;
                }
                let _ = transport
                    .command_ack(
                        &command.command_id,
                        host_id,
                        instance_id,
                        "failed",
                        failure.into_receipt(),
                    )
                    .await;
            }
        }
    }

    async fn run_direct_action(
        &self,
        desktop_id: &str,
        snapshot: &Snapshot,
        command: &RemoteCommand,
        transport: &dyn MobileRemoteTransport,
    ) -> Result<Value, DirectFailure> {
        match command.command_type.as_str() {
            "cancel_run" => {
                let run_id = require_active_run(command, snapshot)?;
                transport
                    .cancel_run(desktop_id, &run_id)
                    .await
                    .map_err(|error| DirectFailure::new("command_failed", error, false))?;
                Ok(json!({
                    "desktop_id": desktop_id,
                    "run_id": run_id,
                    "submitted_at": iso8601_now(),
                }))
            }
            "steer_run" => {
                let text = command_text(command).ok_or_else(|| {
                    DirectFailure::new(
                        "invalid_command",
                        "Clark Code steer command is incomplete.",
                        false,
                    )
                })?;
                let run_id = require_active_run(command, snapshot)?;
                transport
                    .steer_run(desktop_id, &text)
                    .await
                    .map_err(|error| DirectFailure::new("command_failed", error, false))?;
                Ok(json!({
                    "desktop_id": desktop_id,
                    "run_id": run_id,
                    "submitted_at": iso8601_now(),
                }))
            }
            "compact_conversation" => {
                if is_snapshot_busy(snapshot) {
                    return Err(DirectFailure::new(
                        "conversation_busy",
                        "Clark Code is still working; compaction will retry when the run finishes.",
                        true,
                    ));
                }
                transport
                    .compact_session(desktop_id)
                    .await
                    .map_err(|error| DirectFailure::new("command_failed", error, false))?;
                Ok(json!({
                    "desktop_id": desktop_id,
                    "submitted_at": iso8601_now(),
                }))
            }
            "resolve_permission" => {
                let response = permission_response(desktop_id, snapshot, command)?;
                transport
                    .respond_permission(desktop_id, response)
                    .await
                    .map_err(|error| DirectFailure::new("command_failed", error, false))?;
                Ok(json!({
                    "desktop_id": desktop_id,
                    "submitted_at": iso8601_now(),
                }))
            }
            other => Err(DirectFailure::new(
                "invalid_command",
                format!("Unsupported Clark Code command: {other}"),
                false,
            )),
        }
    }
}

fn can_execute_directly(command: &RemoteCommand) -> bool {
    match command.command_type.as_str() {
        "cancel_run" | "steer_run" | "compact_conversation" => true,
        // Changing approval policy updates account/session UI state, so keep
        // that variant on the UI path while handling plain approvals natively.
        "resolve_permission" => command
            .request
            .get("payload")
            .and_then(|value| value.get("approval_policy"))
            .and_then(Value::as_str)
            .is_none_or(|policy| policy.trim().is_empty()),
        _ => false,
    }
}

fn waits_for_target_idle(command: &RemoteCommand, live_snapshot: Option<&Snapshot>) -> bool {
    matches!(
        command.command_type.as_str(),
        "send_message" | "compact_conversation" | "edit_and_resend"
    ) && command
        .desktop_id
        .as_deref()
        .is_some_and(|id| !id.is_empty())
        && live_snapshot.is_some_and(is_snapshot_busy)
}

fn is_snapshot_busy(snapshot: &Snapshot) -> bool {
    snapshot.starting
        || snapshot.runs.values().any(|run| {
            matches!(
                run.status,
                RunStatus::Running | RunStatus::Queued | RunStatus::AwaitingInput
            )
        })
}

fn command_string(command: &RemoteCommand, key: &str) -> Option<String> {
    command
        .request
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn command_text(command: &RemoteCommand) -> Option<String> {
    command_string(command, "text")
}

fn require_active_run(command: &RemoteCommand, snapshot: &Snapshot) -> Result<String, DirectFailure> {
    let run_id = command_string(command, "run_id").ok_or_else(|| {
        DirectFailure::new(
            "invalid_command",
            "Clark Code command is not bound to a run.",
            false,
        )
    })?;
    let is_active = snapshot
        .runs
        .iter()
        .any(|(id, run)| {
            id.as_str() == run_id
                && matches!(
                    run.status,
                    RunStatus::Running | RunStatus::Queued | RunStatus::AwaitingInput
                )
        });
    if !is_active {
        return Err(DirectFailure::new(
            "stale_run",
            "That run is no longer active.",
            false,
        ));
    }
    Ok(run_id)
}

fn pick_allow_option(pending: &PermissionRequest) -> Option<String> {
    pending
        .options
        .iter()
        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
        .or_else(|| {
            pending
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowAlways)
        })
        .map(|option| option.id.clone())
}

fn permission_response(
    desktop_id: &str,
    snapshot: &Snapshot,
    command: &RemoteCommand,
) -> Result<ClientResponse, DirectFailure> {
    let action_id = command_string(command, "action_id").ok_or_else(|| {
        DirectFailure::new(
            "invalid_command",
            "Clark Code permission command is incomplete.",
            false,
        )
    })?;
    let run_id = command_string(command, "run_id").ok_or_else(|| {
        DirectFailure::new(
            "invalid_command",
            "Clark Code permission command is incomplete.",
            false,
        )
    })?;
    let approved = command
        .request
        .get("approved")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            DirectFailure::new(
                "invalid_command",
                "Clark Code permission command is incomplete.",
                false,
            )
        })?;
    let pending = snapshot.pending_permission.as_ref().ok_or_else(|| {
        DirectFailure::new(
            "stale_permission",
            "That permission request is no longer pending.",
            false,
        )
    })?;
    if pending.id.as_str() != action_id {
        return Err(DirectFailure::new(
            "stale_permission",
            "That permission request is no longer pending.",
            false,
        ));
    }
    if pending.session.as_str() != desktop_id {
        return Err(DirectFailure::new(
            "invalid_command",
            "That permission request belongs to another desktop conversation.",
            false,
        ));
    }
    let run_active = snapshot.runs.iter().any(|(id, run)| {
        id.as_str() == run_id
            && matches!(run.status, RunStatus::Running | RunStatus::AwaitingInput)
    });
    if !run_active {
        return Err(DirectFailure::new(
            "stale_run",
            "That run is no longer active.",
            false,
        ));
    }
    let owner_run = pending.tool_call.as_ref().and_then(|tool_id| {
        snapshot.timeline.iter().find_map(|item| match item {
            TimelineItem::ToolCall { id, run } if id == tool_id => {
                run.as_ref().map(|r| r.as_str())
            }
            _ => None,
        })
    });
    let valid_owner = if let Some(owner) = owner_run {
        owner == run_id
    } else {
        snapshot
            .runs
            .values()
            .filter(|run| matches!(run.status, RunStatus::Running | RunStatus::AwaitingInput))
            .count()
            == 1
    };
    if !valid_owner {
        return Err(DirectFailure::new(
            "stale_permission",
            "That permission request belongs to another run.",
            false,
        ));
    }
    let option = if approved {
        pick_allow_option(pending)
    } else {
        pending
            .options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::RejectOnce)
            .or_else(|| {
                pending
                    .options
                    .iter()
                    .find(|option| option.kind == PermissionOptionKind::RejectAlways)
            })
            .map(|option| option.id.clone())
    }
    .ok_or_else(|| {
        DirectFailure::new(
            "invalid_command",
            "No matching permission option is available.",
            false,
        )
    })?;
    Ok(ClientResponse::Permission {
        request: pending.id.clone(),
        option,
        feedback: None,
    })
}

fn retry_delay_ms(consecutive_failures: u32) -> u64 {
    let exponent = consecutive_failures.saturating_sub(1).min(10);
    MIN_RETRY_DELAY_MS
        .saturating_mul(1_u64 << exponent)
        .min(MAX_RETRY_DELAY_MS)
}

fn iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso8601_utc_from_epoch_secs(secs)
}

fn iso8601_utc_from_epoch_secs(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[tauri::command]
pub(crate) async fn mobile_remote_configure(
    app: AppHandle,
    config: MobileRemoteConfig,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let transport = Arc::new(TauriMobileRemoteTransport::new(app, state.inner().clone()));
    state.mobile_remote.configure(config, transport);
    Ok(())
}

#[tauri::command]
pub(crate) fn mobile_remote_stop(state: State<'_, AppState>) {
    state.mobile_remote.stop();
}

#[tauri::command]
pub(crate) fn mobile_remote_refresh(state: State<'_, AppState>) {
    state.mobile_remote.refresh_now();
}

#[tauri::command]
pub(crate) fn mobile_remote_command_settled(command_id: String, state: State<'_, AppState>) {
    state.mobile_remote.mark_ui_command_settled(&command_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::projection::RunView;
    use agent_core::{
        PermissionOption, PermissionRequestId, RunId, SessionId, ToolCallId,
    };
    use std::collections::VecDeque;

    struct FakeTransport {
        polls: StdMutex<VecDeque<Result<Vec<RemoteCommand>, String>>>,
        acks: StdMutex<Vec<(String, String, Value)>>,
        snapshots: StdMutex<HashMap<String, Snapshot>>,
        cancels: StdMutex<Vec<(String, String)>>,
        steers: StdMutex<Vec<(String, String)>>,
        compacts: StdMutex<Vec<String>>,
        permissions: StdMutex<Vec<(String, ClientResponse)>>,
        ui_commands: StdMutex<Vec<RemoteCommand>>,
        statuses: StdMutex<Vec<(bool, bool)>>,
        preferences: StdMutex<Vec<Value>>,
        upserts: StdMutex<Vec<String>>,
        ack_notify: Arc<Notify>,
        ui_notify: Arc<Notify>,
    }

    impl FakeTransport {
        fn new() -> Self {
            Self {
                polls: StdMutex::new(VecDeque::new()),
                acks: StdMutex::new(Vec::new()),
                snapshots: StdMutex::new(HashMap::new()),
                cancels: StdMutex::new(Vec::new()),
                steers: StdMutex::new(Vec::new()),
                compacts: StdMutex::new(Vec::new()),
                permissions: StdMutex::new(Vec::new()),
                ui_commands: StdMutex::new(Vec::new()),
                statuses: StdMutex::new(Vec::new()),
                preferences: StdMutex::new(Vec::new()),
                upserts: StdMutex::new(Vec::new()),
                ack_notify: Arc::new(Notify::new()),
                ui_notify: Arc::new(Notify::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl MobileRemoteTransport for FakeTransport {
        async fn resolve_identity(&self) -> Result<(String, String), String> {
            Ok(("host-1".into(), "Workstation".into()))
        }

        async fn host_upsert(
            &self,
            host_id: &str,
            _display_name: &str,
            _config: &MobileRemoteConfig,
        ) -> Result<(), String> {
            self.upserts.lock().unwrap().push(host_id.to_string());
            Ok(())
        }

        async fn preferences_get(&self) -> Result<Option<Value>, String> {
            Ok(Some(json!({ "default_approval_policy": "auto", "updated_at": null })))
        }

        async fn command_poll(
            &self,
            _host_id: &str,
            _instance_id: &str,
            _limit: usize,
            _wait_ms: u64,
        ) -> Result<Vec<RemoteCommand>, String> {
            self.polls
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        async fn command_ack(
            &self,
            command_id: &str,
            _host_id: &str,
            _instance_id: &str,
            status: &str,
            response: Value,
        ) -> Result<Option<String>, String> {
            self.acks
                .lock()
                .unwrap()
                .push((command_id.to_string(), status.to_string(), response));
            self.ack_notify.notify_waiters();
            Ok(Some(status.to_string()))
        }

        async fn live_session_snapshot(&self, session_id: &str) -> Option<Snapshot> {
            self.snapshots.lock().unwrap().get(session_id).cloned()
        }

        async fn cancel_run(&self, session_id: &str, run_id: &str) -> Result<(), String> {
            self.cancels
                .lock()
                .unwrap()
                .push((session_id.to_string(), run_id.to_string()));
            Ok(())
        }

        async fn steer_run(&self, session_id: &str, text: &str) -> Result<(), String> {
            self.steers
                .lock()
                .unwrap()
                .push((session_id.to_string(), text.to_string()));
            Ok(())
        }

        async fn compact_session(&self, session_id: &str) -> Result<(), String> {
            self.compacts.lock().unwrap().push(session_id.to_string());
            Ok(())
        }

        async fn respond_permission(
            &self,
            session_id: &str,
            response: ClientResponse,
        ) -> Result<(), String> {
            self.permissions
                .lock()
                .unwrap()
                .push((session_id.to_string(), response));
            Ok(())
        }

        fn emit_status(&self, registration_failed: bool, polling_failed: bool) {
            self.statuses
                .lock()
                .unwrap()
                .push((registration_failed, polling_failed));
        }

        fn emit_preferences(&self, prefs: Value) {
            self.preferences.lock().unwrap().push(prefs);
        }

        fn emit_ui_command(&self, _host_id: &str, _instance_id: &str, command: RemoteCommand) {
            self.ui_commands.lock().unwrap().push(command);
            self.ui_notify.notify_waiters();
        }
    }

    fn cmd(command_id: &str, desktop_id: Option<&str>, command_type: &str, request: Value) -> RemoteCommand {
        RemoteCommand {
            command_id: command_id.into(),
            host_id: "host-1".into(),
            project_id: Some("local:%2Ftmp".into()),
            desktop_id: desktop_id.map(str::to_string),
            command_type: command_type.into(),
            request,
            status: "delivered".into(),
            extra: serde_json::Map::new(),
        }
    }

    fn running_snapshot(session_id: &str, run_id: &str) -> Snapshot {
        let mut s = Snapshot::new();
        s.session = Some(SessionId::new(session_id));
        s.runs.insert(
            RunId::new(run_id),
            RunView {
                id: RunId::new(run_id),
                status: RunStatus::Running,
                usage: None,
                outcome: None,
                checkpoint: None,
            },
        );
        s
    }

    fn sample_config(account: &str) -> MobileRemoteConfig {
        MobileRemoteConfig {
            account_scope: account.into(),
            projects: vec![],
            models: vec![],
            capabilities: vec!["cancel_run".into(), "steer_run".into()],
            protocol_version: 2,
            os: Some("macOS".into()),
        }
    }

    #[test]
    fn epoch_utc_formatting_matches_iso8601() {
        assert_eq!(iso8601_utc_from_epoch_secs(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc_from_epoch_secs(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[tokio::test]
    async fn direct_cancel_run_executes_against_live_session_without_ui_handoff() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        transport
            .snapshots
            .lock()
            .unwrap()
            .insert("conv-1".into(), running_snapshot("conv-1", "run-1"));
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-cancel",
            Some("conv-1"),
            "cancel_run",
            json!({ "run_id": "run-1" }),
        )]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.acks.lock().unwrap().len() < 2 {
                transport.ack_notify.notified().await;
            }
        })
        .await
        .unwrap();
        host.stop();

        assert_eq!(
            transport.cancels.lock().unwrap().as_slice(),
            [("conv-1".to_string(), "run-1".to_string())]
        );
        assert!(transport.ui_commands.lock().unwrap().is_empty());
        let acks = transport.acks.lock().unwrap();
        assert_eq!(acks[0].1, "accepted");
        assert_eq!(acks[1].1, "completed");
    }

    #[tokio::test]
    async fn direct_cancel_run_rejects_stale_run_without_ui_handoff() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        let mut settled = running_snapshot("conv-1", "run-1");
        settled.runs.get_mut(&RunId::new("run-1")).unwrap().status = RunStatus::Done;
        transport
            .snapshots
            .lock()
            .unwrap()
            .insert("conv-1".into(), settled);
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-stale",
            Some("conv-1"),
            "cancel_run",
            json!({ "run_id": "run-1" }),
        )]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.acks.lock().unwrap().len() < 2 {
                transport.ack_notify.notified().await;
            }
        })
        .await
        .unwrap();
        host.stop();

        assert!(transport.cancels.lock().unwrap().is_empty());
        let acks = transport.acks.lock().unwrap();
        assert_eq!(acks[1].1, "failed");
        assert_eq!(acks[1].2["error_code"], "stale_run");
    }

    #[tokio::test]
    async fn direct_steer_run_executes_against_live_session() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        transport
            .snapshots
            .lock()
            .unwrap()
            .insert("conv-1".into(), running_snapshot("conv-1", "run-1"));
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-steer",
            Some("conv-1"),
            "steer_run",
            json!({ "run_id": "run-1", "text": "use postgres instead" }),
        )]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.acks.lock().unwrap().len() < 2 {
                transport.ack_notify.notified().await;
            }
        })
        .await
        .unwrap();
        host.stop();

        assert_eq!(
            transport.steers.lock().unwrap().as_slice(),
            [("conv-1".to_string(), "use postgres instead".to_string())]
        );
        assert!(transport.ui_commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn busy_live_session_defers_send_message_and_compact_without_acking() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        transport
            .snapshots
            .lock()
            .unwrap()
            .insert("conv-1".into(), running_snapshot("conv-1", "run-1"));
        transport.polls.lock().unwrap().push_back(Ok(vec![
            cmd("cmd-send", Some("conv-1"), "send_message", json!({ "text": "follow up" })),
            cmd("cmd-compact", Some("conv-1"), "compact_conversation", json!({})),
        ]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::sleep(Duration::from_millis(80)).await;
        host.stop();

        assert!(transport.acks.lock().unwrap().is_empty());
        assert!(transport.ui_commands.lock().unwrap().is_empty());
        assert!(transport.compacts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn direct_resolve_permission_matches_approved_option_and_acks_completed() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        let mut snap = running_snapshot("conv-1", "run-1");
        snap.timeline.push(TimelineItem::ToolCall {
            id: ToolCallId::new("tc-1"),
            run: Some(RunId::new("run-1")),
        });
        snap.pending_permission = Some(PermissionRequest {
            id: PermissionRequestId::new("perm-1"),
            session: SessionId::new("conv-1"),
            tool_call: Some(ToolCallId::new("tc-1")),
            title: "Run shell?".into(),
            options: vec![
                PermissionOption {
                    id: "opt-always".into(),
                    label: "Always".into(),
                    kind: PermissionOptionKind::AllowAlways,
                },
                PermissionOption {
                    id: "opt-once".into(),
                    label: "Once".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
            ],
            detail: None,
            risk: None,
            reason: None,
        });
        transport
            .snapshots
            .lock()
            .unwrap()
            .insert("conv-1".into(), snap);
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-perm",
            Some("conv-1"),
            "resolve_permission",
            json!({ "action_id": "perm-1", "run_id": "run-1", "approved": true }),
        )]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.acks.lock().unwrap().len() < 2 {
                transport.ack_notify.notified().await;
            }
        })
        .await
        .unwrap();
        host.stop();

        let perms = transport.permissions.lock().unwrap();
        assert_eq!(perms.len(), 1);
        assert_eq!(perms[0].0, "conv-1");
        assert!(matches!(
            &perms[0].1,
            ClientResponse::Permission { request, option, feedback: None }
                if request == &PermissionRequestId::new("perm-1") && option == "opt-once"
        ));
    }

    #[tokio::test]
    async fn cold_session_and_start_session_hand_off_to_ui_and_dedupe_until_settled() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let transport = Arc::new(FakeTransport::new());
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-start",
            None,
            "start_session",
            json!({ "text": "hello" }),
        )]));
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-start",
            None,
            "start_session",
            json!({ "text": "hello" }),
        )]));

        host.configure(sample_config("acc-1"), transport.clone());
        tokio::time::timeout(Duration::from_secs(2), transport.ui_notify.notified())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(transport.ui_commands.lock().unwrap().len(), 1);

        host.mark_ui_command_settled("cmd-start");
        transport.polls.lock().unwrap().push_back(Ok(vec![cmd(
            "cmd-start",
            None,
            "start_session",
            json!({ "text": "hello" }),
        )]));
        host.refresh_now();
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.ui_commands.lock().unwrap().len() < 2 {
                transport.ui_notify.notified().await;
            }
        })
        .await
        .unwrap();
        host.stop();
    }

    #[tokio::test]
    async fn stop_and_reconfigure_fence_previous_generation_tasks() {
        let host = MobileRemoteHost::with_poll_wait_ms(0);
        let first = Arc::new(FakeTransport::new());
        let second = Arc::new(FakeTransport::new());

        host.configure(sample_config("acc-1"), first.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        host.stop();
        let polls_after_stop = first.upserts.lock().unwrap().len();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(first.upserts.lock().unwrap().len(), polls_after_stop);

        host.configure(sample_config("acc-2"), second.clone());
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!second.upserts.lock().unwrap().is_empty());
        host.stop();
    }
}
