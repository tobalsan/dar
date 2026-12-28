//! OpenCode chat backend — one `opencode serve` child per TUI chat session.
//! It targets OpenCode 2.x.

use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use cap_chat::{
    ChatBackend, ChatEvent, ChatRole, ChatSession, ChatSessionParams, QuestionInfo, QuestionOption,
};
use host_api::{Extension, RegisterCtx};
use opencode_client::{ModelRef, OpenCodeClient, OpenCodeEvent, OpenCodeServer};
use runner_core::{effective_command, log_ev, opencode_config, write_opencode_config};
use serde_json::{json, Value};
use tokio::sync::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Longest wait for the `session.execution.*` event that ends a compaction,
/// after its outcome arrived. The compaction settles without it after this.
const IDLE_GRACE: Duration = Duration::from_secs(3);
/// Longest wait for a compaction outcome. Compaction runs a model call.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(300);

pub struct ChatOpenCodeExtension;

impl Extension for ChatOpenCodeExtension {
    fn id(&self) -> &'static str {
        "chat-opencode"
    }

    fn register<'a>(&'a self, ctx: &'a mut RegisterCtx) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            ctx.services
                .service::<dyn ChatBackend>("opencode", Arc::new(OpenCodeChatBackend))?;
            Ok(())
        })
    }
}

pub struct OpenCodeChatBackend;

impl ChatBackend for OpenCodeChatBackend {
    fn open<'a>(
        &'a self,
        params: ChatSessionParams,
        tx: Sender<ChatEvent>,
    ) -> cap_chat::BoxFuture<'a, Result<Box<dyn ChatSession>>> {
        Box::pin(cap_chat::open_guarded(
            params.agent_loop,
            tx,
            move |tx| async move {
                let session = OpenCodeChatSession::spawn(&params, tx).await?;
                Ok(Box::new(session) as Box<dyn ChatSession>)
            },
        ))
    }
}

pub struct OpenCodeChatSession {
    client: OpenCodeClient,
    session_id: String,
    server: Option<OpenCodeServer>,
    pump: JoinHandle<()>,
    marker: Option<PathBuf>,
    tx: Sender<ChatEvent>,
    /// Compaction state shared with the event pump. One lock guards every
    /// transition, so exactly one owner settles each compaction.
    compaction: Arc<Mutex<CompactionState>>,
    /// Open question forms, shared with the event pump.
    forms: Forms,
}

#[derive(Default)]
struct CompactionState {
    /// The running `/compact` task. Whoever takes it settles the compaction.
    task: Option<JoinHandle<()>>,
    /// How the pump tells the task what the server did.
    signal: Option<UnboundedSender<CompactionSignal>>,
    /// An execution is running on the server.
    executing: bool,
    /// The running execution belongs to a compaction (or to one the user
    /// stopped), so its end must not finish a turn.
    skip_execution_end: bool,
    /// Accepted prompts with no finish yet: each gets one. `/compact` waits for
    /// them, so a turn's end cannot be taken for the compaction's.
    pending_prompts: usize,
    /// Prompts the server took into the running execution.
    delivered: usize,
    /// Prompts a stop finished while still in the server's inbox. It delivers
    /// them first, with the next execution.
    stale: usize,
}

enum CompactionSignal {
    /// `session.compaction.ended` (the summary) or `.failed` (the message).
    Outcome(Result<Option<String>, String>),
    /// The compaction's execution ended.
    Done(Option<String>),
}

/// Question fields by form id: what an answer needs to be addressed.
type Forms = Arc<Mutex<HashMap<String, Vec<FormField>>>>;

#[derive(Clone)]
struct FormField {
    key: String,
    multiple: bool,
    /// `(label, value)` of each option.
    options: Vec<(String, String)>,
}

