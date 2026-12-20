use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use tokio::sync::oneshot;

/// Default runner kind when `runner.use` is empty or blank.
pub const DEFAULT_RUNNER_KIND: &str = "pi";

/// Default per-run timeout (1 hour) used when `runner.max_run_timeout_ms` is
/// absent from `agent.yaml`. Each extension owns its own 0-handling policy
/// (orchestrator rejects 0 at boot; scheduler silently coerces 0 to this value).
pub const DEFAULT_MAX_RUN_TIMEOUT_MS: u64 = 3_600_000;

pub const AGENT_ISSUE_IDENTIFIER: &str = "AGENT_ISSUE_IDENTIFIER";
pub const AGENT_ISSUE_ID: &str = "AGENT_ISSUE_ID";
pub const AGENT_RUN_ID: &str = "AGENT_RUN_ID";
pub const AGENT_PROJECT_ID: &str = "AGENT_PROJECT_ID";
pub const AGENT_WORKSPACE: &str = "AGENT_WORKSPACE";
pub const AGENT_WORKSPACE_ROOT: &str = "AGENT_WORKSPACE_ROOT";
pub const AGENT_PROMPT: &str = "AGENT_PROMPT";
pub const AGENT_WORKER_PROMPT: &str = "AGENT_WORKER_PROMPT";
pub const AGENT_MODEL: &str = "AGENT_MODEL";
pub const AGENT_WORKER_MODEL: &str = "AGENT_WORKER_MODEL";
pub const AGENT_SESSION_DIR: &str = "AGENT_SESSION_DIR";

/// How an attempt finished, from the orchestrator's point of view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExitKind {
    /// Process exited with code 0.
    Normal,
    /// Non-zero exit, killed by signal, or timed out. Carries the OS exit code
    /// when the process exited on its own (non-zero status), or `None` when
    /// killed by signal, timed out, or the wait call failed.
    Abnormal(Option<i32>),
    /// The runner was interrupted by an orchestrator-level condition.
    Interrupted { reason: &'static str },
}

/// Why the orchestrator asked to kill a running child.
pub enum KillReason {
    Timeout,
    OperatorStop,
    Reconcile,
}

/// A turn-capable runner reports this when the child has paused at a turn
/// boundary: all in-flight work is paused, the child is idle, and it is awaiting
/// a `TurnDecision`. The runner MUST keep honoring its kill channel while idle,
/// and MUST still resolve `done` with the appropriate `ExitKind` if the child
/// dies on its own at any point.
#[derive(Debug)]
pub struct TurnEnded;

