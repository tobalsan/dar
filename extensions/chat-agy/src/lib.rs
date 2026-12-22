//! Antigravity CLI chat backend: one long-lived `agy acp` child (Agent Client
//! Protocol, JSON-RPC 2.0 over stdio) per chat session.

use std::collections::VecDeque;
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use cap_chat::{AgentSender, ChatBackend, ChatEvent, ChatRole, ChatSession, ChatSessionParams};
use host_api::{Extension, RegisterCtx};
use runner_core::{
    effective_command, make_acp_initialize, make_acp_permission_approval, make_acp_session_cancel,
    make_acp_session_new, make_acp_session_prompt, make_acp_session_resume,
    make_acp_set_config_option, scrub_loaded_env, setup_process_group, strip_ansi, term_then_kill,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const CLOSE_WAIT: Duration = Duration::from_secs(2);
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Timeout for each handshake request and each write to child stdin.
/// `session/prompt` has no response timeout: the caller bounds a turn.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for one more stdout line after the child exited. A process that
/// inherited the pipe can keep it open.
const DRAIN_WAIT: Duration = Duration::from_millis(500);

pub struct ChatAgyExtension;

impl Extension for ChatAgyExtension {
    fn id(&self) -> &'static str {
        "chat-agy"
    }

    fn register<'a>(&'a self, ctx: &'a mut RegisterCtx) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            ctx.services
                .service::<dyn ChatBackend>("agy", Arc::new(AgyChatBackend))?;
            Ok(())
        })
    }
}

pub struct AgyChatBackend;

impl ChatBackend for AgyChatBackend {
    fn open<'a>(
        &'a self,
        params: ChatSessionParams,
        tx: Sender<ChatEvent>,
    ) -> cap_chat::BoxFuture<'a, Result<Box<dyn ChatSession>>> {
        Box::pin(async move {
            // The guard forwards events from its own task. `delivery` is the
            // last hop, so `close` can stop every event of this session.
            let (events, mut guarded) = tokio::sync::mpsc::channel(tx.max_capacity());
            let delivery = tokio::spawn(async move {
                while let Some(event) = guarded.recv().await {
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            });
            let inner =
                cap_chat::open_guarded(params.agent_loop, events, move |events| async move {
                    let session = AgyChatSession::spawn(&params, events).await?;
                    Ok(Box::new(session) as Box<dyn ChatSession>)
                })
                .await?;
            Ok(Box::new(DeliveredSession { inner, delivery }) as Box<dyn ChatSession>)
        })
    }
}

struct DeliveredSession {
    inner: Box<dyn ChatSession>,
    delivery: JoinHandle<()>,
}

impl ChatSession for DeliveredSession {
    fn send_turn(&mut self, prompt: String) -> cap_chat::BoxFuture<'_, Result<()>> {
        self.inner.send_turn(prompt)
    }

    fn send_turn_from(
        &mut self,
        prompt: String,
        sender: Option<AgentSender>,
    ) -> cap_chat::BoxFuture<'_, Result<()>> {
        self.inner.send_turn_from(prompt, sender)
    }

    fn send_human_turn(&mut self, prompt: String) -> cap_chat::BoxFuture<'_, Result<()>> {
        self.inner.send_human_turn(prompt)
    }

    fn answer_question(
        &mut self,
        request_id: String,
        answers: Vec<Vec<String>>,
    ) -> cap_chat::BoxFuture<'_, Result<()>> {
        self.inner.answer_question(request_id, answers)
    }

    fn abort(&mut self) -> cap_chat::BoxFuture<'_, Result<()>> {
        self.inner.abort()
    }

    /// No event reaches the caller after this returns. Events that do not fit
    /// in the caller channel within `CLOSE_WAIT` are dropped.
    fn close(self: Box<Self>) -> cap_chat::BoxFuture<'static, Result<()>> {
        let Self {
            inner,
            mut delivery,
        } = *self;
        Box::pin(async move {
            let deadline = Instant::now() + CLOSE_WAIT;
            let closed = inner.close().await;
            if tokio::time::timeout_at(deadline, &mut delivery)
                .await
                .is_err()
            {
                delivery.abort();
                let _ = delivery.await;
            }
            closed
        })
    }
}

pub struct AgyChatSession {
    pid: u32,
    session_id: String,
    next_id: u64,
    marker: Option<PathBuf>,
    tx: Sender<ChatEvent>,
    state: Arc<Mutex<State>>,
    child_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

/// The turn queue and the way to child stdin. No caller holds this lock across
/// an `.await`. Messages queue in lock order, so a `session/cancel` cannot
/// overtake the prompt that it cancels.
struct State {
    /// Feeds the stdin writer task. `None` after `close` or a child exit.
    writer: Option<UnboundedSender<Value>>,
    /// JSON-RPC id of the `session/prompt` that has no response yet.
    active: Option<u64>,
    pending: VecDeque<(u64, String)>,
    /// Turns that `abort` dropped. Their finishes follow the active finish.
    aborted: usize,
    closing: bool,
    /// The child is reaped, so its pid must not get a signal.
    exited: bool,
}

impl State {
    fn send(&self, message: Value) -> Result<()> {
        self.writer
            .as_ref()
            .and_then(|writer| writer.send(message).ok())
            .context("agy chat session is closed")
    }

    /// Remove every turn that has no finish yet. Returns their number.
    fn take_turns(&mut self) -> usize {
        let turns = usize::from(self.active.take().is_some())
            + self.pending.len()
            + std::mem::take(&mut self.aborted);
        self.pending.clear();
        turns
    }
}

impl AgyChatSession {
    async fn spawn(params: &ChatSessionParams, tx: Sender<ChatEvent>) -> Result<Self> {
        host_api::assert_contained(&params.agent_root, &params.session_dir)
            .context("session_dir containment check failed; refusing to spawn agy chat")?;
        std::fs::create_dir_all(&params.session_dir)?;

        let command = effective_command(&params.command, "agy");
        let mut cmd = Command::new(&command);
        cmd.args([
            "acp",
            "--disable-telemetry",
            "--dangerously-skip-permissions",
        ]);
        scrub_loaded_env(&mut cmd);
        cmd.current_dir(&params.agent_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        setup_process_group(&mut cmd);
        // A caller can drop `open` before the session owns the child.
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "spawning `{}` in {}",
                command.to_string_lossy(),
                params.agent_root.display()
            )
        })?;
        let pid = child
            .id()
            .context("agy chat child has no pid immediately after spawn")?;
        let mut stdin = child.stdin.take().context("agy chat stdin not piped")?;
        let stdout = child.stdout.take().context("agy chat stdout not piped")?;
        let stderr = child.stderr.take().context("agy chat stderr not piped")?;
        let mut lines = BufReader::new(stdout).lines();