fn lock_compaction(state: &Mutex<CompactionState>) -> std::sync::MutexGuard<'_, CompactionState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl OpenCodeChatSession {
    async fn spawn(params: &ChatSessionParams, tx: Sender<ChatEvent>) -> Result<Self> {
        let dir = session_dir(params);
        let model = effective_model(params.model.as_deref(), params.provider.as_deref());
        std::fs::create_dir_all(dir.join("config"))
            .with_context(|| format!("creating opencode chat dir {}", dir.display()))?;
        let config = write_config(
            &dir,
            model.as_deref(),
            params.host_tool_bridge.as_ref(),
            params.system_prompt.as_deref(),
        )?;
        let command = effective_command(&params.command, "opencode");

        let mut server = OpenCodeServer::spawn(
            command.clone(),
            opencode_args(0),
            opencode_env(&dir, &config),
            &params.agent_root,
        )
        .await?;
        let client = server.client();
        if let Err(e) = client.seed_credentials(&command).await {
            log_ev(
                "chat",
                "auth",
                &format!("host opencode login not applied: {e:#}"),
            );
        }
        let model = model.as_deref().and_then(ModelRef::parse);
        let session_result = match params.resume_session_id.as_deref() {
            Some(id) => resume_session(&client, id, model.as_ref()).await,
            None => client.create_session("tui-chat", model.as_ref()).await,
        };
        let session_id = match session_result {
            Ok(id) => id,
            Err(e) => {
                let _ = server.kill_and_wait(CLOSE_GRACE).await;
                return Err(e);
            }
        };
        // Marker in the SHARED session dir (params.session_dir, sibling to
        // pi's files) so the generic newest-wins resume resolution finds this
        // opencode session after a restart. Best-effort: a failed write only
        // costs resume, never the session.
        let marker = ensure_marker(&params.session_dir, &session_id);
        let mut events = match client.events().await {
            Ok(events) => events,
            Err(e) => {
                let _ = server.kill_and_wait(CLOSE_GRACE).await;
                return Err(e);
            }
        };
        let _ = tx
            .send(ChatEvent::SessionIdentity {
                id: session_id.clone(),
            })
            .await;
        let session_tx = tx.clone();
        let compaction = Arc::new(Mutex::new(CompactionState::default()));
        let forms = Forms::default();
        let pump = Pump {
            client: client.clone(),
            session_id: session_id.clone(),
            tx,
            compaction: compaction.clone(),
            forms: forms.clone(),
        };
        let pump = tokio::spawn(async move {
            loop {
                match events.next_event().await {
                    Ok(Some(event)) => {
                        if !pump.handle(&event).await {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(e) => {
                        let _ = pump
                            .tx
                            .send(ChatEvent::SessionClosed {
                                error: Some(e.to_string()),
                            })
                            .await;
                        return;
                    }
                }
            }
        });

        Ok(Self {
            client,
            session_id,
            server: Some(server),
            pump,
            marker,
            tx: session_tx,
            compaction,
            forms,
        })
    }
}

/// Turns the server's events into chat events for one session.
struct Pump {
    client: OpenCodeClient,
    session_id: String,
    tx: Sender<ChatEvent>,
    compaction: Arc<Mutex<CompactionState>>,
    forms: Forms,
}

impl Pump {
    /// False once the chat consumer is gone.
    async fn handle(&self, event: &OpenCodeEvent) -> bool {
        // The server is this chat's own, so sub-agent requests are approved too.
        if event.kind == "permission.asked" {
            if let (Some(session), Some(request)) = (&event.session_id, event.data["id"].as_str()) {
                if let Err(e) = self.client.reply_permission(session, request, "once").await {
                    log_ev("chat", "error", &format!("permission reply failed: {e:#}"));
                }
            }
            return true;
        }
        // Sub-agent sessions share the stream and produce no chat output.
        if event.session_id.as_deref() != Some(self.session_id.as_str()) {
            return true;
        }
        let Some(chat_event) = self.map(event) else {
            return true;
        };
        let copies = match chat_event {
            ChatEvent::TurnFinished { .. } => self.settle(event.kind.ends_with("interrupted")),
            _ => 1,
        };
        for _ in 0..copies {
            if self.tx.send(chat_event.clone()).await.is_err() {
                return false;
            }
        }
        true
    }

    /// How many accepted prompts an execution end finishes: those it took in
    /// (a steering prompt shares the turn it steers), or all of them after a
    /// stop. A prompt that missed this execution finishes with its own.
    fn settle(&self, interrupted: bool) -> usize {
        let mut state = lock_compaction(&self.compaction);
        let pending = state.pending_prompts;
        let settled = if interrupted {
            state.stale += pending.saturating_sub(state.delivered);
            pending
        } else {
            state.delivered.max(1).min(pending)
        };
        state.pending_prompts -= settled;
        settled
    }

    fn map(&self, event: &OpenCodeEvent) -> Option<ChatEvent> {
        let data = &event.data;
        let text = |pointer: &str| {
            data.pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        match event.kind.as_str() {
            // Only deltas: the `ended` events repeat the full text.
            "session.text.delta" => Some(ChatEvent::Delta {
                role: ChatRole::Assistant,
                text: text("/delta"),
            }),
            "session.reasoning.delta" => Some(ChatEvent::Delta {
                role: ChatRole::Thinking,
                text: text("/delta"),
            }),
            // The question tool shows as the question itself.
            kind if kind.starts_with("session.tool.")
                && event.tool_name.as_deref() == Some("question") =>
            {
                None
            }
            "session.tool.called" => Some(ChatEvent::ToolCall {
                id: text("/id"),
                name: event.tool_name.clone().unwrap_or_default(),
                args: data.get("input").map(Value::to_string).unwrap_or_default(),
            }),
            "session.tool.success" => Some(ChatEvent::ToolOutput {
                id: text("/id"),
                text: data["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                is_error: false,
                done: true,
            }),
            "session.tool.failed" => Some(ChatEvent::ToolOutput {
                id: text("/id"),
                text: text("/error/message"),
                is_error: true,
                done: true,
            }),
            "form.created" => self.question(&data["form"]),
            "form.replied" => {
                let id = text("/id");
                let fields = self.forms().remove(&id)?;
                // The chat shows labels, the server holds values.
                let label = |field: &FormField, value: String| {
                    field
                        .options
                        .iter()
                        .find(|(_, option)| *option == value)
                        .map_or(value, |(label, _)| label.clone())
                };
                Some(ChatEvent::QuestionResolved {
                    request_id: id,
                    answers: fields
                        .iter()
                        .map(|field| {
                            answer_list(&data["answer"][&field.key])
                                .into_iter()
                                .map(|value| label(field, value))
                                .collect()
                        })
                        .collect(),
                    rejected: false,
                })
            }
            "form.cancelled" => {
                let id = text("/id");
                self.forms().remove(&id)?;
                Some(ChatEvent::QuestionResolved {
                    request_id: id,
                    answers: vec![],
                    rejected: true,
                })
            }
            "session.compaction.started" if data["reason"] == "manual" => {
                lock_compaction(&self.compaction).skip_execution_end = true;
                None
            }
            "session.compaction.ended" | "session.compaction.failed"
                if data["reason"] == "manual" =>
            {
                let outcome = if event.kind.ends_with("ended") {
                    Ok(data["text"].as_str().map(str::to_string))
                } else {
                    Err(text("/error/message"))
                };
                if let Some(signal) = &lock_compaction(&self.compaction).signal {
                    let _ = signal.send(CompactionSignal::Outcome(outcome));
                }
                None
            }
            "session.inbox.delivered" => {
                let mut state = lock_compaction(&self.compaction);
                if state.stale > 0 {
                    state.stale -= 1;
                } else {
                    state.delivered += 1;
                }
                None
            }
            "session.execution.started" => {
                let mut state = lock_compaction(&self.compaction);
                state.executing = true;
                state.delivered = 0;
                // A new execution never belongs to an earlier compaction.
                state.skip_execution_end = false;
                None
            }
            "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted" => {
                let error = match event.kind.as_str() {
                    "session.execution.failed" => Some(text("/error/message")),
                    // A user stop ends the turn without an error.
                    "session.execution.interrupted" if data["reason"] != "user" => {
                        Some(format!("opencode turn interrupted: {}", text("/reason")))
                    }
                    _ => None,
                };
                let mut state = lock_compaction(&self.compaction);
                state.executing = false;
                if state.task.is_some() || state.skip_execution_end {
                    state.skip_execution_end = false;
                    if let Some(signal) = &state.signal {
                        let _ = signal.send(CompactionSignal::Done(error));
                    }
                    return None;
                }
                Some(ChatEvent::TurnFinished {
                    ok: error.is_none(),
                    error,
                })
            }
            _ => None,
        }
    }

    fn forms(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<FormField>>> {
        self.forms.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A `question` form as a chat question. Other forms are ignored.
    fn question(&self, form: &Value) -> Option<ChatEvent> {
        if form["metadata"]["kind"] != "question" {
            return None;
        }
        let id = form["id"].as_str()?.to_string();
        let mut fields = Vec::new();
        let mut questions = Vec::new();
        for field in form["fields"].as_array().into_iter().flatten() {
            let string = |value: &Value| value.as_str().unwrap_or_default().to_string();
            let Some(key) = field["key"].as_str() else {
                continue;
            };
            let multiple = field["type"] == "multiselect";
            let options = field["options"].as_array().cloned().unwrap_or_default();
            fields.push(FormField {
                key: key.to_string(),
                multiple,
                options: options
                    .iter()
                    .map(|o| (string(&o["label"]), string(&o["value"])))
                    .collect(),
            });
            questions.push(QuestionInfo {
                header: string(&field["title"]),
                question: string(&field["description"]),
                options: options
                    .iter()
                    .map(|o| QuestionOption {
                        label: string(&o["label"]),
                        description: string(&o["description"]),
                    })
                    .collect(),
                multiple,
                custom: field["custom"].as_bool().unwrap_or(false),
            });
        }
        // An unreadable form must still surface, else the agent waits on a
        // question the UI never showed.
        if questions.is_empty() {
            return Some(ChatEvent::Error(format!(
                "question {id} could not be parsed; answer it in opencode's own UI"
            )));
        }
        self.forms().insert(id.clone(), fields);
        Some(ChatEvent::QuestionAsked {
            request_id: id,
            questions,
        })
    }
}

fn answer_list(answer: &Value) -> Vec<String> {
    match answer {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        Value::String(text) => vec![text.clone()],
        _ => vec![],
    }
}

/// Reuse an explicit resume id, and select the configured model again so a
/// change in `agent.yaml` takes effect. A lookup error or missing session fails
/// closed: silently starting a fresh session would lose conversation context.
async fn resume_session(
    client: &OpenCodeClient,
    id: &str,
    model: Option<&ModelRef>,
) -> Result<String> {
    let id = resume_outcome(id, client.session_exists(id).await)?;
    if let Some(model) = model {
        client.select_model(&id, model).await?;
    }
    Ok(id)
}

fn resume_outcome(id: &str, lookup: Result<bool>) -> Result<String> {
    match lookup.with_context(|| format!("looking up opencode session {id}"))? {
        true => Ok(id.to_string()),
        false => anyhow::bail!("opencode session {id} not found; refusing to start a fresh one"),
    }
}

/// Find the existing marker whose header id matches, else write a new one:
/// `{millis:013}_{id}.jsonl`, first line
/// {"type":"session","id":"<id>","backend":"opencode"}. Returns the path.
fn ensure_marker(shared_dir: &Path, session_id: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(shared_dir).ok()?;
    if let Ok(entries) = std::fs::read_dir(shared_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(first_line) = read_first_line(&path) else {
                continue;
            };
            let Ok(header) = serde_json::from_str::<serde_json::Value>(&first_line) else {
                continue;
            };
            if header.get("id").and_then(|v| v.as_str()) == Some(session_id)
                && header.get("backend").and_then(|v| v.as_str()) == Some("opencode")
            {
                return Some(path);
            }
        }
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    let path = shared_dir.join(format!("{millis:013}_{session_id}.jsonl"));
    let header = serde_json::json!({ "type": "session", "id": session_id, "backend": "opencode" });
    std::fs::write(&path, format!("{header}\n")).ok()?;
    Some(path)
}

/// Read only the first line of `path`, without loading the rest of the file
/// into memory — candidate marker files share a dir with full pi/codex
/// transcripts, which can be large.
fn read_first_line(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    let trimmed_len = line.trim_end_matches(['\n', '\r']).len();
    line.truncate(trimmed_len);
    Some(line)
}

/// Freshen the marker mtime so chat-web's mtime-based idle expiry counts
/// this session as active. (`File::set_modified`, MSRV 1.83-ok.)
fn touch_marker(marker: Option<&Path>) {
    if let Some(p) = marker {
        if let Ok(f) = std::fs::File::options().append(true).open(p) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

impl OpenCodeChatSession {
    /// Finish a turn that did not start, once, with an error.
    async fn reject_turn(&self, error: &str) {
        let _ = self
            .tx
            .send(ChatEvent::TurnFinished {
                ok: false,
                error: Some(error.to_owned()),
            })
            .await;
    }

    /// Ask for a compaction and settle the turn in a task, from the events.
    async fn start_compaction(&mut self) {
        let client = self.client.clone();
        let session_id = self.session_id.clone();
        let tx = self.tx.clone();
        let state = self.compaction.clone();
        let turn_running;
        let already_running = {
            let mut guard = lock_compaction(&self.compaction);
            let running = guard.task.is_some();
            turn_running = guard.pending_prompts > 0;
            if !running && !turn_running {
                let (signal, signals) = tokio::sync::mpsc::unbounded_channel();
                guard.signal = Some(signal);
                // The task settles through the same lock, so it waits until its
                // handle is stored below.
                guard.task = Some(tokio::spawn(async move {
                    let result = compaction_result(&client, &session_id, signals).await;
                    {
                        let mut guard = lock_compaction(&state);
                        guard.signal = None;
                        if guard.task.take().is_none() {
                            return;
                        }
                    }
                    let finished = match result {
                        Ok(summary) => {
                            let _ = tx.send(ChatEvent::Compacted { summary }).await;
                            ChatEvent::TurnFinished {
                                ok: true,
                                error: None,
                            }
                        }
                        Err(error) => ChatEvent::TurnFinished {
                            ok: false,
                            error: Some(error),
                        },
                    };
                    let _ = tx.send(finished).await;
                }));
            }
            running
        };
        if already_running {
            self.reject_turn("compaction already running").await;
        } else if turn_running {
            self.reject_turn("a turn is running; compact after it finishes")
                .await;
        }
    }

    /// Cancel the running compaction and settle it as aborted, once.
    async fn abort_compaction(&mut self) {
        let task = {
            let mut state = lock_compaction(&self.compaction);
            let task = state.task.take();
            if task.is_some() {
                state.signal = None;
                state.skip_execution_end = state.executing;
            }
            task
        };
        if let Some(task) = task {
            task.abort();
            self.reject_turn("aborted").await;
        }
    }
}

/// The summary of the compaction, or why there is none. The HTTP response is
/// only an acknowledgement; the events carry the result.
async fn compaction_result(
    client: &OpenCodeClient,
    session_id: &str,
    mut signals: UnboundedReceiver<CompactionSignal>,
) -> Result<Option<String>, String> {
    let run = async {
        client
            .compact(session_id)
            .await
            .map_err(|e| format!("{e:#}"))?;
        match signals.recv().await {
            Some(CompactionSignal::Outcome(outcome)) => {
                // Wait for the execution end, so it stays in this window.
                let _ = tokio::time::timeout(IDLE_GRACE, signals.recv()).await;
                outcome
            }
            Some(CompactionSignal::Done(Some(error))) => Err(error),
            _ => Err("compaction ended without a result".to_string()),
        }
    };
    tokio::time::timeout(COMPACT_TIMEOUT, run)
        .await
        .unwrap_or_else(|_| Err("compaction timed out".to_string()))
}

impl ChatSession for OpenCodeChatSession {
    fn send_turn(&mut self, prompt: String) -> cap_chat::BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            touch_marker(self.marker.as_deref());
            // `/compact` runs the native compaction and never reaches the model
            // as a prompt. The API has no instruction field, so any
            // instructions are ignored.
            if cap_chat::parse_compact_command(&prompt).is_some() {
                self.start_compaction().await;
                return Ok(());
            }
            let compacting = {
                let mut state = lock_compaction(&self.compaction);
                let compacting = state.task.is_some();
                if !compacting {
                    state.pending_prompts += 1;
                }
                compacting
            };
            if compacting {
                self.reject_turn("compaction running; wait for it to finish")
                    .await;
                return Ok(());
            }
            let sent = self.client.send_prompt(&self.session_id, &prompt).await;
            if sent.is_err() {
                let mut state = lock_compaction(&self.compaction);
                state.pending_prompts = state.pending_prompts.saturating_sub(1);
            }
            sent
        })
    }

    fn answer_question(
        &mut self,
        request_id: String,
        answers: Vec<Vec<String>>,
    ) -> cap_chat::BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let fields = self
                .forms
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&request_id)
                .cloned()
                .with_context(|| format!("unknown opencode question {request_id}"))?;
            let mut answer = serde_json::Map::new();
            for (field, chosen) in fields.iter().zip(answers) {
                // A custom answer is not an option label and passes unchanged.
                let mut values = chosen.into_iter().map(|label| {
                    field
                        .options
                        .iter()
                        .find(|(option, _)| *option == label)
                        .map_or(label, |(_, value)| value.clone())
                });
                let value = if field.multiple {
                    json!(values.collect::<Vec<_>>())
                } else {
                    match values.next() {
                        Some(value) => json!(value),
                        None => continue,
                    }
                };
                answer.insert(field.key.clone(), value);
            }
            self.client
                .reply_form(&self.session_id, &request_id, &Value::Object(answer))
                .await
        })
    }

    fn abort(&mut self) -> cap_chat::BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.abort_compaction().await;
            self.client.interrupt(&self.session_id).await
        })
    }

    fn close(self: Box<Self>) -> cap_chat::BoxFuture<'static, Result<()>> {
        let mut this = *self;
        Box::pin(async move {
            this.pump.abort();
            if let Some(task) = lock_compaction(&this.compaction).task.take() {
                task.abort();
            }
            if let Some(mut server) = this.server.take() {
                server.kill_and_wait(CLOSE_GRACE).await?;
            }
            Ok(())
        })
    }
}

