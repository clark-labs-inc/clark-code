use std::time::Duration;

use agent_core::{AgentEvent, ContentBlock, ToolCallPatch, ToolStatus};
use futures::{Stream, StreamExt};
use tokio::time::{timeout_at, Instant};

pub(super) const MAX_EVENT_BATCH: usize = 64;
pub(super) const EVENT_BATCH_WINDOW: Duration = Duration::from_millis(16);

/// Collect one bounded provider batch.
///
/// `ready_chunks` flushes as soon as the currently-ready queue is empty, which
/// turns a token stream into one SQLite transaction, full snapshot clone, and
/// WebView IPC payload per network frame. Waiting for at most one display frame
/// keeps the write-before-render durability boundary while amortizing that
/// fixed work. Terminal events still flush with the batch that contains them.
pub(super) async fn next_event_batch<S>(stream: &mut S) -> Option<Vec<AgentEvent>>
where
    S: Stream<Item = AgentEvent> + Unpin,
{
    let first = stream.next().await?;
    let mut events = Vec::with_capacity(MAX_EVENT_BATCH);
    events.push(first);
    let deadline = Instant::now() + EVENT_BATCH_WINDOW;

    while events.len() < MAX_EVENT_BATCH {
        match timeout_at(deadline, stream.next()).await {
            Ok(Some(event)) => {
                let terminal = matches!(event, AgentEvent::RunFinished { .. });
                events.push(event);
                if terminal {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }

    Some(coalesce_batch(events))
}

fn is_append_content_patch(patch: &ToolCallPatch) -> bool {
    patch.title.is_none()
        && patch.kind.is_none()
        && patch.raw_input.is_none()
        && patch.locations.is_none()
        && patch.progress.is_none()
        && patch.replace_content.is_none()
        && patch.replace_input.is_none()
        && patch.append_input.is_empty()
        && matches!(patch.status, None | Some(ToolStatus::InProgress))
        && !patch.append_content.is_empty()
}

fn append_content_blocks(target: &mut Vec<ContentBlock>, incoming: &[ContentBlock]) {
    for block in incoming {
        match (target.last_mut(), block) {
            (
                Some(ContentBlock::Text { text: existing }),
                ContentBlock::Text { text: addition },
            ) => {
                existing.push_str(addition);
            }
            _ => target.push(block.clone()),
        }
    }
}

fn coalesce_batch(events: Vec<AgentEvent>) -> Vec<AgentEvent> {
    let mut out: Vec<AgentEvent> = Vec::with_capacity(events.len());
    for event in events {
        match (out.last_mut(), &event) {
            (
                Some(AgentEvent::ToolCallUpdate {
                    run: prev_run,
                    id: prev_id,
                    patch: prev_patch,
                }),
                AgentEvent::ToolCallUpdate {
                    run: next_run,
                    id: next_id,
                    patch: next_patch,
                },
            ) if prev_run == next_run
                && prev_id == next_id
                && is_append_content_patch(prev_patch)
                && is_append_content_patch(next_patch) =>
            {
                if prev_patch.status.is_none() {
                    prev_patch.status = next_patch.status;
                }
                append_content_blocks(&mut prev_patch.append_content, &next_patch.append_content);
            }
            _ => out.push(event),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{RunId, RunOutcome, RunStatus};
    use futures::stream;

    fn started(index: usize) -> AgentEvent {
        AgentEvent::RunStarted {
            run: RunId::new(format!("run-{index}")),
        }
    }

    #[tokio::test]
    async fn caps_immediately_ready_events() {
        let mut input = stream::iter((0..MAX_EVENT_BATCH + 5).map(started));
        let first = next_event_batch(&mut input).await.unwrap();
        let second = next_event_batch(&mut input).await.unwrap();
        assert_eq!(first.len(), MAX_EVENT_BATCH);
        assert_eq!(second.len(), 5);
    }

    #[tokio::test]
    async fn terminal_event_flushes_without_consuming_a_later_run() {
        let terminal = AgentEvent::RunFinished {
            run: RunId::new("run-0"),
            outcome: RunOutcome {
                status: RunStatus::Done,
                stop_reason: None,
                error: None,
                failure_kind: None,
                usage: None,
                execution: None,
            },
        };
        let mut input = stream::iter([started(0), terminal, started(1)]);
        let first = next_event_batch(&mut input).await.unwrap();
        let second = next_event_batch(&mut input).await.unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 1);
    }

    #[tokio::test]
    async fn coalesces_consecutive_tool_call_text_deltas_per_tool() {
        use agent_core::ToolCallId;

        let make_update = |id: &str, text: &str, status: Option<ToolStatus>| {
            AgentEvent::ToolCallUpdate {
                run: RunId::new("run-1"),
                id: ToolCallId::new(id),
                patch: ToolCallPatch {
                    status,
                    append_content: vec![ContentBlock::text(text)],
                    ..Default::default()
                },
            }
        };
        let events = vec![
            make_update("call-a", "line 1\r\n", Some(ToolStatus::InProgress)),
            make_update("call-a", "line 2\r\n", Some(ToolStatus::InProgress)),
            make_update("call-a", "\r\n", None),
            make_update("call-b", "other\n", Some(ToolStatus::InProgress)),
            AgentEvent::ToolCallUpdate {
                run: RunId::new("run-1"),
                id: ToolCallId::new("call-a"),
                patch: ToolCallPatch {
                    status: Some(ToolStatus::Completed),
                    replace_content: Some(vec![ContentBlock::text("done")]),
                    ..Default::default()
                },
            },
        ];
        let mut input = stream::iter(events);
        let batch = next_event_batch(&mut input).await.unwrap();
        assert_eq!(batch.len(), 3);
        match &batch[0] {
            AgentEvent::ToolCallUpdate { id, patch, .. } => {
                assert_eq!(id, &ToolCallId::new("call-a"));
                assert_eq!(patch.status, Some(ToolStatus::InProgress));
                assert_eq!(patch.append_content, vec![ContentBlock::text("line 1\r\nline 2\r\n\r\n")]);
            }
            other => panic!("unexpected first event: {other:?}"),
        }
        assert!(matches!(&batch[1], AgentEvent::ToolCallUpdate { id, .. } if id == &ToolCallId::new("call-b")));
        assert!(matches!(&batch[2], AgentEvent::ToolCallUpdate { id, patch, .. } if id == &ToolCallId::new("call-a") && patch.status == Some(ToolStatus::Completed)));
    }
}