        let (session_id, next_id) = match handshake(&mut stdin, &mut lines, params).await {
            Ok(opened) => opened,
            Err(error) => {
                term_then_kill(pid, KILL_GRACE);
                let _ = child.wait().await;
                return Err(error);
            }
        };

        let marker = ensure_marker(&params.session_dir, &session_id);
        let _ = tx
            .send(ChatEvent::SessionIdentity {
                id: session_id.clone(),
            })
            .await;

        let (writer, messages) = tokio::sync::mpsc::unbounded_channel();
        let write_failed = Arc::new(Notify::new());
        tokio::spawn(write_stdin(stdin, messages, Arc::clone(&write_failed)));
        let state = Arc::new(Mutex::new(State {
            writer: Some(writer),
            active: None,
            pending: VecDeque::new(),
            aborted: 0,
            closing: false,
            exited: false,
        }));
        let child_task = tokio::spawn(run_child(
            child,
            lines,
            write_failed,
            Arc::clone(&state),
            session_id.clone(),
            tx.clone(),
        ));
        let stderr_task = spawn_stderr_pump(stderr, tx.clone());

        Ok(Self {
            pid,
            session_id,
            next_id,
            marker,
            tx,
            state,
            child_task,
            stderr_task,
        })
    }

    fn queue_turn(&mut self, prompt: String) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        touch_marker(self.marker.as_deref());
        let mut state = self.state.lock().unwrap();
        anyhow::ensure!(state.writer.is_some(), "agy chat session is closed");
        if state.active.is_some() {
            state.pending.push_back((id, prompt));
            return Ok(());
        }
        state.send(make_acp_session_prompt(id, &self.session_id, &prompt))?;
        state.active = Some(id);
        Ok(())
    }

    fn cancel_turns(&mut self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.aborted += state.pending.len();
        state.pending.clear();
        if state.active.is_some() {
            // A failed send means that the child ends, which finishes the turn.
            let _ = state.send(make_acp_session_cancel(&self.session_id));
        }
        Ok(())
    }
}

impl ChatSession for AgyChatSession {
    fn send_turn(&mut self, prompt: String) -> cap_chat::BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.queue_turn(prompt) })
    }

    /// Does not wait for channel space, because the caller can be the reader.
    fn abort(&mut self) -> cap_chat::BoxFuture<'_, Result<()>> {
        Box::pin(async move { self.cancel_turns() })
    }

    fn close(self: Box<Self>) -> cap_chat::BoxFuture<'static, Result<()>> {
        let this = *self;
        Box::pin(async move {
            let deadline = Instant::now() + CLOSE_WAIT;
            this.stderr_task.abort();
            let _ = this.stderr_task.await;
            let turns = {
                let mut state = this.state.lock().unwrap();
                state.closing = true;
                state.writer = None;
                state.take_turns()
            };
            let mut child_task = this.child_task;
            let (_, ended) = tokio::join!(
                tokio::time::timeout_at(deadline, send_failed_finishes(&this.tx, turns, "aborted")),
                tokio::time::timeout_at(deadline, &mut child_task),
            );
            if ended.is_err() && !this.state.lock().unwrap().exited {
                term_then_kill(this.pid, KILL_GRACE);
            }
            Ok(())
        })
    }
}

/// `initialize`, then `session/new` or `session/resume`, then the model.
/// Returns the session id and the next free request id.
async fn handshake(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    params: &ChatSessionParams,
) -> Result<(String, u64)> {
    // ACP requires an absolute `cwd`.
    let cwd = std::path::absolute(&params.agent_root)
        .context("resolving absolute agent root")?
        .to_string_lossy()
        .into_owned();
    let bridge = params.host_tool_bridge.as_ref();
    let system_prompt = params.system_prompt.as_deref();

    request(stdin, lines, make_acp_initialize(1)).await?;

    let session_id = match params.resume_session_id.as_deref() {
        Some(id) => {
            let resume = make_acp_session_resume(2, id, &cwd, bridge, system_prompt);
            // Fail closed: a fresh session would silently lose the context.
            let result = request(stdin, lines, resume).await.with_context(|| {
                format!("agy session {id} could not be resumed; use /new to start a fresh chat")
            })?;
            result
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_string()
        }
        None => {
            let new = make_acp_session_new(2, &cwd, bridge, system_prompt);
            let result = request(stdin, lines, new).await?;
            result
                .get("sessionId")
                .and_then(Value::as_str)
                .with_context(|| format!("session/new: no sessionId in result: {result}"))?
                .to_string()
        }
    };

    let mut next_id = 3;
    if let Some(model) = params.model.as_deref().filter(|model| !model.is_empty()) {
        let config = make_acp_set_config_option(next_id, &session_id, "model", model);
        request(stdin, lines, config).await?;
        next_id += 1;
    }
    Ok((session_id, next_id))
}

/// Send one handshake request and wait for its result.
async fn request(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    request: Value,
) -> Result<Value> {
    let method = request["method"].as_str().unwrap_or_default().to_string();
    let id = request["id"].as_u64();
    let response = tokio::time::timeout(REQUEST_TIMEOUT, async {
        write_line(stdin, &request).await?;
        loop {
            let line = lines
                .next_line()
                .await?
                .with_context(|| format!("stdout closed while awaiting {method}"))?;
            let Ok(msg) = serde_json::from_str::<Value>(&strip_ansi(&line)) else {
                continue;
            };
            if msg.get("method").is_none() && msg.get("id").and_then(Value::as_u64) == id {
                return anyhow::Ok(msg);
            }
            if let Some(reply) = server_request_reply(&msg) {
                write_line(stdin, &reply).await?;
            }
        }
    })
    .await
    .with_context(|| format!("{method} timed out after 30s"))??;
    if let Some(error) = response.get("error") {
        anyhow::bail!("{method} failed: {error}");
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

async fn write_line(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    let line = message.to_string() + "\n";
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    })
    .await
    .context("write to agy stdin timed out")?
    .context("write to agy stdin failed")
}