fn session_dir(params: &ChatSessionParams) -> PathBuf {
    params.session_dir.join("opencode")
}

/// opencode wants `provider/model`. Fold the separate provider field in when the
/// model isn't already qualified with a `/`.
fn effective_model(model: Option<&str>, provider: Option<&str>) -> Option<String> {
    let model = model?;
    match provider {
        Some(p) if !p.is_empty() && !model.contains('/') => Some(format!("{p}/{model}")),
        _ => Some(model.to_string()),
    }
}

fn opencode_args(port: u16) -> Vec<OsString> {
    vec![
        OsString::from("serve"),
        OsString::from("--hostname"),
        OsString::from("127.0.0.1"),
        OsString::from("--port"),
        OsString::from(port.to_string()),
    ]
}

/// Write `config/opencode.json` and return this process's config. OpenCode takes no
/// system prompt with a prompt, so it goes into an `instructions` file.
fn write_config(
    session_dir: &Path,
    model: Option<&str>,
    bridge: Option<&cap_chat::HostToolBridge>,
    system_prompt: Option<&str>,
) -> Result<String> {
    write_opencode_config(session_dir, model, bridge)?;
    let mut config = opencode_config(model, bridge);
    // Chats share the session folder, so the file is named by its content and
    // only this process's config lists it.
    if let Some(prompt) = system_prompt.filter(|prompt| !prompt.is_empty()) {
        let mut hasher = std::hash::DefaultHasher::new();
        prompt.hash(&mut hasher);
        let path = session_dir
            .join("config")
            .join(format!("system-prompt-{:016x}.md", hasher.finish()));
        std::fs::write(&path, prompt).with_context(|| format!("writing {}", path.display()))?;
        config["instructions"] = json!([std::path::absolute(&path)?]);
    }
    Ok(config.to_string())
}