/// The orchestrator's reply to a `TurnEnded`. The issue tracker is the state
/// machine: the orchestrator re-reads the issue and decides whether the same
/// live session takes another turn or shuts down.
#[derive(Debug)]
pub enum TurnDecision {
    /// Feed `prompt` as the next turn into the same live session.
    Continue { prompt: String },
    /// Shut down gracefully and resolve `done` with `ExitKind::Normal`.
    Finish,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NormalizedOutputEvent {
    pub stream: String,
    pub row_type: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LogRow {
    pub row_type: String,
    pub text: String,
}

/// Parameters for spawning one agent run.
#[non_exhaustive]
pub struct SpawnParams<'a> {
    pub command: &'a str,
    /// Runner kind (e.g. "pi", "codex"). Selects which backend is used.
    pub runner_kind: &'a str,
    /// Model override; passed to runners that support a model flag.
    pub model: Option<String>,
    /// Model provider override (e.g. "openai", "anthropic"); forwarded to pi runner as `--provider`.
    pub provider: Option<String>,
    /// Canonical reasoning level on the scale `none | minimal | low | medium |
    /// high | xhigh`. Forwarded per-runner: pi `--thinking` (none→off), codex
    /// `-c model_reasoning_effort=<level>`. Already
    /// validated against the runner's supported subset before dispatch.
    pub thinking: Option<String>,
    /// Agent identity/system prompt for runners that support a separate system
    /// prompt channel. Empty/absent preserves legacy prompt-only behavior.
    pub system_prompt: Option<String>,
    /// `runner.max_tool_calls` from `agent.yaml`; only the builtin runner
    /// honors it (`None` = its default).
    pub max_tool_calls: Option<u32>,
    pub workspace: &'a Path,
    pub workspace_root: &'a Path,
    pub agent_root: &'a Path,
    pub prompt: String,
    pub issue_id: String,
    /// SQLite run_id for this dispatch attempt. Used to tag event rows.
    pub run_id: String,
    pub max_run_timeout_ms: u64,
    /// When set, the runner advertises the host MCP bridge to its backend so the
    /// agent can call host-registered extension tools. Carries the command +
    /// args the backend should spawn to reach the bridge (the host binary's
    /// `__mcp-bridge --dir <agent>` invocation).
    pub host_tool_bridge: Option<HostToolBridge>,
    pub events: Arc<dyn RunnerEventSink>,
    pub store: Arc<dyn RunnerEventStore>,
    pub last_event_at: Arc<Mutex<DateTime<Utc>>>,
}

pub struct SpawnParamsBuilder<'a> {
    command: &'a str,
    runner_kind: &'a str,
    workspace: &'a Path,
    workspace_root: &'a Path,
    agent_root: &'a Path,
    prompt: String,
    issue_id: String,
    run_id: String,
    max_run_timeout_ms: u64,
    events: Arc<dyn RunnerEventSink>,
    store: Arc<dyn RunnerEventStore>,
    last_event_at: Arc<Mutex<DateTime<Utc>>>,
    model: Option<String>,
    provider: Option<String>,
    thinking: Option<String>,
    system_prompt: Option<String>,
    max_tool_calls: Option<u32>,
    host_tool_bridge: Option<HostToolBridge>,
}

/// How a runner reaches the host MCP bridge: the command to spawn and its args.
/// The backend launches this as its MCP server over stdio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostToolBridge {
    pub command: String,
    pub args: Vec<String>,
}

impl<'a> SpawnParams<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn builder(
        command: &'a str,
        runner_kind: &'a str,
        workspace: &'a Path,
        workspace_root: &'a Path,
        agent_root: &'a Path,
        prompt: String,
        issue_id: String,
        run_id: String,
        max_run_timeout_ms: u64,
        events: Arc<dyn RunnerEventSink>,
        store: Arc<dyn RunnerEventStore>,
        last_event_at: Arc<Mutex<DateTime<Utc>>>,
    ) -> SpawnParamsBuilder<'a> {
        SpawnParamsBuilder {
            command,
            runner_kind,
            workspace,
            workspace_root,
            agent_root,
            prompt,
            issue_id,
            run_id,
            max_run_timeout_ms,
            events,
            store,
            last_event_at,
            model: None,
            provider: None,
            thinking: None,
            system_prompt: None,
            max_tool_calls: None,
            host_tool_bridge: None,
        }
    }
}

impl<'a> SpawnParamsBuilder<'a> {
    pub fn model(mut self, value: Option<String>) -> Self {
        self.model = value;
        self
    }

    pub fn provider(mut self, value: Option<String>) -> Self {
        self.provider = value;
        self
    }

    pub fn thinking(mut self, value: Option<String>) -> Self {
        self.thinking = value;
        self
    }

    pub fn system_prompt(mut self, value: Option<String>) -> Self {
        self.system_prompt = value;
        self
    }

    pub fn max_tool_calls(mut self, value: Option<u32>) -> Self {
        self.max_tool_calls = value;
        self
    }

    pub fn host_tool_bridge(mut self, value: Option<HostToolBridge>) -> Self {
        self.host_tool_bridge = value;
        self
    }

    pub fn build(self) -> SpawnParams<'a> {
        SpawnParams {
            command: self.command,
            runner_kind: self.runner_kind,
            model: self.model,
            provider: self.provider,
            thinking: self.thinking,
            system_prompt: self.system_prompt,
            max_tool_calls: self.max_tool_calls,
            workspace: self.workspace,
            workspace_root: self.workspace_root,
            agent_root: self.agent_root,
            prompt: self.prompt,
            issue_id: self.issue_id,
            run_id: self.run_id,
            max_run_timeout_ms: self.max_run_timeout_ms,
            host_tool_bridge: self.host_tool_bridge,
            events: self.events,
            store: self.store,
            last_event_at: self.last_event_at,
        }
    }
}