/// Own child stdin after the handshake. Dropping the last sender closes stdin.
/// A failed or stuck write can leave a partial line, so it ends the task and
/// `run_child` ends the child.
async fn write_stdin(
    mut stdin: ChildStdin,
    mut messages: UnboundedReceiver<Value>,
    write_failed: Arc<Notify>,
) {
    while let Some(message) = messages.recv().await {
        if write_line(&mut stdin, &message).await.is_err() {
            write_failed.notify_one();
            return;
        }
    }
}

/// The reply to a request from agy: allow a permission request, reject any
/// other method. `None` for responses and notifications.
fn server_request_reply(msg: &Value) -> Option<Value> {
    let method = msg.get("method")?.as_str()?;
    // A notification can carry `"id": null`. It is not a server request.
    let id = msg.get("id").filter(|v| v.is_string() || v.is_number())?;
    Some(if method == "session/request_permission" {
        make_acp_permission_approval(id, msg.get("params").unwrap_or(&Value::Null))
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {method}") }
        })
    })
}

/// Read stdout until the child ends. Then, unless `close` started first, finish
/// every open turn and report the closed session.
async fn run_child(
    mut child: Child,
    mut lines: tokio::io::Lines<BufReader<ChildStdout>>,
    write_failed: Arc<Notify>,
    state: Arc<Mutex<State>>,
    session_id: String,
    tx: Sender<ChatEvent>,
) {
    // `None` after the child is reaped, so no signal can reach a reused pid.
    let pid = child.id();
    let kill = |child: &mut Child| {
        if let (Some(pid), Ok(None)) = (pid, child.try_wait()) {
            term_then_kill(pid, KILL_GRACE);
        }
    };
    let exited = loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => handle_line(&line, &state, &session_id, &tx).await,
                _ => break None,
            },
            status = child.wait() => break Some(status),
            _ = write_failed.notified() => {
                kill(&mut child);
                break Some(child.wait().await);
            }
        }
    };
    let status = match exited {
        Some(status) => status,
        // No response can arrive without stdout, so the child must end.
        None => match tokio::time::timeout(CLOSE_WAIT, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                kill(&mut child);
                child.wait().await
            }
        },
    };
    {
        let mut state = state.lock().unwrap();
        state.exited = true;
        state.writer = None;
    }
    while let Ok(Ok(Some(line))) = tokio::time::timeout(DRAIN_WAIT, lines.next_line()).await {
        handle_line(&line, &state, &session_id, &tx).await;
    }
    let turns = {
        let mut state = state.lock().unwrap();
        if state.closing {
            return;
        }
        state.take_turns()
    };
    let error = match status {
        Ok(status) => format!("agy exited: {status}"),
        Err(e) => format!("agy exited: {e}"),
    };
    send_failed_finishes(&tx, turns, &error).await;
    let _ = tx
        .send(ChatEvent::SessionClosed { error: Some(error) })
        .await;
}

async fn handle_line(line: &str, state: &Mutex<State>, session_id: &str, tx: &Sender<ChatEvent>) {
    let clean = strip_ansi(line.trim_end_matches('\r'));
    for event in map_stdout_line(&clean) {
        if state.lock().unwrap().closing {
            return;
        }
        let _ = tx.send(event).await;
    }
    let Ok(msg) = serde_json::from_str::<Value>(&clean) else {
        return;
    };
    if msg.get("method").is_none() {
        settle_turn(&msg, state, session_id, tx).await;
    } else if let Some(reply) = server_request_reply(&msg) {
        // A failed send means that the session ends.
        let _ = state.lock().unwrap().send(reply);
    }
}

/// The response to the active `session/prompt` ends its turn. A success starts
/// the next queued turn. A failure or an earlier `abort` drops the queue,
/// because the TUI takes an `aborted` finish as the end of all its turns.
async fn settle_turn(msg: &Value, state: &Mutex<State>, session_id: &str, tx: &Sender<ChatEvent>) {
    let (error, dropped) = {
        let mut state = state.lock().unwrap();
        let id = msg.get("id").and_then(Value::as_u64);
        if id.is_none() || id != state.active {
            return;
        }
        state.active = None;
        let error = match msg.get("error") {
            Some(error) => Some(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("server error")
                    .to_string(),
            ),
            None => match msg.pointer("/result/stopReason").and_then(Value::as_str) {
                Some("end_turn") => None,
                Some("cancelled") => Some("aborted".to_string()),
                other => Some(other.unwrap_or("unknown").to_string()),
            },
        };
        let mut dropped = std::mem::take(&mut state.aborted);
        if error.is_some() || dropped > 0 {
            dropped += state.pending.len();
            state.pending.clear();
        } else if state.writer.is_some() {
            // Without a writer, the queue stays for the exit or close finishes.
            if let Some((id, prompt)) = state.pending.pop_front() {
                state.active = Some(id);
                // A failed send means that the child ends and finishes it.
                let _ = state.send(make_acp_session_prompt(id, session_id, &prompt));
            }
        }
        (error, dropped)
    };
    let _ = tx
        .send(ChatEvent::TurnFinished {
            ok: error.is_none(),
            error,
        })
        .await;
    send_failed_finishes(tx, dropped, "aborted").await;
}

async fn send_failed_finishes(tx: &Sender<ChatEvent>, count: usize, error: &str) {
    for _ in 0..count {
        let _ = tx
            .send(ChatEvent::TurnFinished {
                ok: false,
                error: Some(error.to_string()),
            })
            .await;
    }
}

