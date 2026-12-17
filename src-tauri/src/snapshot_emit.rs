//! The single boundary where a session projection crosses into the WebView.
//!
//! Full snapshots carry a monotonic `seq` so incremental `SnapshotDelta`
//! frames can follow using `agent_core::projection::diff_timeline_after_apply`.

use agent_core::projection::SnapshotDelta;
use agent_core::Snapshot;
use serde::Serialize;
use tauri::AppHandle;

pub(crate) const SNAPSHOT_EVENT: &str = "snapshot";
pub(crate) const SNAPSHOT_DELTA_EVENT: &str = "snapshot-delta";

#[derive(Clone, Serialize)]
pub(crate) struct SnapshotFrame<'a> {
    pub seq: u64,
    pub snapshot: &'a Snapshot,
}

/// Publish one full session projection to the WebView.
#[cfg(not(feature = "perf-profiling"))]
pub(crate) fn emit_snapshot(app: &AppHandle, seq: u64, snapshot: &Snapshot) {
    use tauri::Emitter;

    let _ = app.emit(SNAPSHOT_EVENT, SnapshotFrame { seq, snapshot });
}

/// Publish one incremental delta to the WebView.
#[cfg(not(feature = "perf-profiling"))]
pub(crate) fn emit_snapshot_delta(app: &AppHandle, delta: &SnapshotDelta) {
    use tauri::Emitter;

    let _ = app.emit(SNAPSHOT_DELTA_EVENT, delta);
}

/// Publish one session projection, recording what it cost to do so.
#[cfg(feature = "perf-profiling")]
pub(crate) fn emit_snapshot(app: &AppHandle, seq: u64, snapshot: &Snapshot) {
    crate::perf::emit_snapshot_instrumented(app, seq, snapshot);
}

/// Publish one incremental delta, recording what it cost to do so.
#[cfg(feature = "perf-profiling")]
pub(crate) fn emit_snapshot_delta(app: &AppHandle, delta: &SnapshotDelta) {
    crate::perf::emit_snapshot_delta_instrumented(app, delta);
}