pub trait RunnerEventSink: Send + Sync {
    fn push(&self, line: String);
}

pub trait RunnerEventStore: Send + Sync {
    fn insert_event(
        &self,
        run_id: Option<&str>,
        issue_identifier: &str,
        kind: &'static str,
        payload: &str,
        ts: DateTime<Utc>,
    );
}

pub trait Runner: Send + Sync {
    /// Whether this runner consumes [`SpawnParams::system_prompt`] through a
    /// dedicated system/identity channel. Runners that return false must receive
    /// identity context in the normal prompt text if callers need it delivered.
    fn supports_system_prompt(&self) -> bool {
        false
    }

    fn spawn<'a>(
        &self,
        params: SpawnParams<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<RunnerHandle>> + Send + 'a>,
    >;
}

/// Handle to a running child. Owns the kill channel and the supervising task's
/// join handle. `wait` / `request_kill` consume the handle; the orchestrator
/// stores it via `Option::take`.
///
/// A turn-capable runner (one constructed via [`RunnerHandle::with_turns`])
/// additionally exposes a turn-boundary channel pair: the runner sends a
/// [`TurnEnded`] when the child goes idle awaiting a decision, and the
/// orchestrator replies with a [`TurnDecision`]. Runners that opt out (the
/// default [`RunnerHandle::new`]) report `supports_turns() == false`; the
/// orchestrator never polls or signals them and they behave exactly as before.
pub struct RunnerHandle {
    pub pid: u32,
    kill_tx: oneshot::Sender<KillReason>,
    done: tokio::task::JoinHandle<ExitKind>,
    supervision: tokio::task::AbortHandle,
    /// Turn boundaries reported by the runner (turn-capable runners only).
    ended_rx: Option<tokio::sync::mpsc::UnboundedReceiver<TurnEnded>>,
    /// Decisions the orchestrator feeds back at each boundary.
    decision_tx: Option<tokio::sync::mpsc::UnboundedSender<TurnDecision>>,
}

impl RunnerHandle {
    /// Construct a turn-opt-out handle: `supports_turns()` is false and the
    /// orchestrator drives it exactly as today (exit = attempt over).
    pub fn new(
        pid: u32,
        kill_tx: oneshot::Sender<KillReason>,
        done: tokio::task::JoinHandle<ExitKind>,
    ) -> Self {
        Self {
            pid,
            kill_tx,
            supervision: done.abort_handle(),
            done,
            ended_rx: None,
            decision_tx: None,
        }
    }

