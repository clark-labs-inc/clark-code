use std::time::Duration;

use agent_core::{AgentEvent, ContentBlock};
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
                && prev_patch.is_ephemeral_stream_delta()
                && next_patch.is_ephemeral_stream_delta() =>
            {
                if prev_patch.status.is_none() {
                    prev_patch.status = next_patch.status;
                }
                append_content_blocks(&mut prev_patch.append_content, &next_patch.append_content);
            }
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
                && prev_patch.is_ephemeral_input_delta()
                && next_patch.is_ephemeral_input_delta() =>
            {
                if prev_patch.status.is_none() {
                    prev_patch.status = next_patch.status;
                }
                prev_patch.append_input.push_str(&next_patch.append_input);
            }
            (
                Some(AgentEvent::MessageChunk {
                    run: prev_run,
                    role: prev_role,
                    delta: ContentBlock::Text { text: existing },
                }),
                AgentEvent::MessageChunk {
                    run: next_run,
                    role: next_role,
                    delta: ContentBlock::Text { text: addition },
                },
            ) if prev_run == next_run && prev_role == next_role => {
                existing.push_str(addition);
            }
            (
                Some(AgentEvent::MessageChunk {
                    run: prev_run,
                    role: prev_role,
                    delta: ContentBlock::Thinking { text: existing },
                }),
                AgentEvent::MessageChunk {
                    run: next_run,
                    role: next_role,
                    delta: ContentBlock::Thinking { text: addition },
                },
            ) if prev_run == next_run && prev_role == next_role => {
                existing.push_str(addition);
            }
            (
                Some(AgentEvent::FanOut {
                    run: prev_run,
                    parent: prev_parent,
                    agent: prev_agent,
                }),
                AgentEvent::FanOut {
                    run: next_run,
                    parent: next_parent,
                    agent: next_agent,
                },
            ) if prev_run == next_run
                && prev_parent == next_parent
                && prev_agent.id == next_agent.id =>
            {
                *prev_agent = next_agent.clone();
            }
            _ => out.push(event),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{
        FanOutAgent, FanOutStatus, Role, RunId, RunOutcome, RunStatus, ToolCallId, ToolCallPatch,
        ToolStatus,
    };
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

    #[tokio::test]
    async fn coalesces_message_chunks_input_deltas_and_fan_out_updates() {
        let run = RunId::new("run-1");
        let tool_id = ToolCallId::new("call-write");
        let parent_id = ToolCallId::new("map-1");

        let events = vec![
            AgentEvent::MessageChunk {
                run: run.clone(),
                role: Role::Agent,
                delta: ContentBlock::thinking("think 1 "),
            },
            AgentEvent::MessageChunk {
                run: run.clone(),
                role: Role::Agent,
                delta: ContentBlock::thinking("think 2"),
            },
            AgentEvent::MessageChunk {
                run: run.clone(),
                role: Role::Agent,
                delta: ContentBlock::text("hello "),
            },
            AgentEvent::MessageChunk {
                run: run.clone(),
                role: Role::Agent,
                delta: ContentBlock::text("world"),
            },
            AgentEvent::ToolCallUpdate {
                run: run.clone(),
                id: tool_id.clone(),
                patch: ToolCallPatch {
                    append_input: "{\"a\":".into(),
                    ..Default::default()
                },
            },
            AgentEvent::ToolCallUpdate {
                run: run.clone(),
                id: tool_id.clone(),
                patch: ToolCallPatch {
                    status: Some(ToolStatus::InProgress),
                    append_input: "1}".into(),
                    ..Default::default()
                },
            },
            AgentEvent::FanOut {
                run: run.clone(),
                parent: parent_id.clone(),
                agent: FanOutAgent {
                    id: "worker-1".into(),
                    label: "r1".into(),
                    status: FanOutStatus::Running,
                    objective: None,
                    activity: Some("step 1".into()),
                    result: None,
                    attempt: None,
                    started_at_ms: None,
                    updated_at_ms: None,
                },
            },
            AgentEvent::FanOut {
                run: run.clone(),
                parent: parent_id.clone(),
                agent: FanOutAgent {
                    id: "worker-1".into(),
                    label: "r1".into(),
                    status: FanOutStatus::Done,
                    objective: None,
                    activity: Some("done".into()),
                    result: Some("ok".into()),
                    attempt: None,
                    started_at_ms: None,
                    updated_at_ms: None,
                },
            },
        ];

        let mut input = stream::iter(events);
        let batch = next_event_batch(&mut input).await.unwrap();
        assert_eq!(batch.len(), 4);
        assert!(matches!(
            &batch[0],
            AgentEvent::MessageChunk {
                delta: ContentBlock::Thinking { text },
                ..
            } if text == "think 1 think 2"
        ));
        assert!(matches!(
            &batch[1],
            AgentEvent::MessageChunk {
                delta: ContentBlock::Text { text },
                ..
            } if text == "hello world"
        ));
        assert!(matches!(
            &batch[2],
            AgentEvent::ToolCallUpdate {
                patch,
                ..
            } if patch.append_input == "{\"a\":1}" && patch.status == Some(ToolStatus::InProgress)
        ));
        assert!(matches!(
            &batch[3],
            AgentEvent::FanOut {
                agent,
                ..
            } if agent.status == FanOutStatus::Done && agent.result.as_deref() == Some("ok")
        ));
    }
}