fn spawn_stderr_pump(stderr: ChildStderr, tx: Sender<ChatEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let clean = strip_ansi(line.trim_end_matches('\r'));
            if clean.trim().is_empty() {
                continue;
            }
            if tx.send(ChatEvent::Error(clean)).await.is_err() {
                return;
            }
        }
    })
}

// `artifact_ready` is never fed: agy keeps only the text of an MCP tool result
// and drops the `artifact_publish` resource link that channel delivery needs.
fn map_stdout_line(line: &str) -> Vec<ChatEvent> {
    if line.trim().is_empty() {
        return Vec::new();
    }
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return vec![ChatEvent::Error(line.to_string())];
    };
    if msg.get("method").and_then(Value::as_str) != Some("session/update") {
        return Vec::new();
    }
    let Some(update) = msg.pointer("/params/update") else {
        return Vec::new();
    };
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => delta_events(ChatRole::Assistant, update),
        Some("agent_thought_chunk") => delta_events(ChatRole::Thinking, update),
        Some("tool_call_update") => match update.get("status").and_then(Value::as_str) {
            Some("completed") => tool_events(update, false),
            Some("failed") => tool_events(update, true),
            _ => Vec::new(),
        },
        Some("usage_update") => update
            .get("used")
            .and_then(Value::as_u64)
            .map(|tokens_used| ChatEvent::ContextUsage {
                tokens_used,
                context_window: update.get("size").and_then(Value::as_u64),
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

fn delta_events(role: ChatRole, update: &Value) -> Vec<ChatEvent> {
    update
        .pointer("/content/text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| ChatEvent::Delta {
            role,
            text: text.to_string(),
        })
        .into_iter()
        .collect()
}

fn non_empty<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// A finished tool call: agy reports name, input and output in one update.
fn tool_events(update: &Value, is_error: bool) -> Vec<ChatEvent> {
    let id = non_empty(update, "toolCallId")
        .unwrap_or("tool")
        .to_string();
    let agy_name = non_empty(update, "name");
    let is_mcp = agy_name == Some("call_mcp_tool");
    let input = update.get("rawInput").filter(|input| !input.is_null());
    let mcp_name = input.filter(|_| is_mcp).and_then(|input| {
        let server = non_empty(input, "ServerName")?;
        let tool = non_empty(input, "ToolName")?;
        Some(format!("{server}.{tool}"))
    });
    let name = mcp_name.unwrap_or_else(|| {
        agy_name
            .or_else(|| non_empty(update, "title"))
            .unwrap_or("tool")
            .to_string()
    });
    let args = if is_mcp {
        input.and_then(|input| input.get("Arguments"))
    } else {
        input
    };
    vec![
        ChatEvent::ToolCall {
            id: id.clone(),
            name,
            args: args.map(Value::to_string).unwrap_or_default(),
        },
        ChatEvent::ToolOutput {
            id,
            text: tool_output(update),
            is_error,
            done: true,
        },
    ]
}

fn tool_output(update: &Value) -> String {
    let parts: Vec<&str> = update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.pointer("/content/text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect();
    if !parts.is_empty() {
        return parts.join("\n");
    }
    match update.get("rawOutput") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(output) => output
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| output.to_string()),
    }
}

/// Find the marker of this session, else write `{millis:013}_{id}.jsonl` with
/// one header line. The newest marker is the session that a restart resumes.
/// Best-effort: a failure costs resume only.
fn ensure_marker(session_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if let Ok(entries) = std::fs::read_dir(session_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(header) = read_header(&path) else {
                continue;
            };
            if header.get("id").and_then(Value::as_str) == Some(session_id)
                && header.get("backend").and_then(Value::as_str) == Some("agy")
            {
                return Some(path);
            }
        }
    }
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let path = session_dir.join(format!("{millis:013}_{session_id}.jsonl"));
    let header = serde_json::json!({ "type": "session", "id": session_id, "backend": "agy" });
    std::fs::write(&path, format!("{header}\n")).ok()?;
    Some(path)
}

/// Parse the first line only: sibling transcripts can be large.
fn read_header(path: &Path) -> Option<Value> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(file).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