fn opencode_env(session_dir: &Path, config: &str) -> Vec<(OsString, OsString)> {
    let config_dir = session_dir.join("config");
    [
        ("AGENT_SESSION_DIR", session_dir.as_os_str().to_os_string()),
        (
            "OPENCODE_CONFIG",
            config_dir.join("opencode.json").into_os_string(),
        ),
        ("OPENCODE_CONFIG_DIR", config_dir.into_os_string()),
        ("OPENCODE_CONFIG_CONTENT", OsString::from(config)),
        ("XDG_DATA_HOME", session_dir.join("data").into_os_string()),
        ("XDG_STATE_HOME", session_dir.join("state").into_os_string()),
        ("XDG_CACHE_HOME", session_dir.join("cache").into_os_string()),
    ]
    .into_iter()
    .map(|(key, value)| (OsString::from(key), value))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_chat::{ChatRole, ChatSessionParams};
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::sync::mpsc::Receiver;

    #[test]
    fn effective_model_folds_provider_in() {
        assert_eq!(
            effective_model(Some("minimax-m3"), Some("opencode-go")),
            Some("opencode-go/minimax-m3".to_string())
        );
    }

    #[test]
    fn effective_model_leaves_already_qualified_model_alone() {
        assert_eq!(
            effective_model(Some("anthropic/claude-sonnet"), Some("opencode-go")),
            Some("anthropic/claude-sonnet".to_string())
        );
    }

    #[test]
    fn effective_model_no_model_returns_none() {
        assert_eq!(effective_model(None, Some("x")), None);
    }

    #[test]
    fn ensure_marker_writes_header_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = ensure_marker(dir.path(), "sess-1").unwrap();
        let filename = path.file_name().unwrap().to_str().unwrap();
        assert!(filename.ends_with("_sess-1.jsonl"), "{filename}");
        let (millis, _) = filename.split_once('_').unwrap();
        assert_eq!(millis.len(), 13);

        let contents = std::fs::read_to_string(&path).unwrap();
        let header: serde_json::Value =
            serde_json::from_str(contents.lines().next().unwrap()).unwrap();
        assert_eq!(
            header,
            serde_json::json!({ "type": "session", "id": "sess-1", "backend": "opencode" })
        );

        let second = ensure_marker(dir.path(), "sess-1").unwrap();
        assert_eq!(second, path);
    }

    #[test]
    fn ensure_marker_finds_match_among_large_sibling_transcripts() {
        // The shared sessions dir also holds full pi/codex transcripts, which
        // can be large; ensure_marker must only need each file's first line
        // to find the right session, not the whole contents.
        let dir = tempfile::tempdir().unwrap();

        let other_header =
            serde_json::json!({ "type": "session", "id": "other-sess", "backend": "pi" });
        let mut other = format!("{other_header}\n");
        other.push_str(&"x".repeat(8 * 1024 * 1024));
        std::fs::write(dir.path().join("0000000000001_other-sess.jsonl"), other).unwrap();

        let path = ensure_marker(dir.path(), "sess-1").unwrap();
        let filename = path.file_name().unwrap().to_str().unwrap();
        assert!(filename.ends_with("_sess-1.jsonl"), "{filename}");

        // Calling again must find (not recreate) the marker just written,
        // even with the large sibling file still present.
        let second = ensure_marker(dir.path(), "sess-1").unwrap();
        assert_eq!(second, path);
    }

    #[tokio::test]
    async fn registers_chat_backend_under_opencode() {
        let temp = tempfile::tempdir().unwrap();
        let paths = host_api::HostPaths::new(temp.path()).unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let mut ctx = host_api::RegisterCtx {
            bus: host_api::EventBus::new(),
            http: host_api::HttpRegistry::disabled(),
            foreground: host_api::ForegroundRegistry::default(),
            services: host_api::ServiceRegistry::default(),
            paths,
            config: host_api::ConfigStore::default(),
            shutdown: host_api::ShutdownToken::new(rx),
        };

        ChatOpenCodeExtension.register(&mut ctx).await.unwrap();
        assert!(ctx
            .services
            .get_named::<dyn ChatBackend>("opencode")
            .is_ok());
        assert!(ctx.services.get_named::<dyn ChatBackend>("pi").is_err());
    }

    #[test]
    fn opencode_session_params_use_tui_session_dir_as_root() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = temp.path().join("data").join("tui").join("sessions");
        let params = ChatSessionParams::builder("", temp.path(), &sessions).build();
        assert_eq!(session_dir(&params), sessions.join("opencode"));
    }

    fn write_script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-opencode.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    async fn next_event(rx: &mut Receiver<ChatEvent>) -> ChatEvent {
        tokio::time::timeout(Duration::from_secs(6), rx.recv())
            .await
            .expect("timed out waiting for ChatEvent")
            .expect("chat event channel closed")
    }

    /// An OpenCode 2.x server: Basic auth with the password from the
    /// environment, HTML for unknown routes, exit 143 on SIGTERM. The prompt
    /// text and marker files in the agent root pick the behaviour.
    const FAKE_SERVER: &str = r#"[ "$1" = auth ] && { echo '[]'; exit 0; }
