//! Session-owned long-lived shell processes.
//!
//! Local tasks own an isolated process group on this machine. Remote tasks are
//! owned by the durable worker and polled through the same executor abstraction.
//! Both paths preserve complete captured output and share stdin, kill, and
//! registry limits.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio_util::sync::CancellationToken;

use crate::exec::Executor;

const MAX_TASKS: usize = 32;

#[derive(Default)]
struct OutputBuffer {
    bytes: Vec<u8>,
}

impl OutputBuffer {
    fn append(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn render(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

enum Backend {
    Local {
        pid: Option<u32>,
        stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
        _process_fence: exec_core::ProcessFence,
    },
    Remote {
        executor: Arc<dyn Executor>,
        process_id: String,
        cursor: Arc<AtomicU64>,
        poll_lock: Arc<tokio::sync::Mutex<()>>,
    },
}

struct Entry {
    ordinal: u64,
    command: String,
    backend: Backend,
    output: Arc<Mutex<OutputBuffer>>,
    /// `None` while running; `Some(exit_code)` after completion.
    exit_code: Arc<Mutex<Option<Option<i32>>>>,
    error: Arc<Mutex<Option<String>>>,
    /// True after the agent explicitly waited for process completion. A wait
    /// timeout must not sever that ownership: provider recovery can still wait
    /// for and surface the eventual terminal receipt.
    awaiting_completion: bool,
}

#[derive(Default)]
pub struct BackgroundTasks {
    next_id: AtomicU64,
    tasks: Mutex<HashMap<String, Entry>>,
}

#[derive(Clone, Debug)]
pub struct TaskStatus {
    pub command: String,
    pub output: String,
    pub exit_code: Option<Option<i32>>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskWaitOutcome {
    Ready,
    Finished,
    TimedOut,
}

pub struct TaskWaitResult {
    pub outcome: TaskWaitOutcome,
    pub status: TaskStatus,
    pub waited: Duration,
}

impl BackgroundTasks {
    pub async fn spawn(
        &self,
        executor: Arc<dyn Executor>,
        command: String,
        cwd: &Path,
    ) -> Result<String, String> {
        self.make_room()?;
        let ordinal = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("bg-{ordinal}");
        let output = Arc::new(Mutex::new(OutputBuffer::default()));
        let exit_code = Arc::new(Mutex::new(None));
        let error = Arc::new(Mutex::new(None));

        let backend = if executor.is_local() {
            let process = executor.prepare_process(exec_core::ProcessSpec::shell(&command, cwd))?;
            let mut child =
                exec_core::spawn_process(&process, Stdio::piped(), Stdio::piped(), Stdio::piped())?;
            let pid = child.id();
            let process_fence = exec_core::ProcessFence::attach(pid);
            let stdin = Arc::new(tokio::sync::Mutex::new(child.stdin.take()));
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let reader_output = output.clone();
            let waiter_exit = exit_code.clone();
            let waiter_error = error.clone();
            tokio::spawn(async move {
                let mut readers = Vec::new();
                if let Some(stream) = stdout {
                    readers.push(tokio::spawn(read_into(stream, reader_output.clone())));
                }
                if let Some(stream) = stderr {
                    readers.push(tokio::spawn(read_into(stream, reader_output.clone())));
                }
                let outcome = child.wait().await;
                for mut reader in readers {
                    if tokio::time::timeout(Duration::from_millis(200), &mut reader)
                        .await
                        .is_err()
                    {
                        reader.abort();
                    }
                }
                match outcome {
                    Ok(status) => *waiter_exit.lock().unwrap() = Some(status.code()),
                    Err(failure) => {
                        *waiter_error.lock().unwrap() = Some(failure.to_string());
                        *waiter_exit.lock().unwrap() = Some(None);
                    }
                }
            });
            Backend::Local {
                pid,
                stdin,
                _process_fence: process_fence,
            }
        } else {
            let process_id = executor.background_start(&command, cwd).await?;
            Backend::Remote {
                executor,
                process_id,
                cursor: Arc::new(AtomicU64::new(0)),
                poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            }
        };

        self.tasks.lock().unwrap().insert(
            id.clone(),
            Entry {
                ordinal,
                command,
                backend,
                output,
                exit_code,
                error,
                awaiting_completion: false,
            },
        );
        Ok(id)
    }

    fn make_room(&self) -> Result<(), String> {
        let mut tasks = self.tasks.lock().unwrap();
        if tasks.len() < MAX_TASKS {
            return Ok(());
        }
        let oldest_finished = tasks
            .iter()
            .filter(|(_, entry)| entry.exit_code.lock().unwrap().is_some())
            .min_by_key(|(_, entry)| entry.ordinal)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest_finished {
            tasks.remove(&id);
            Ok(())
        } else {
            Err(format!(
                "too many running background tasks (maximum {MAX_TASKS})"
            ))
        }
    }

    pub async fn status(&self, id: &str) -> Option<TaskStatus> {
        let remote = {
            let tasks = self.tasks.lock().unwrap();
            let entry = tasks.get(id)?;
            match &entry.backend {
                Backend::Remote {
                    executor,
                    process_id,
                    cursor,
                    poll_lock,
                } if entry.exit_code.lock().unwrap().is_none() => Some((
                    executor.clone(),
                    process_id.clone(),
                    cursor.clone(),
                    poll_lock.clone(),
                    entry.output.clone(),
                    entry.exit_code.clone(),
                    entry.error.clone(),
                )),
                _ => None,
            }
        };
        if let Some((executor, process_id, cursor, poll_lock, output, exit_code, error)) = remote {
            let _poll_guard = poll_lock.lock().await;
            if exit_code.lock().unwrap().is_none() {
                let after = cursor.load(Ordering::SeqCst);
                match executor.background_status(&process_id, after).await {
                    Ok(status) => {
                        {
                            let mut buffer = output.lock().unwrap();
                            for chunk in status.output {
                                buffer.append(&chunk.data);
                            }
                        }
                        cursor.store(status.cursor, Ordering::SeqCst);
                        if status.truncated {
                            *error.lock().unwrap() = Some(
                                "remote background output exceeded the host retention boundary; complete output is unavailable"
                                    .into(),
                            );
                        } else {
                            *error.lock().unwrap() = status.error;
                        }
                        if let Some(code) = status.exit_code {
                            *exit_code.lock().unwrap() = Some(code);
                        }
                    }
                    Err(failure) => {
                        // Record the transient poll failure without marking the
                        // remote process permanently exited so subsequent polls
                        // can recover once the transport stabilizes.
                        *error.lock().unwrap() = Some(failure);
                    }
                }
            }
        }

        let tasks = self.tasks.lock().unwrap();
        let entry = tasks.get(id)?;
        let command = entry.command.clone();
        let output = entry.output.lock().unwrap().render();
        let exit_code = *entry.exit_code.lock().unwrap();
        let error = entry.error.lock().unwrap().clone();
        Some(TaskStatus {
            command,
            output,
            exit_code,
            error,
        })
    }

    pub async fn list(&self) -> Vec<(String, TaskStatus)> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap()
            .iter()
            .map(|(id, entry)| (entry.ordinal, id.clone()))
            .collect::<Vec<_>>();
        tasks.sort_by_key(|(ordinal, _)| *ordinal);
        let mut statuses = Vec::with_capacity(tasks.len());
        for (_, id) in tasks {
            if let Some(status) = self.status(&id).await {
                statuses.push((id, status));
            }
        }
        statuses
    }

    pub async fn clean_finished(&self) -> Vec<(String, TaskStatus)> {
        let finished = self
            .list()
            .await
            .into_iter()
            .filter(|(_, status)| status.exit_code.is_some())
            .collect::<Vec<_>>();
        let ids = finished
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<std::collections::HashSet<_>>();
        self.tasks
            .lock()
            .unwrap()
            .retain(|id, _| !ids.contains(id.as_str()));
        finished
    }

    pub async fn wait(
        &self,
        id: &str,
        output_contains: Option<&str>,
        timeout: Duration,
        poll_interval: Duration,
        cancel: &CancellationToken,
    ) -> Result<TaskWaitResult, String> {
        if output_contains.is_none() {
            let mut tasks = self.tasks.lock().unwrap();
            let entry = tasks
                .get_mut(id)
                .ok_or_else(|| format!("no background task `{id}`"))?;
            entry.awaiting_completion = true;
        }
        let started = tokio::time::Instant::now();
        loop {
            let status = self
                .status(id)
                .await
                .ok_or_else(|| format!("no background task `{id}`"))?;
            if output_contains.is_some_and(|marker| status.output.contains(marker)) {
                return Ok(TaskWaitResult {
                    outcome: TaskWaitOutcome::Ready,
                    status,
                    waited: started.elapsed(),
                });
            }
            if status.exit_code.is_some() {
                self.acknowledge_completion(id);
                return Ok(TaskWaitResult {
                    outcome: TaskWaitOutcome::Finished,
                    status,
                    waited: started.elapsed(),
                });
            }
            if started.elapsed() >= timeout {
                return Ok(TaskWaitResult {
                    outcome: TaskWaitOutcome::TimedOut,
                    status,
                    waited: started.elapsed(),
                });
            }
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(format!(
                        "cancelled while waiting for `{id}`; the task was not stopped"
                    ));
                }
                _ = tokio::time::sleep(poll_interval) => {}
            }
        }
    }

    pub fn acknowledge_completion(&self, id: &str) {
        if let Some(entry) = self.tasks.lock().unwrap().get_mut(id) {
            entry.awaiting_completion = false;
        }
    }

    /// Wait for a terminal receipt from any still-running task that the agent
    /// explicitly awaited. This keeps transient model recovery attached to the
    /// host-owned command lifecycle instead of finalizing the run while a build
    /// is about to finish. Returned receipts are acknowledged exactly once.
    pub async fn wait_for_awaited_completion(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Vec<(String, TaskStatus)> {
        let started = tokio::time::Instant::now();
        loop {
            let ids = self
                .tasks
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, entry)| entry.awaiting_completion)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return Vec::new();
            }

            let mut completed = Vec::new();
            for id in ids {
                if let Some(status) = self.status(&id).await {
                    if status.exit_code.is_some() {
                        completed.push((id, status));
                    }
                }
            }
            if !completed.is_empty() {
                let completed_ids = completed
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .collect::<std::collections::HashSet<_>>();
                let mut tasks = self.tasks.lock().unwrap();
                for (id, entry) in tasks.iter_mut() {
                    if completed_ids.contains(id.as_str()) {
                        entry.awaiting_completion = false;
                    }
                }
                return completed;
            }
            if started.elapsed() >= timeout {
                return Vec::new();
            }
            tokio::select! {
                _ = cancel.cancelled() => return Vec::new(),
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }

    pub async fn write(&self, id: &str, data: &[u8], close: bool) -> Result<(), String> {
        enum Target {
            Local(Arc<tokio::sync::Mutex<Option<ChildStdin>>>),
            Remote(Arc<dyn Executor>, String),
        }
        let target = {
            let tasks = self.tasks.lock().unwrap();
            let entry = tasks
                .get(id)
                .ok_or_else(|| format!("no background task `{id}`"))?;
            if entry.exit_code.lock().unwrap().is_some() {
                return Err(format!("background task `{id}` has already finished"));
            }
            match &entry.backend {
                Backend::Local { stdin, .. } => Target::Local(stdin.clone()),
                Backend::Remote {
                    executor,
                    process_id,
                    ..
                } => Target::Remote(executor.clone(), process_id.clone()),
            }
        };
        match target {
            Target::Local(stdin) => {
                let mut stdin = stdin.lock().await;
                if !data.is_empty() {
                    stdin
                        .as_mut()
                        .ok_or("background task stdin is closed")?
                        .write_all(data)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                if close {
                    stdin.take();
                }
                Ok(())
            }
            Target::Remote(executor, process_id) => {
                executor.background_write(&process_id, data, close).await
            }
        }
    }

    pub async fn kill(&self, id: &str) -> Result<(), String> {
        enum Target {
            Local(Option<u32>),
            Remote(Arc<dyn Executor>, String),
            Finished,
        }
        let target = {
            let tasks = self.tasks.lock().unwrap();
            let entry = tasks
                .get(id)
                .ok_or_else(|| format!("no background task `{id}`"))?;
            if entry.exit_code.lock().unwrap().is_some() {
                Target::Finished
            } else {
                match &entry.backend {
                    Backend::Local { pid, .. } => Target::Local(*pid),
                    Backend::Remote {
                        executor,
                        process_id,
                        ..
                    } => Target::Remote(executor.clone(), process_id.clone()),
                }
            }
        };
        match target {
            Target::Local(pid) => exec_core::terminate_pid_tree(pid).await,
            Target::Remote(executor, process_id) => executor.background_kill(&process_id).await?,
            Target::Finished => {}
        }
        Ok(())
    }

    pub async fn clear_all(&self) {
        let ids = self
            .tasks
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.kill(&id).await;
        }
        self.tasks.lock().unwrap().clear();
    }
}

async fn read_into<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    output: Arc<Mutex<OutputBuffer>>,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => output.lock().unwrap().append(&chunk[..count]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::LocalExecutor;

    fn platform_command(posix: &'static str, powershell: &'static str) -> String {
        if cfg!(windows) {
            powershell.to_string()
        } else {
            posix.to_string()
        }
    }

    async fn wait_for_finish(tasks: &BackgroundTasks, id: &str) -> TaskStatus {
        let attempts = if cfg!(windows) { 500 } else { 100 };
        for _ in 0..attempts {
            let status = tasks.status(id).await.unwrap();
            if status.exit_code.is_some() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("task {id} never finished");
    }

    #[tokio::test]
    async fn spawns_accepts_input_and_captures_output() {
        let tasks = BackgroundTasks::default();
        let dir = tempfile::tempdir().unwrap();
        let id = tasks
            .spawn(
                Arc::new(LocalExecutor),
                platform_command(
                    "read value; echo got:$value",
                    r#"$value = [Console]::In.ReadLine(); [Console]::Out.Write("got:$value")"#,
                ),
                dir.path(),
            )
            .await
            .unwrap();
        tasks.write(&id, b"hello\n", true).await.unwrap();
        let status = wait_for_finish(&tasks, &id).await;
        assert_eq!(status.exit_code, Some(Some(0)));
        assert!(status.output.contains("got:hello"), "{}", status.output);
    }

    #[tokio::test]
    async fn keeps_complete_output_when_output_is_large() {
        let mut output = OutputBuffer::default();
        output.append(b"HEAD");
        output.append(&vec![b'x'; 512_000]);
        output.append(b"TAIL");
        let rendered = output.render();
        assert!(rendered.starts_with("HEAD"));
        assert!(rendered.ends_with("TAIL"));
        assert_eq!(rendered.len(), 512_008);
        assert!(!rendered.contains("truncated"));
    }

    #[tokio::test]
    async fn finished_status_contains_the_drained_output_tail() {
        let tasks = BackgroundTasks::default();
        let dir = tempfile::tempdir().unwrap();
        let id = tasks
            .spawn(
                Arc::new(LocalExecutor),
                platform_command(
                    "i=0; while [ $i -lt 2000 ]; do echo line-$i; i=$((i+1)); done; echo FINAL",
                    r#"[Console]::Out.Write(("line`n" * 2000) + "FINAL")"#,
                ),
                dir.path(),
            )
            .await
            .unwrap();
        let status = wait_for_finish(&tasks, &id).await;
        assert!(status.output.contains("FINAL"), "{}", status.output);
    }

    #[tokio::test]
    async fn timed_out_completion_wait_preserves_one_terminal_receipt() {
        let tasks = BackgroundTasks::default();
        let dir = tempfile::tempdir().unwrap();
        let id = tasks
            .spawn(
                Arc::new(LocalExecutor),
                platform_command(
                    "sleep 0.08; echo COMPLETE",
                    "Start-Sleep -Milliseconds 80; Write-Output 'COMPLETE'",
                ),
                dir.path(),
            )
            .await
            .unwrap();
        let first_wait = tasks
            .wait(
                &id,
                None,
                Duration::from_millis(5),
                Duration::from_millis(1),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first_wait.outcome, TaskWaitOutcome::TimedOut);

        let receipts = tasks
            .wait_for_awaited_completion(Duration::from_secs(5), &CancellationToken::new())
            .await;
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].0, id);
        assert_eq!(receipts[0].1.exit_code, Some(Some(0)));
        assert!(receipts[0].1.output.contains("COMPLETE"));

        let duplicate = tasks
            .wait_for_awaited_completion(Duration::from_millis(10), &CancellationToken::new())
            .await;
        assert!(duplicate.is_empty());
    }

    #[tokio::test]
    async fn kill_stops_a_process_group() {
        let tasks = BackgroundTasks::default();
        let dir = tempfile::tempdir().unwrap();
        let id = tasks
            .spawn(
                Arc::new(LocalExecutor),
                platform_command("sleep 30", "Start-Sleep -Seconds 30"),
                dir.path(),
            )
            .await
            .unwrap();
        tasks.kill(&id).await.unwrap();
        let status = wait_for_finish(&tasks, &id).await;
        assert!(status.exit_code.is_some());
    }

    #[tokio::test]
    async fn clear_all_kills_and_forgets_tasks() {
        let tasks = BackgroundTasks::default();
        let dir = tempfile::tempdir().unwrap();
        let id = tasks
            .spawn(
                Arc::new(LocalExecutor),
                platform_command("sleep 30", "Start-Sleep -Seconds 30"),
                dir.path(),
            )
            .await
            .unwrap();
        tasks.clear_all().await;
        assert!(tasks.status(&id).await.is_none());
    }
}