/// Chat-web expires idle sessions by marker mtime.
fn touch_marker(marker: Option<&Path>) {
    if let Some(path) = marker {
        if let Ok(file) = std::fs::File::options().append(true).open(path) {
            let _ = file.set_modified(SystemTime::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use cap_chat::HostToolBridge;
    use dar_extension_sdk::chat::archive::newest_session_id;
    use serde_json::json;
    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::sync::mpsc::Receiver;

    use super::*;

    fn update(update: Value) -> Vec<ChatEvent> {
        map_stdout_line(
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "sessionId": "session-fixture", "update": update }
            })
            .to_string(),
        )
    }

    fn tool_pair(events: Vec<ChatEvent>) -> (String, String, String, bool) {
        match events.as_slice() {
            [ChatEvent::ToolCall { id, name, args }, ChatEvent::ToolOutput {
                id: output_id,
                text,
                is_error,
                done: true,
            }] => {
                assert_eq!(id, output_id);
                (name.clone(), args.clone(), text.clone(), *is_error)
            }
            other => panic!("unexpected events: {other:?}"),
        }
    }

    fn text_content(text: &str) -> Value {
        json!({ "type": "content", "content": { "type": "text", "text": text } })
    }

    #[test]
    fn message_chunk_maps_to_assistant_delta() {
        let events = update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Three pears." }
        }));
        assert!(matches!(
            events.as_slice(),
            [ChatEvent::Delta { role: ChatRole::Assistant, text }] if text == "Three pears."
        ));
    }

    #[test]
    fn thought_chunk_maps_to_thinking_delta() {
        let events = update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "Count them." }
        }));
        assert!(matches!(
            events.as_slice(),
            [ChatEvent::Delta { role: ChatRole::Thinking, text }] if text == "Count them."
        ));
    }

    #[test]
    fn completed_mcp_call_maps_to_server_dot_tool() {
        let (name, args, text, is_error) = tool_pair(update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed",
            "name": "call_mcp_tool",
            "rawInput": {
                "ServerName": "dar",
                "ToolName": "lookup_fruit",
                "Arguments": { "fruit": "pear" }
            },
            "rawOutput": "raw",
            "content": [text_content("green"), text_content("ripe")]
        })));
        assert_eq!(name, "dar.lookup_fruit");
        assert_eq!(args, r#"{"fruit":"pear"}"#);
        assert_eq!(text, "green\nripe");
        assert!(!is_error);
    }

    #[test]
    fn completed_shell_call_falls_back_to_raw_output() {
        let (name, args, text, is_error) = tool_pair(update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-2",
            "status": "completed",
            "name": "run_command",
            "title": "echo pears",
            "rawInput": { "CommandLine": "echo pears" },
            "rawOutput": { "output": "pears\n", "exit_code": 0 },
            "content": []
        })));
        assert_eq!(name, "run_command");
        assert_eq!(args, r#"{"CommandLine":"echo pears"}"#);
        assert_eq!(text, "pears\n");
        assert!(!is_error);
    }

    #[test]
    fn failed_call_is_an_error_output() {
        let (name, args, text, is_error) = tool_pair(update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-3",
            "status": "failed",
            "name": "",
            "title": "Read a file"
        })));
        assert_eq!(name, "Read a file");
        assert_eq!(args, "");
        assert_eq!(text, "");
        assert!(is_error);
    }

    #[test]
    fn empty_tool_name_and_title_give_a_fixed_label() {
        let (name, ..) = tool_pair(update(json!({
            "sessionUpdate": "tool_call_update",
            "status": "completed",
            "name": "",
            "title": ""
        })));
        assert_eq!(name, "tool");
    }

    #[test]
    fn usage_update_maps_to_context_usage_with_window() {
        let events = update(json!({
            "sessionUpdate": "usage_update",
            "used": 1200,
            "size": 1048576
        }));
        assert!(matches!(
            events.as_slice(),
            [ChatEvent::ContextUsage {
                tokens_used: 1200,
                context_window: Some(1048576)
            }]
        ));
    }

    #[test]
    fn noise_updates_and_in_progress_calls_map_to_nothing() {
        for kind in [
            "available_commands_update",
            "config_option_update",
            "session_info_update",
            "plan",
            "current_mode_update",
            "user_message_chunk",
            "unknown_update",
        ] {
            let events = update(json!({ "sessionUpdate": kind }));
            assert!(events.is_empty(), "{kind}: {events:?}");
        }
        for kind in ["tool_call", "tool_call_update"] {
            let events = update(json!({
                "sessionUpdate": kind,
                "status": "in_progress",
                "name": "run_command"
            }));
            assert!(events.is_empty(), "{kind}: {events:?}");
        }
        assert!(map_stdout_line(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#).is_empty());
    }

    #[test]
    fn empty_chunk_maps_to_nothing() {
        for kind in ["agent_message_chunk", "agent_thought_chunk"] {
            let events = update(json!({
                "sessionUpdate": kind,
                "content": { "type": "text", "text": "" }
            }));
            assert!(events.is_empty(), "{kind}: {events:?}");
        }
    }

    #[test]
    fn non_json_line_maps_to_error() {
        assert!(matches!(
            map_stdout_line("not json").as_slice(),
            [ChatEvent::Error(text)] if text == "not json"
        ));
    }

    #[tokio::test]
    async fn registers_chat_backend_under_agy() {
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let temp = tempfile::tempdir().unwrap();
        let mut ctx = RegisterCtx {
            bus: host_api::EventBus::new(),
            http: host_api::HttpRegistry::disabled(),
            foreground: host_api::ForegroundRegistry::default(),
            services: host_api::ServiceRegistry::default(),
            paths: host_api::HostPaths::new(temp.path()).unwrap(),
            config: host_api::ConfigStore::default(),
            shutdown: host_api::ShutdownToken::new(shutdown_rx),
        };
        ChatAgyExtension.register(&mut ctx).await.unwrap();
        assert!(ctx.services.get_named::<dyn ChatBackend>("agy").is_ok());
    }

    /// Replies with the result to the request whose id is in `$id`.
    const END_TURN: &str = r#"reply '{"stopReason":"end_turn"}'"#;
    /// Blocks a background job until the test creates the `release` file.
    const WAIT_RELEASE: &str = "while [ ! -f release ]; do sleep 0.02; done";

    /// A fake ACP agent. It logs every received line to `received.log` and its
    /// pid to `agy.pid`. `prompt` is the case body for `session/prompt`, with
    /// `$n` the prompt count. `extra` holds more case arms.
    fn fake_agy(prompt: &str, extra: &str) -> String {
        format!(
            r#"echo $$ > agy.pid
reply() {{ printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$1"; }}
fail() {{ printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32603,"message":"%s"}}}}\n' "$id" "$1"; }}
chunk() {{ printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"session-fixture","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"%s"}}}}}}}}\n' "$1"; }}
n=0
while IFS= read -r line; do
    printf '%s\n' "$line" >> received.log
    id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | sed 's/"id"://')
    method=$(printf '%s' "$line" | grep -o '"method":"[^"]*"' | head -1 | sed 's/"method":"//;s/"//')
    case "$method" in
{extra}
        initialize) reply '{{"protocolVersion":1}}' ;;
        session/new) reply '{{"sessionId":"session-fixture"}}' ;;
        session/resume) reply '{{"sessionId":"session-fixture"}}' ;;
        session/set_config_option) reply '{{}}' ;;
        session/prompt)
            n=$((n+1))
{prompt}
            ;;
    esac