PORT=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) shift; PORT="$1" ;;
  esac
  shift
done
echo $$ > server.pid
printf '%s' "$OPENCODE_CONFIG_CONTENT" > config.env
exec python3 - "$PORT" <<'PY'
import base64, json, os, queue, signal, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

signal.signal(signal.SIGTERM, lambda *_: os._exit(143))
AUTH = "Basic " + base64.b64encode(("opencode:" + os.environ["OPENCODE_PASSWORD"]).encode()).decode()
events = queue.Queue()
running = False
queued = 0

def emit(kind, session="ses_1", **data):
    events.put({"id": "evt", "type": kind, "data": dict(sessionID=session, **data)})

def start():
    global running
    running = True
    emit("session.execution.started")

def end(outcome="succeeded", **data):
    global running
    running = False
    emit("session.execution." + outcome, **data)

def reply():
    emit("permission.asked", id="per_1")
    emit("session.text.delta", session="ses_sub", delta="SUB")
    emit("session.execution.succeeded", session="ses_sub")
    emit("session.reasoning.delta", delta="hmm")
    emit("session.reasoning.ended", text="hmm")
    emit("session.text.delta", delta="po")
    emit("session.text.delta", delta="ng")
    emit("session.text.ended", text="pong")
    emit("session.tool.input.started", id="call_1", name="dar_echo")
    emit("session.tool.called", id="call_1", input={"text": "hi"})
    emit("session.tool.success", id="call_1", content=[{"type": "text", "text": "HI"}])
    emit("session.tool.input.started", id="call_2", name="dar_echo")
    emit("session.tool.called", id="call_2", input={})
    emit("session.tool.failed", id="call_2", error={"message": "needs text"})
    emit("session.tool.input.started", id="call_3", name="question")
    emit("session.tool.called", id="call_3", input={})
    emit("session.tool.success", id="call_3", content=[])
    end()