    /// Construct a turn-capable handle. The runner sends a [`TurnEnded`] on
    /// `ended_rx` each time the child parks at a turn boundary (idle, awaiting a
    /// decision), and reads the orchestrator's reply from `decision_tx`:
    /// `Continue` feeds the prompt as the next turn into the same live session;
    /// `Finish` shuts the session down gracefully (resolving `done` with
    /// `ExitKind::Normal`). The runner MUST still honor the kill channel while
    /// idle and still resolve `done` if the child dies on its own.
    pub fn with_turns(
        pid: u32,
        kill_tx: oneshot::Sender<KillReason>,
        done: tokio::task::JoinHandle<ExitKind>,
        ended_rx: tokio::sync::mpsc::UnboundedReceiver<TurnEnded>,
        decision_tx: tokio::sync::mpsc::UnboundedSender<TurnDecision>,
    ) -> Self {
        Self {
            pid,
            kill_tx,
            supervision: done.abort_handle(),
            done,
            ended_rx: Some(ended_rx),
            decision_tx: Some(decision_tx),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Non-consuming completion check so the orchestrator can poll a stored
    /// handle each tick, then `take()` + `wait()` to collect the `ExitKind`.
    /// Observes runner supervision independently of exit hooks.
    pub fn is_finished(&self) -> bool {
        self.supervision.is_finished()
    }

    /// Whether this handle was constructed turn-capable. Turn-opt-out handles
    /// (`new`) return false; the orchestrator skips turn polling for them.
    pub fn supports_turns(&self) -> bool {
        self.ended_rx.is_some()
    }

    /// Non-blocking drain of one pending [`TurnEnded`]. Returns true if a turn
    /// boundary was observed (the orchestrator polls this each tick). Always
    /// false for turn-opt-out handles. Drains any queued boundaries to the most
    /// recent so a single tick observes at most one decision point.
    pub fn try_recv_turn_ended(&mut self) -> bool {
        let Some(rx) = self.ended_rx.as_mut() else {
            return false;
        };
        let mut seen = false;
        while rx.try_recv().is_ok() {
            seen = true;
        }
        seen
    }

    /// Reply to a turn boundary. A send error means the child already died; that
    /// is fine — `collect_finished` classifies the exit on the next pass.
    pub fn send_turn_decision(&self, decision: TurnDecision) {
        if let Some(tx) = &self.decision_tx {
            let _ = tx.send(decision);
        }
    }

    /// Run a short hook when supervision ends, even if the handle is dropped.
    /// The hook should schedule any blocking work separately.
    pub fn on_exit(mut self, hook: impl FnOnce() + Send + 'static) -> Self {
        let done = self.done;
        self.done = tokio::spawn(async move {
            let exit = done.await.unwrap_or(ExitKind::Abnormal(None));
            hook();
            exit
        });
        self
    }

    /// Await the run to completion and return its classified exit.
    pub async fn wait(self) -> ExitKind {
        self.done.await.unwrap_or(ExitKind::Abnormal(None))
    }

    /// Ask the supervising task to terminate the child for the given reason.
    pub fn request_kill(self, why: KillReason) {
        let _ = self.kill_tx.send(why);
        drop(self.done);
    }

    pub async fn request_kill_and_wait(self, why: KillReason) -> ExitKind {
        let Self { kill_tx, done, .. } = self;
        let _ = kill_tx.send(why);
        done.await.unwrap_or(ExitKind::Abnormal(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn attaching_hook_preserves_already_finished_supervision() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let (kill_tx, _) = oneshot::channel();
                let task = tokio::spawn(async { ExitKind::Normal });
                let handle = RunnerHandle::new(42, kill_tx, task);
                while !handle.is_finished() {
                    tokio::task::yield_now().await;
                }
                let handle = handle.on_exit(|| {}).on_exit(|| {});
                assert!(handle.is_finished());
                assert!(matches!(handle.wait().await, ExitKind::Normal));
            });
    }

    #[test]
    fn exit_hook_runs_for_wait_and_both_kill_paths() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                for mode in 0..3 {
                    let (kill_tx, kill_rx) = oneshot::channel();
                    let (hook_tx, hook_rx) = oneshot::channel();
                    let calls = Arc::new(AtomicUsize::new(0));
                    let hook_calls = calls.clone();
                    let task = tokio::spawn(async move {
                        if mode == 0 {
                            ExitKind::Abnormal(Some(17))
                        } else {
                            assert!(matches!(kill_rx.await, Ok(KillReason::Reconcile)));
                            ExitKind::Normal
                        }
                    });
                    let handle = RunnerHandle::new(42, kill_tx, task).on_exit(move || {
                        hook_calls.fetch_add(1, Ordering::SeqCst);
                        hook_tx.send(()).unwrap();
                    });
                    assert_eq!(handle.pid(), 42);
                    match mode {
                        0 => assert!(matches!(handle.wait().await, ExitKind::Abnormal(Some(17)))),
                        1 => assert!(matches!(
                            handle.request_kill_and_wait(KillReason::Reconcile).await,
                            ExitKind::Normal
                        )),
                        _ => handle.request_kill(KillReason::Reconcile),
                    }
                    hook_rx.await.unwrap();
                    assert_eq!(calls.load(Ordering::SeqCst), 1);
                }
            });
    }
}