done
"#
        )
    }

    struct Fixture {
        temp: tempfile::TempDir,
        sessions: PathBuf,
        script: PathBuf,
    }

    impl Fixture {
        fn new(body: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let script = temp.path().join("fake-agy.sh");
            std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let sessions = temp.path().join("data/chat/sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            Self {
                temp,
                sessions,
                script,
            }
        }

        fn params(&self) -> cap_chat::ChatSessionParamsBuilder {
            ChatSessionParams::builder(
                self.script.to_str().unwrap(),
                self.temp.path(),
                &self.sessions,
            )
        }

        async fn open(
            &self,
            params: ChatSessionParams,
        ) -> (Result<AgyChatSession>, Receiver<ChatEvent>) {
            self.open_sized(params, 32).await
        }

        async fn open_sized(
            &self,
            params: ChatSessionParams,
            capacity: usize,
        ) -> (Result<AgyChatSession>, Receiver<ChatEvent>) {
            retry_busy(|| async {
                let (tx, rx) = tokio::sync::mpsc::channel(capacity);
                (AgyChatSession::spawn(&params, tx).await, rx)
            })
            .await
        }

        /// Open through the backend, as the TUI and web chat do, and consume
        /// the `SessionIdentity`.
        async fn backend_session(
            &self,
            capacity: usize,
        ) -> (Box<dyn ChatSession>, Receiver<ChatEvent>) {
            let (session, mut rx) = retry_busy(|| async {
                let (tx, rx) = tokio::sync::mpsc::channel(capacity);
                (AgyChatBackend.open(self.params().build(), tx).await, rx)
            })
            .await;
            assert!(matches!(
                next_event(&mut rx).await,
                ChatEvent::SessionIdentity { .. }
            ));
            (session.unwrap(), rx)
        }

        fn pid(&self) -> Option<u32> {
            let pid = std::fs::read_to_string(self.temp.path().join("agy.pid")).ok()?;
            pid.trim().parse().ok()
        }

        /// Open a session and consume its `SessionIdentity`.
        async fn session(&self) -> (AgyChatSession, Receiver<ChatEvent>) {
            let (session, mut rx) = self.open(self.params().build()).await;
            match next_event(&mut rx).await {
                ChatEvent::SessionIdentity { id } => assert_eq!(id, "session-fixture"),
                other => panic!("unexpected event: {other:?}"),
            }
            (session.unwrap(), rx)
        }

        fn received(&self) -> Vec<Value> {
            std::fs::read_to_string(self.temp.path().join("received.log"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn requests(&self, method: &str) -> Vec<Value> {
            self.received()
                .into_iter()
                .filter(|msg| msg["method"] == method)
                .collect()
        }

        fn prompts(&self) -> Vec<String> {
            self.requests("session/prompt")
                .iter()
                .map(|msg| msg["params"]["prompt"][0]["text"].as_str().unwrap().into())
                .collect()
        }

        fn release(&self) {
            std::fs::write(self.temp.path().join("release"), "").unwrap();
        }

        fn markers(&self) -> usize {
            std::fs::read_dir(&self.sessions).unwrap().count()
        }
    }

    fn is_busy(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.raw_os_error() == Some(26))
        })
    }

    /// Retry on ETXTBSY (os error 26): under parallel `cargo test` a sibling
    /// fork can hold the script open for a moment.
    async fn retry_busy<T, F, Fut>(open: F) -> (Result<T>, Receiver<ChatEvent>)
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = (Result<T>, Receiver<ChatEvent>)>,
    {
        let mut attempt = 0;
        loop {
            let (opened, rx) = open().await;
            let busy = opened.as_ref().err().is_some_and(is_busy);
            attempt += 1;
            if !busy || attempt == 3 {
                return (opened, rx);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Longer than `CLOSE_WAIT`, much shorter than `REQUEST_TIMEOUT`.
    const PROMPT_RETURN: Duration = Duration::from_secs(10);

    async fn assert_dies(pid: u32) {
        tokio::time::timeout(PROMPT_RETURN, async {
            while is_alive(pid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process {pid} is still alive"));
    }

    /// Take what the channel holds now. The channel must then be closed, so no
    /// later event is possible.
    fn drain_closed(rx: &mut Receiver<ChatEvent>) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(TryRecvError::Disconnected) => return events,
                Err(TryRecvError::Empty) => panic!("a sender is still alive: {events:?}"),
            }
        }
    }

    async fn next_event(rx: &mut Receiver<ChatEvent>) -> ChatEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for ChatEvent")
            .expect("chat event channel closed")
    }

    async fn next_finish(rx: &mut Receiver<ChatEvent>) -> (bool, Option<String>) {
        match next_event(rx).await {
            ChatEvent::TurnFinished { ok, error } => (ok, error),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    async fn assert_quiet(rx: &mut Receiver<ChatEvent>) {
        let event = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
        assert!(!matches!(event, Ok(Some(_))), "unexpected event: {event:?}");
    }

    fn is_alive(pid: u32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
    }

    const OK: (bool, Option<String>) = (true, None);

    fn failed(error: &str) -> (bool, Option<String>) {
        (false, Some(error.to_string()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_streams_and_close_reaps_child() {
        let fixture = Fixture::new(&fake_agy(&format!("chunk pong\n{END_TURN}"), ""));
        let (mut session, mut rx) = fixture.session().await;
        let pid = session.pid;

        session.send_turn("ping".to_string()).await.unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::Delta { role: ChatRole::Assistant, text } if text == "pong"
        ));
        assert_eq!(next_finish(&mut rx).await, OK);
        assert!(fixture.requests("session/set_config_option").is_empty());

        Box::new(session).close().await.unwrap();
        assert!(!is_alive(pid), "agy chat child still alive after close");
        assert_quiet(&mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_turn_is_written_after_the_first_response() {
        let prompt =
            format!(r#"if [ $n = 1 ]; then ( {WAIT_RELEASE}; {END_TURN} ) & else {END_TURN}; fi"#);
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        assert_quiet(&mut rx).await;
        assert_eq!(fixture.prompts(), ["first"]);

        fixture.release();
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_eq!(fixture.prompts(), ["first", "second"]);
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abort_cancels_the_prompt_and_drops_the_queue() {
        let prompt = format!("if [ $n = 1 ]; then first=$id; else {END_TURN}; fi");
        let cancel = r#"        session/cancel) id=$first; reply '{"stopReason":"cancelled"}' ;;"#;
        let fixture = Fixture::new(&fake_agy(&prompt, cancel));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        session.abort().await.unwrap();
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));

        session.send_turn("third".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_quiet(&mut rx).await;
        assert_eq!(fixture.prompts(), ["first", "third"]);
        assert_eq!(
            fixture.requests("session/cancel")[0]["params"],
            json!({ "sessionId": "session-fixture" })
        );

        // With no prompt in flight, abort sends nothing.
        session.abort().await.unwrap();
        session.send_turn("fourth".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_eq!(fixture.requests("session/cancel").len(), 1);
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsuccessful_responses_finish_the_turn_and_drop_the_queue() {
        let prompt = format!(
            r#"case $n in
            1) ( {WAIT_RELEASE}; fail "quota exceeded" ) & ;;
            2) reply '{{"stopReason":"max_tokens"}}' ;;
            *) {END_TURN} ;;
            esac"#
        );
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        fixture.release();
        assert_eq!(next_finish(&mut rx).await, failed("quota exceeded"));
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));

        session.send_turn("third".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, failed("max_tokens"));
        session.send_turn("fourth".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_eq!(fixture.prompts(), ["first", "third", "fourth"]);
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn child_exit_finishes_every_turn_then_closes_the_session() {
        let prompt = format!("{WAIT_RELEASE}; exit 3");
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        fixture.release();
        for _ in 0..2 {
            let (ok, error) = next_finish(&mut rx).await;
            assert!(!ok);
            assert!(error.unwrap().starts_with("agy exited: "));
        }
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionClosed { error: Some(error) } if error.starts_with("agy exited: ")
        ));
        assert!(session.send_turn("third".to_string()).await.is_err());
        assert_quiet(&mut rx).await;
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn response_before_exit_still_finishes_its_turn_once() {
        let prompt = format!("{END_TURN}\nexit 0");
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("first".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, OK);
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionClosed { .. }
        ));
        assert_quiet(&mut rx).await;
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_during_a_turn_aborts_every_turn_once() {
        let fixture = Fixture::new(&fake_agy(":", ""));
        let (mut session, mut rx) = fixture.session().await;
        let pid = session.pid;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        Box::new(session).close().await.unwrap();
        assert!(!is_alive(pid), "agy chat child still alive after close");
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));
        assert_quiet(&mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_sends_model_bridge_and_system_prompt() {
        let fixture = Fixture::new(&fake_agy(END_TURN, ""));
        let params = fixture
            .params()
            .model(Some("model-fixture".to_string()))
            .system_prompt(Some("identity".to_string()))
            .host_tool_bridge(Some(HostToolBridge {
                command: "/opt/dar".to_string(),
                args: vec!["__mcp-bridge".to_string()],
            }))
            .build();
        let (session, _rx) = fixture.open(params).await;
        Box::new(session.unwrap()).close().await.unwrap();

        let new = &fixture.requests("session/new")[0]["params"];
        assert_eq!(new["mcpServers"][0]["name"], "dar");
        assert_eq!(new["mcpServers"][0]["command"], "/opt/dar");
        assert_eq!(
            new["_meta"]["antigravity"]["systemPrompt"]["append"],
            "identity"
        );
        assert_eq!(
            fixture.requests("session/set_config_option")[0]["params"],
            json!({
                "sessionId": "session-fixture",
                "configId": "model",
                "value": "model-fixture"
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn marker_is_found_by_backend_and_reused_on_resume() {
        let fixture = Fixture::new(&fake_agy(END_TURN, ""));
        let (session, _rx) = fixture.session().await;
        Box::new(session).close().await.unwrap();

        let id = newest_session_id(&fixture.sessions, "agy").unwrap();
        assert_eq!(id, "session-fixture");
        assert_eq!(fixture.markers(), 1);

        let params = fixture
            .params()
            .resume_session_id(Some(id))
            .model(Some("model-fixture".to_string()))
            .build();
        let (session, _rx) = fixture.open(params).await;
        Box::new(session.unwrap()).close().await.unwrap();

        assert_eq!(fixture.markers(), 1);
        assert_eq!(
            fixture.requests("session/resume")[0]["params"]["sessionId"],
            "session-fixture"
        );
        assert_eq!(fixture.requests("session/new").len(), 1);
        assert_eq!(fixture.requests("session/set_config_option").len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_resume_fails_closed_and_leaves_no_child() {
        let resume = r#"        session/resume) fail "Failed to read session" ;;"#;
        let fixture = Fixture::new(&fake_agy(END_TURN, resume));
        let params = fixture
            .params()
            .resume_session_id(Some("session-gone".to_string()))
            .build();
        let (session, _rx) = fixture.open(params).await;

        let error = format!("{:#}", session.err().expect("resume must fail"));
        assert!(error.contains("session-gone"), "{error}");
        assert!(error.contains("/new"), "{error}");
        assert!(fixture.requests("session/new").is_empty());
        assert_eq!(fixture.markers(), 0);
        let pid = std::fs::read_to_string(fixture.temp.path().join("agy.pid")).unwrap();
        assert!(!is_alive(pid.trim().parse().unwrap()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn server_requests_get_an_allow_or_method_not_found_reply() {
        let prompt = format!(
            r#"prompt_id=$id
            printf '%s\n' '{{"jsonrpc":"2.0","id":null,"method":"fixture/notice"}}'
            printf '%s\n' '{{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{{"options":[{{"optionId":"yes","kind":"allow_once"}}]}}}}'
            IFS= read -r answer; printf '%s\n' "$answer" >> received.log
            printf '%s\n' '{{"jsonrpc":"2.0","id":77,"method":"fs/read_text_file"}}'
            IFS= read -r answer; printf '%s\n' "$answer" >> received.log
            id=$prompt_id; {END_TURN}"#
        );
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.session().await;

        session.send_turn("go".to_string()).await.unwrap();
        assert_eq!(next_finish(&mut rx).await, OK);

        let received = fixture.received();
        let replies: Vec<&Value> = received
            .iter()
            .filter(|msg| msg.get("method").is_none())
            .collect();
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert_eq!(replies[0]["id"], "perm-1");
        assert_eq!(
            replies[0]["result"]["outcome"],
            json!({ "outcome": "selected", "optionId": "yes" })
        );
        assert_eq!(replies[1]["id"], 77);
        assert_eq!(replies[1]["error"]["code"], -32601);
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abort_with_a_full_channel_returns_and_finishes_in_turn_order() {
        let prompt = "chunk one\nchunk two\nchunk three\nfirst=$id";
        // The active turn completes before it sees the cancel.
        let cancel = format!("        session/cancel) chunk late; id=$first; {END_TURN} ;;");
        let fixture = Fixture::new(&fake_agy(prompt, &cancel));
        let (session, mut rx) = fixture.open_sized(fixture.params().build(), 1).await;
        let mut session = session.unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionIdentity { .. }
        ));

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        // Three chunks and no reader: the channel stays full, and the active
        // turn cannot finish yet.
        tokio::time::timeout(PROMPT_RETURN, async {
            while rx.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the channel did not fill");
        tokio::time::timeout(PROMPT_RETURN, session.abort())
            .await
            .expect("abort blocked on a full channel")
            .unwrap();
        // A turn sent before the active finish must not start after an
        // `aborted` finish.
        session.send_turn("third".to_string()).await.unwrap();

        for expected in ["one", "two", "three", "late"] {
            assert!(matches!(
                next_event(&mut rx).await,
                ChatEvent::Delta { text, .. } if text == expected
            ));
        }
        assert_eq!(next_finish(&mut rx).await, OK);
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));
        assert_eq!(next_finish(&mut rx).await, failed("aborted"));
        assert_quiet(&mut rx).await;
        assert_eq!(fixture.prompts(), ["first"]);
        Box::new(session).close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_during_a_turn_delivers_finishes_and_nothing_later() {
        // The script writes one more chunk when stdin closes.
        let body = format!("{}chunk after-close\n", fake_agy(":", ""));
        let fixture = Fixture::new(&body);
        let (mut session, mut rx) = fixture.backend_session(32).await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        session.close().await.unwrap();

        let events = drain_closed(&mut rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    ChatEvent::TurnFinished { ok: false, .. },
                    ChatEvent::TurnFinished { ok: false, .. }
                ]
            ),
            "{events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_with_a_full_channel_sends_nothing_after_it_returns() {
        let fixture = Fixture::new(&fake_agy("chunk one\nchunk two\nchunk three", ""));
        let (mut session, mut rx) = fixture.backend_session(1).await;

        session.send_turn("first".to_string()).await.unwrap();
        session.send_turn("second".to_string()).await.unwrap();
        tokio::time::timeout(PROMPT_RETURN, session.close())
            .await
            .expect("close blocked on a full channel")
            .unwrap();

        assert!(drain_closed(&mut rx).len() <= 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_ends_a_child_that_ignores_stdin_eof() {
        let body = format!("{}exec sleep 60\n", fake_agy(END_TURN, ""));
        let fixture = Fixture::new(&body);
        let (session, _rx) = fixture.backend_session(32).await;
        let pid = fixture.pid().unwrap();

        tokio::time::timeout(PROMPT_RETURN, session.close())
            .await
            .expect("close did not return")
            .unwrap();
        assert_dies(pid).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_returns_while_a_stdin_write_is_stuck() {
        // Answer the handshake, then never read stdin again.
        let fixture = Fixture::new(
            r#"echo $$ > agy.pid
IFS= read -r line
printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'
IFS= read -r line
printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-fixture"}}\n'
exec sleep 60
"#,
        );
        let (mut session, _rx) = fixture.backend_session(32).await;
        let pid = fixture.pid().unwrap();

        // Far larger than a pipe buffer.
        let prompt = "x".repeat(4 * 1024 * 1024);
        tokio::time::timeout(PROMPT_RETURN, session.send_turn(prompt))
            .await
            .expect("send_turn blocked on stdin")
            .unwrap();
        tokio::time::timeout(PROMPT_RETURN, session.close())
            .await
            .expect("close blocked on stdin")
            .unwrap();
        assert_dies(pid).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropped_open_leaves_no_child() {
        // Never answer `initialize`, and ignore stdin EOF.
        let fixture = Fixture::new("echo $$ > agy.pid\nexec sleep 60\n");
        let pid = loop {
            let (tx, _rx) = tokio::sync::mpsc::channel(32);
            let started = async {
                loop {
                    if let Some(pid) = fixture.pid() {
                        return pid;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                opened = AgyChatBackend.open(fixture.params().build(), tx) => {
                    let error = opened.err().expect("open cannot succeed");
                    assert!(is_busy(&error), "open ended early: {error:#}");
                }
                pid = started => break pid,
            }
        };
        assert_dies(pid).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stdout_eof_ends_a_live_child_and_closes_the_session() {
        let fixture = Fixture::new(&fake_agy("exec >&-; exec sleep 60", ""));
        let (mut session, mut rx) = fixture.backend_session(32).await;
        let pid = fixture.pid().unwrap();

        session.send_turn("first".to_string()).await.unwrap();
        let (ok, error) = next_finish(&mut rx).await;
        assert!(!ok);
        assert!(error.unwrap().starts_with("agy exited: "));
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionClosed { .. }
        ));
        assert_dies(pid).await;
        session.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_stdin_write_ends_the_child_and_closes_the_session() {
        // Close stdin after the handshake and stay alive.
        let fixture = Fixture::new(
            r#"echo $$ > agy.pid
IFS= read -r line
printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'
IFS= read -r line
exec <&-
printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-fixture"}}\n'
exec sleep 60
"#,
        );
        let (mut session, mut rx) = fixture.backend_session(32).await;
        let pid = fixture.pid().unwrap();

        session.send_turn("first".to_string()).await.unwrap();
        let (ok, error) = next_finish(&mut rx).await;
        assert!(!ok);
        assert!(error.unwrap().starts_with("agy exited: "));
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionClosed { .. }
        ));
        assert_dies(pid).await;
        session.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn backend_session_applies_the_no_reply_filter() {
        let prompt = format!("chunk NO_REPLY\n{END_TURN}");
        let fixture = Fixture::new(&fake_agy(&prompt, ""));
        let (mut session, mut rx) = fixture.backend_session(32).await;

        session.send_turn("ping".to_string()).await.unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::Silent { .. }
        ));
        assert_eq!(next_finish(&mut rx).await, OK);
        session.close().await.unwrap();
    }
}