def form():
    fields = [
        {"key": "q0", "title": "Pick", "description": "Which one?", "type": "string",
         "options": [{"value": "A", "label": "A", "description": "first"}], "custom": True},
        {"key": "q1", "title": "Many", "description": "Which ones?", "type": "multiselect",
         "options": [{"value": "x", "label": "X"}, {"value": "y", "label": "Y"}]},
    ]
    events.put({"id": "evt", "type": "form.created", "data": {"form": {
        "id": "frm_1", "sessionID": "ses_1", "metadata": {"kind": "question"}, "fields": fields}}})

def compact():
    global running
    start()
    emit("session.compaction.started", reason="manual")
    if os.path.exists("fail-compact"):
        emit("session.compaction.failed", reason="manual", error={"message": "Nothing to compact yet"})
    else:
        emit("session.compaction.ended", reason="manual", text="the summary")
    if os.path.exists("late-execution-end"):
        threading.Timer(1.0, end).start()
    elif os.path.exists("no-execution-end"):
        running = False
    else:
        end()

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def _send(self, code, kind="application/json", body=b""):
        self.send_response(code)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def _json(self, obj):
        self._send(200, body=json.dumps(obj).encode())
    def _denied(self):
        if self.headers.get("authorization") == AUTH:
            return False
        self._send(401)
        return True
    def do_GET(self):
        if self._denied(): return
        if self.path == "/api/info":
            return self._json({"version": "2.5.1"})
        if self.path == "/api/session/ses_1":
            return self._json({"data": {"id": "ses_1"}})
        if self.path.startswith("/api/session/"):
            return self._send(404)
        if self.path == "/api/event":
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            while True:
                self.wfile.write(("data: " + json.dumps(events.get()) + "\n\n").encode())
                self.wfile.flush()
        self._send(200, "text/html", b"<html></html>")
    def do_POST(self):
        if self._denied(): return
        body = self.rfile.read(int(self.headers.get("content-length", "0") or "0")).decode()
        with open("requests.log", "a") as f:
            f.write(self.path + " " + (body or "null") + "\n")
        if self.path == "/api/session":
            return self._json({"data": {"id": "ses_1"}})
        self._json({"data": {}})
        global queued
        if self.path == "/api/session/ses_1/prompt":
            text = json.loads(body)["text"]
            if text == "late":
                # Arrives as the running turn ends, so it starts its own turn.
                end()
            if not running:
                start()
            if text == "queued":
                # Stays in the inbox until the next prompt.
                queued += 1
                return
            for _ in range(queued + 1):
                emit("session.inbox.delivered", inboxID="msg")
            queued = 0
            if text == "late":
                end("failed", error={"message": "boom"})
            elif text == "ask":
                form()
            elif text == "reject":
                end("failed", error={"message": "boom"})
            elif text != "hold":
                reply()
        elif self.path == "/api/session/ses_1/form/frm_1/reply":
            emit("form.replied", id="frm_1", answer=json.loads(body)["answer"])
            end()
        elif self.path == "/api/session/ses_1/interrupt":
            if running:
                end("interrupted", reason="user")
        elif self.path == "/api/session/ses_1/compact":
            if not os.path.exists("hang-compact"):
                compact()

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY"#;

    fn builder(temp: &Path) -> cap_chat::ChatSessionParamsBuilder {
        let script = write_script(temp, FAKE_SERVER);
        ChatSessionParams::builder(script.to_str().unwrap(), temp, &temp.join("sessions"))
    }

    async fn open(params: ChatSessionParams) -> (Box<dyn ChatSession>, Receiver<ChatEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let session = OpenCodeChatBackend.open(params, tx).await.unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::SessionIdentity { id } if id == "ses_1"
        ));
        (session, rx)
    }

    /// Events up to and including the next finish.
    async fn turn(rx: &mut Receiver<ChatEvent>) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let event = next_event(rx).await;
            seen.push(format!("{event:?}"));
            if matches!(event, ChatEvent::TurnFinished { .. }) {
                return seen;
            }
        }
    }

    fn finished(ok: bool, error: Option<&str>) -> String {
        format!(
            "{:?}",
            ChatEvent::TurnFinished {
                ok,
                error: error.map(str::to_string)
            }
        )
    }

    async fn assert_nothing_else(session: Box<dyn ChatSession>, rx: &mut Receiver<ChatEvent>) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        ChatSession::close(session).await.unwrap();
        assert!(rx.try_recv().is_err(), "no further chat event");
    }

    fn requests(temp: &Path) -> Vec<(String, Value)> {
        std::fs::read_to_string(temp.join("requests.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (path, body) = line.split_once(' ').unwrap();
                (path.to_string(), serde_json::from_str(body).unwrap())
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_streams_once_with_tools_and_approves_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;
        session.send_turn("hello".to_string()).await.unwrap();

        let delta = |role, text: &str| {
            format!(
                "{:?}",
                ChatEvent::Delta {
                    role,
                    text: text.into()
                }
            )
        };
        let call = |id: &str, args: &str| {
            format!(
                "{:?}",
                ChatEvent::ToolCall {
                    id: id.into(),
                    name: "dar_echo".into(),
                    args: args.into()
                }
            )
        };
        let output = |id: &str, text: &str, is_error| {
            format!(
                "{:?}",
                ChatEvent::ToolOutput {
                    id: id.into(),
                    text: text.into(),
                    is_error,
                    done: true
                }
            )
        };
        assert_eq!(
            turn(&mut rx).await,
            vec![
                delta(ChatRole::Thinking, "hmm"),
                delta(ChatRole::Assistant, "po"),
                delta(ChatRole::Assistant, "ng"),
                call("call_1", r#"{"text":"hi"}"#),
                output("call_1", "HI", false),
                call("call_2", "{}"),
                output("call_2", "needs text", true),
                finished(true, None),
            ]
        );
        assert_nothing_else(session, &mut rx).await;
        assert!(requests(temp.path()).contains(&(
            "/api/session/ses_1/permission/per_1/reply".to_string(),
            json!({ "decision": "once" })
        )));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn steer_stop_and_provider_error() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;

        session.send_turn("hold".to_string()).await.unwrap();
        session.send_turn("hold".to_string()).await.unwrap();
        session.abort().await.unwrap();
        // One finish for each accepted message.
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);

        session.send_turn("reject".to_string()).await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(false, Some("boom"))]);
        assert_nothing_else(session, &mut rx).await;
        let prompts = requests(temp.path())
            .into_iter()
            .filter(|(path, _)| path == "/api/session/ses_1/prompt")
            .count();
        assert_eq!(prompts, 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_prompt_that_misses_the_running_turn_keeps_its_own_finish() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;

        session.send_turn("hold".to_string()).await.unwrap();
        session.send_turn("late".to_string()).await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_eq!(turn(&mut rx).await, vec![finished(false, Some("boom"))]);
        assert_nothing_else(session, &mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopped_steering_prompt_is_not_counted_again_when_delivered_later() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;

        session.send_turn("hold".to_string()).await.unwrap();
        session.send_turn("queued".to_string()).await.unwrap();
        session.abort().await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);

        session.send_turn("hold".to_string()).await.unwrap();
        session.send_turn("late".to_string()).await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_eq!(turn(&mut rx).await, vec![finished(false, Some("boom"))]);
        assert_nothing_else(session, &mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_form_is_asked_answered_and_resolved() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;
        session.send_turn("ask".to_string()).await.unwrap();

        let ChatEvent::QuestionAsked {
            request_id,
            questions,
        } = next_event(&mut rx).await
        else {
            panic!("expected a question");
        };
        assert_eq!(request_id, "frm_1");
        assert_eq!(
            serde_json::to_value(&questions).unwrap(),
            json!([
                {"header": "Pick", "question": "Which one?", "multiple": false, "custom": true,
                 "options": [{"label": "A", "description": "first"}]},
                {"header": "Many", "question": "Which ones?", "multiple": true, "custom": false,
                 "options": [{"label": "X", "description": ""}, {"label": "Y", "description": ""}]},
            ])
        );
        let answers = vec![
            vec!["A".to_string()],
            vec!["X".to_string(), "Y".to_string()],
        ];
        session
            .answer_question(request_id, answers.clone())
            .await
            .unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            ChatEvent::QuestionResolved { request_id, answers: resolved, rejected: false }
                if request_id == "frm_1" && resolved == answers
        ));
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_nothing_else(session, &mut rx).await;
        assert!(requests(temp.path()).contains(&(
            "/api/session/ses_1/form/frm_1/reply".to_string(),
            json!({ "answer": { "q0": "A", "q1": ["x", "y"] } })
        )));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_system_prompt_is_an_instructions_file() {
        let temp = tempfile::tempdir().unwrap();
        let params = builder(temp.path())
            .system_prompt(Some("exact identity context\n".to_string()))
            .build();
        let (mut session, mut rx) = open(params).await;
        session.send_turn("hello".to_string()).await.unwrap();
        turn(&mut rx).await;
        ChatSession::close(session).await.unwrap();

        let file = instructions_file(temp.path());
        assert!(file.is_absolute(), "{file:?}");
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "exact identity context\n"
        );
        assert!(requests(temp.path()).contains(&(
            "/api/session/ses_1/prompt".to_string(),
            json!({ "text": "hello" })
        )));
    }

    /// The instructions file in the config the last server started with.
    fn instructions_file(temp: &Path) -> PathBuf {
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(temp.join("config.env")).unwrap())
                .unwrap();
        PathBuf::from(config["instructions"][0].as_str().unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chats_sharing_a_session_folder_keep_their_own_system_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for prompt in ["first chat", "second chat"] {
            let params = builder(temp.path())
                .system_prompt(Some(prompt.to_string()))
                .build();
            let (session, _rx) = open(params).await;
            files.push((instructions_file(temp.path()), prompt));
            ChatSession::close(session).await.unwrap();
        }
        for (file, prompt) in files {
            assert_eq!(std::fs::read_to_string(file).unwrap(), prompt);
        }
    }

    const SUMMARY: &str = r#"Compacted { summary: Some("the summary") }"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn compact_settles_once_with_the_summary_or_the_error() {
        let temp = tempfile::tempdir().unwrap();
        // No model is configured: compaction no longer needs one.
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;

        session
            .send_turn("/compact keep the plan".to_string())
            .await
            .unwrap();
        assert_eq!(
            turn(&mut rx).await,
            vec![SUMMARY.to_string(), finished(true, None)]
        );

        std::fs::write(temp.path().join("fail-compact"), "").unwrap();
        session.send_turn("/compact".to_string()).await.unwrap();
        assert_eq!(
            turn(&mut rx).await,
            vec![finished(false, Some("Nothing to compact yet"))]
        );
        assert_nothing_else(session, &mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn compact_during_a_running_turn_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;

        session.send_turn("hold".to_string()).await.unwrap();
        session.send_turn("/compact".to_string()).await.unwrap();
        assert_eq!(
            turn(&mut rx).await,
            vec![finished(
                false,
                Some("a turn is running; compact after it finishes")
            )]
        );
        session.abort().await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(true, None)]);
        assert_nothing_else(session, &mut rx).await;
        assert!(!requests(temp.path())
            .iter()
            .any(|(path, _)| path.ends_with("/compact")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_settles_a_stalled_compaction_once() {
        let temp = tempfile::tempdir().unwrap();
        let (mut session, mut rx) = open(builder(temp.path()).build()).await;
        std::fs::write(temp.path().join("hang-compact"), "").unwrap();

        session.send_turn("/compact".to_string()).await.unwrap();
        session.send_turn("/compact".to_string()).await.unwrap();
        assert_eq!(
            turn(&mut rx).await,
            vec![finished(false, Some("compaction already running"))]
        );
        session.send_turn("hello".to_string()).await.unwrap();
        assert_eq!(
            turn(&mut rx).await,
            vec![finished(
                false,
                Some("compaction running; wait for it to finish")
            )]
        );
        session.abort().await.unwrap();
        assert_eq!(turn(&mut rx).await, vec![finished(false, Some("aborted"))]);

        // The next turn still finishes.
        session.send_turn("hello".to_string()).await.unwrap();
        assert_eq!(turn(&mut rx).await.pop(), Some(finished(true, None)));
        assert_nothing_else(session, &mut rx).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_compaction_window_covers_a_late_or_missing_execution_end() {
        for marker in ["late-execution-end", "no-execution-end"] {
            let temp = tempfile::tempdir().unwrap();
            let (mut session, mut rx) = open(builder(temp.path()).build()).await;
            std::fs::write(temp.path().join(marker), "").unwrap();

            session.send_turn("/compact".to_string()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            session.send_turn("hello".to_string()).await.unwrap();
            assert_eq!(
                turn(&mut rx).await,
                vec![finished(
                    false,
                    Some("compaction running; wait for it to finish")
                )],
                "{marker}"
            );
            assert_eq!(
                turn(&mut rx).await,
                vec![SUMMARY.to_string(), finished(true, None)],
                "{marker}"
            );
            // The window does not swallow the next turn.
            tokio::time::sleep(Duration::from_millis(100)).await;
            session.send_turn("hello".to_string()).await.unwrap();
            assert_eq!(
                turn(&mut rx).await.pop(),
                Some(finished(true, None)),
                "{marker}"
            );
            assert_nothing_else(session, &mut rx).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_reuses_the_session_selects_the_model_and_touches_the_marker() {
        let temp = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let session = OpenCodeChatSession::spawn(&builder(temp.path()).build(), tx)
            .await
            .unwrap();
        let marker = session.marker.clone().expect("marker written on spawn");
        ChatSession::close(Box::new(session)).await.unwrap();
        let mtime_before = std::fs::metadata(&marker).unwrap().modified().unwrap();

        let params = builder(temp.path())
            .resume_session_id(Some("ses_1".to_string()))
            .model(Some("acme/m1".to_string()))
            .build();
        let (mut session, mut rx) = open(params).await;
        assert!(requests(temp.path()).contains(&(
            "/api/session/ses_1/model".to_string(),
            json!({ "model": { "providerID": "acme", "id": "m1" } })
        )));
        let markers = std::fs::read_dir(temp.path().join("sessions"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
            .count();
        assert_eq!(markers, 1, "resume must not create a second marker");

        tokio::time::sleep(Duration::from_millis(50)).await;
        session.send_turn("hi".to_string()).await.unwrap();
        turn(&mut rx).await;
        assert!(std::fs::metadata(&marker).unwrap().modified().unwrap() > mtime_before);
        ChatSession::close(session).await.unwrap();
    }

    fn server_pid(temp: &Path) -> u32 {
        std::fs::read_to_string(temp.join("server.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resume_unknown_id_fails_closed_and_cleans_up_server() {
        let temp = tempfile::tempdir().unwrap();
        let params = builder(temp.path())
            .resume_session_id(Some("missing".to_string()))
            .build();
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let err = OpenCodeChatSession::spawn(&params, tx)
            .await
            .err()
            .expect("missing resume id must fail");
        assert!(err.to_string().contains("not found"), "{err}");
        let markers = std::fs::read_dir(temp.path().join("sessions"))
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(markers, 0, "no marker for a failed resume");
        assert_process_dead(server_pid(temp.path())).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_stops_the_server() {
        let temp = tempfile::tempdir().unwrap();
        let (session, _rx) = open(builder(temp.path()).build()).await;
        ChatSession::close(session).await.unwrap();
        assert_process_dead(server_pid(temp.path())).await;
    }

    #[test]
    fn resume_lookup_error_fails_closed() {
        let err = resume_outcome("sess-1", Err(anyhow::anyhow!("boom"))).unwrap_err();
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
        assert_eq!(resume_outcome("sess-1", Ok(true)).unwrap(), "sess-1");
        assert!(resume_outcome("sess-1", Ok(false)).is_err());
    }

    async fn assert_process_dead(pid: u32) {
        let pgid = nix::unistd::Pid::from_raw(pid as i32);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if nix::sys::signal::kill(pgid, None).is_err() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child {pid} still alive"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
