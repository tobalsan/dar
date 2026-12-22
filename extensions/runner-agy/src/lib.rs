//! Antigravity CLI runner extension — drives `agy acp` (Agent Client Protocol,
//! JSON-RPC 2.0 over stdio) as one long-lived child per run.

use std::ffi::OsString;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use cap_runner::{
    ExitKind, HostToolBridge, KillReason, RunnerHandle, SpawnParams, TurnDecision, TurnEnded,
};
use host_api::{Extension, RegisterCtx};
use runner_core::{
    common_env, effective_command, is_acp_chunk_line, log_ev, make_acp_initialize,
    make_acp_permission_approval, make_acp_session_new, make_acp_session_prompt,
    make_acp_set_config_option, scrub_loaded_env, setup_process_group, spawn_line_pump, strip_ansi,
    term_then_kill, AcpRowAssembler, ProtocolLine,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

const EVENT_KIND: &str = "runner.agy";
/// Timeout for each handshake request. `session/prompt` has none: the run
/// timeout bounds it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// SIGTERM-to-SIGKILL grace passed to `term_then_kill` on shutdown/kill.
const KILL_GRACE: Duration = Duration::from_secs(5);

pub struct RunnerAgyExtension;

impl Extension for RunnerAgyExtension {
    fn id(&self) -> &'static str {
        "runner-agy"
    }

    fn register<'a>(&'a self, ctx: &'a mut RegisterCtx) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            ctx.services
                .service::<dyn cap_runner::Runner>("agy", Arc::new(AgyRunner))?;
            Ok(())
        })
    }
}

pub struct AgyRunner;

impl cap_runner::Runner for AgyRunner {
    fn supports_system_prompt(&self) -> bool {
        true
    }

    fn spawn<'a>(
        &self,
        params: SpawnParams<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<RunnerHandle>> + Send + 'a>,
    > {
        Box::pin(async move { spawn_agy(params).await })
    }
}

/// Args for `agy acp`. Model and thinking level are session config options.
fn agy_args() -> Vec<OsString> {
    [
        "acp",
        "--disable-telemetry",
        "--dangerously-skip-permissions",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// What the protocol driver needs from [`SpawnParams`].
struct AgySession {
    cwd: String,
    bridge: Option<HostToolBridge>,
    system_prompt: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
    prompt: String,
}

fn non_blank(value: Option<&String>) -> Option<String> {
    value
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn spawn_agy(p: SpawnParams<'_>) -> Result<RunnerHandle> {
    host_api::assert_contained(p.workspace_root, p.workspace)
        .context("workspace containment check failed; refusing to spawn child")?;
    // ACP requires an absolute `cwd`.
    let cwd = std::path::absolute(p.workspace)
        .context("resolving absolute workspace path")?
        .to_string_lossy()
        .into_owned();

    let command = effective_command(p.command, "agy");
    let args = agy_args();

    let mut cmd = Command::new(&command);
    cmd.args(&args);
    scrub_loaded_env(&mut cmd);
    cmd.envs(common_env(&p));
    cmd.current_dir(p.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    setup_process_group(&mut cmd);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "spawning `{}` in {}",
            command.to_string_lossy(),
            p.workspace.display()
        )
    })?;

    let pid = child
        .id()
        .context("child has no pid immediately after spawn")?;

    log_ev(
        &p.issue_id,
        "spawn",
        &format!(
            "runner={} pid={pid} cwd={}",
            p.runner_kind,
            p.workspace.display()
        ),
    );

    // Persist spawn event.
    {
        let payload = serde_json::json!({
            "type": "spawn",
            "runner": p.runner_kind,
            "pid": pid,
            "command": command.to_string_lossy(),
            "args": args.iter().map(|a| a.to_string_lossy().to_string()).collect::<Vec<_>>(),
            "session_dir": serde_json::Value::Null,
        })
        .to_string();
        p.store.insert_event(
            Some(&p.run_id),
            &p.issue_id,
            EVENT_KIND,
            &payload,
            chrono::Utc::now(),
        );
    }

    let mut stdin = child.stdin.take().context("no stdin handle after spawn")?;
    let stdout = child
        .stdout
        .take()
        .context("no stdout handle after spawn")?;
    let stderr = child
        .stderr
        .take()
        .context("no stderr handle after spawn")?;

    spawn_line_pump(
        stderr,
        p.issue_id.clone(),
        p.run_id.clone(),
        "stderr",
        EVENT_KIND,
        Arc::clone(&p.events),
        Arc::clone(&p.store),
        Arc::clone(&p.last_event_at),
        log_ev,
    );

    let (kill_tx, kill_rx) = oneshot::channel::<KillReason>();
    let (ended_tx, ended_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEnded>();
    let (decision_tx, decision_rx) = tokio::sync::mpsc::unbounded_channel::<TurnDecision>();
    let timeout = Duration::from_millis(p.max_run_timeout_ms);

    let session = AgySession {
        cwd,
        bridge: p.host_tool_bridge.clone(),
        system_prompt: p.system_prompt.clone(),
        model: non_blank(p.model.as_ref()),
        thinking: non_blank(p.thinking.as_ref()),
        prompt: p.prompt.clone(),
    };
    let output = AgyOutput {
        issue_id: p.issue_id.clone(),
        run_id: p.run_id.clone(),
        events: Arc::clone(&p.events),
        store: Arc::clone(&p.store),
        last_event_at: Arc::clone(&p.last_event_at),
        rows: AcpRowAssembler::default(),
    };

    let done = tokio::spawn(async move {
        let mut client = AcpClient {
            stdin: &mut stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
            output,
        };
        let result = drive_protocol(
            pid,
            &mut client,
            &session,
            timeout,
            kill_rx,
            ended_tx,
            decision_rx,
        )
        .await;

        // Close stdin regardless.
        let _ = stdin.shutdown().await;
        result
    });

    Ok(RunnerHandle::with_turns(
        pid,
        kill_tx,
        done,
        ended_rx,
        decision_tx,
    ))
}

// ---------------------------------------------------------------------------
// Protocol driver
// ---------------------------------------------------------------------------

/// Drive the handshake and turn loop. The hard `timeout` ceiling and the
/// `kill_rx` channel preempt the inner future in EVERY state, including while
/// idle awaiting a [`TurnDecision`].
async fn drive_protocol(
    pid: u32,
    client: &mut AcpClient<'_>,
    session: &AgySession,
    timeout: Duration,
    kill_rx: oneshot::Receiver<KillReason>,
    ended_tx: UnboundedSender<TurnEnded>,
    decision_rx: UnboundedReceiver<TurnDecision>,
) -> ExitKind {
    let issue_id = client.output.issue_id.clone();
    tokio::select! {
        kind = async {
            let kind = client.run(session, &ended_tx, decision_rx).await;
            term_then_kill(pid, KILL_GRACE);
            kind
        } => kind,
        _ = tokio::time::sleep(timeout) => {
            log_ev(&issue_id, "timeout", "turn_timeout_ms exceeded; killing");
            term_then_kill(pid, KILL_GRACE);
            ExitKind::Interrupted { reason: "turn_timeout" }
        }
        reason = kill_rx => {
            match reason {
                Ok(KillReason::Timeout) => log_ev(&issue_id, "kill", "reason=timeout"),
                Ok(KillReason::OperatorStop) => log_ev(&issue_id, "kill", "reason=operator_stop"),
                Ok(KillReason::Reconcile) => log_ev(&issue_id, "kill", "reason=reconcile"),
                Err(_) => log_ev(&issue_id, "kill", "handle dropped"),
            }
            term_then_kill(pid, KILL_GRACE);
            ExitKind::Interrupted { reason: "killed" }
        }
    }
}

/// The JSON-RPC side of one `agy acp` child.
struct AcpClient<'a> {
    stdin: &'a mut ChildStdin,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    next_id: u64,
    output: AgyOutput,
}

impl AcpClient<'_> {
    /// Handshake, then one `session/prompt` per turn. The caller ends the
    /// process group when this returns.
    async fn run(
        &mut self,
        session: &AgySession,
        ended_tx: &UnboundedSender<TurnEnded>,
        mut decision_rx: UnboundedReceiver<TurnDecision>,
    ) -> ExitKind {
        let Some(session_id) = self.handshake(session).await else {
            return ExitKind::Abnormal(None);
        };
        let mut prompt = session.prompt.clone();
        loop {
            // Busy: pump lines until the prompt response arrives.
            let prompt_id = self.take_id();
            let request = make_acp_session_prompt(prompt_id, &session_id, &prompt);
            if !self.send(&request).await {
                return ExitKind::Abnormal(None);
            }
            let response = loop {
                let line = self.lines.next_line().await;
                let Some(line) = self.read_line(line) else {
                    return ExitKind::Abnormal(None);
                };
                let msg = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
                if is_response_to(&msg, prompt_id) {
                    // Pending text precedes the response (and its error row).
                    self.output.flush();
                    self.output.emit_line(&line);
                    break msg;
                }
                self.output.emit_line(&line);
                self.answer_server_request(&msg).await;
            };
            if let Some(error) = response.get("error") {
                self.log("error", &format!("session/prompt failed: {error}"));
                return ExitKind::Abnormal(None);
            }
            let stop_reason = response
                .pointer("/result/stopReason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            self.log("turn", &format!("stopReason={stop_reason}"));
            if ended_tx.send(TurnEnded).is_err() {
                self.log("finish", "handle dropped; graceful shutdown");
                return ExitKind::Normal;
            }

            // Idle: race a stdout line against the orchestrator's decision.
            prompt = loop {
                tokio::select! {
                    line = self.lines.next_line() => {
                        let Some(line) = self.read_line(line) else {
                            return ExitKind::Normal;
                        };
                        self.output.emit_line(&line);
                        let msg = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
                        self.answer_server_request(&msg).await;
                    }
                    decision = decision_rx.recv() => match decision {
                        Some(TurnDecision::Continue { prompt }) => break prompt,
                        Some(TurnDecision::Finish) | None => {
                            self.log("finish", "graceful shutdown");
                            return ExitKind::Normal;
                        }
                    }
                }
            };
        }
    }

    /// `initialize` → `session/new` → model → thought level. Returns the
    /// session id.
    async fn handshake(&mut self, session: &AgySession) -> Option<String> {
        let id = self.take_id();
        self.request(id, make_acp_initialize(id)).await?;

        let id = self.take_id();
        let request = make_acp_session_new(
            id,
            &session.cwd,
            session.bridge.as_ref(),
            session.system_prompt.as_deref(),
        );
        let result = self.request(id, request).await?;
        let Some(session_id) = result.get("sessionId").and_then(Value::as_str) else {
            self.log(
                "error",
                &format!("session/new: no sessionId in result: {result}"),
            );
            return None;
        };

        // The model comes first: it decides which thought levels are offered.
        let options = [
            ("model", session.model.as_deref()),
            ("thought_level", session.thinking.as_deref()),
        ];
        for (config_id, value) in options {
            let Some(value) = value else { continue };
            let id = self.take_id();
            let request = make_acp_set_config_option(id, session_id, config_id, value);
            self.request(id, request).await?;
        }
        Some(session_id.to_string())
    }

    /// Send a request and wait for its response. `None` on an error response,
    /// timeout, or a closed pipe.
    async fn request(&mut self, id: u64, request: Value) -> Option<Value> {
        // The send is inside the timeout: a child that does not read stdin
        // blocks the write.
        let response = tokio::time::timeout(REQUEST_TIMEOUT, async {
            if !self.send(&request).await {
                return None;
            }
            loop {
                let line = self.lines.next_line().await;
                let line = self.read_line(line)?;
                self.output.emit_line(&line);
                let msg = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
                if is_response_to(&msg, id) {
                    return Some(msg);
                }
                self.answer_server_request(&msg).await;
            }
        })
        .await;
        match response {
            Ok(Some(msg)) => {
                if let Some(error) = msg.get("error") {
                    self.log("error", &format!("request {id} failed: {error}"));
                    return None;
                }
                Some(msg.get("result").cloned().unwrap_or(Value::Null))
            }
            Ok(None) => None,
            Err(_) => {
                self.log("error", &format!("request {id} timed out after 30s"));
                None
            }
        }
    }

    /// Approve permission requests. Any other server request is unsupported.
    async fn answer_server_request(&mut self, msg: &Value) {
        // A notification can carry `"id": null`. It is not a server request.
        let id = msg.get("id").filter(|v| v.is_string() || v.is_number());
        let (Some(id), Some(method)) = (id, msg.get("method").and_then(Value::as_str)) else {
            return;
        };
        let response = if method == "session/request_permission" {
            make_acp_permission_approval(id, msg.get("params").unwrap_or(&Value::Null))
        } else {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            })
        };
        self.send(&response).await;
    }

    async fn send(&mut self, message: &Value) -> bool {
        let line = message.to_string() + "\n";
        if let Err(e) = self.stdin.write_all(line.as_bytes()).await {
            self.log("error", &format!("stdin write failed: {e}"));
            return false;
        }
        true
    }

    /// The line of one `next_line` result, or `None` when stdout is closed.
    fn read_line(&self, line: std::io::Result<Option<String>>) -> Option<String> {
        match line {
            Ok(Some(line)) => Some(line),
            Ok(None) => {
                self.log("exit", "stdout EOF");
                None
            }
            Err(e) => {
                self.log("error", &format!("stdout read error: {e}"));
                None
            }
        }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn log(&self, kind: &str, message: &str) {
        log_ev(&self.output.issue_id, kind, message);
    }
}

/// Whether `msg` is the response to our request `id`. A server request can
/// reuse the same id, but it carries a `method`.
fn is_response_to(msg: &Value, id: u64) -> bool {
    msg.get("method").is_none() && msg.get("id").and_then(Value::as_u64) == Some(id)
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Where one run's stdout lines and finished rows go.
struct AgyOutput {
    issue_id: String,
    run_id: String,
    events: Arc<dyn cap_runner::RunnerEventSink>,
    store: Arc<dyn cap_runner::RunnerEventStore>,
    last_event_at: Arc<Mutex<chrono::DateTime<chrono::Utc>>>,
    rows: AcpRowAssembler,
}

impl AgyOutput {
    /// Token chunks only update `last_event_at`. Other lines also go to the
    /// sink and the log. The store gets finished rows only.
    fn emit_line(&mut self, line: &str) {
        let clean = strip_ansi(line);
        if let Ok(mut t) = self.last_event_at.lock() {
            *t = chrono::Utc::now();
        }
        if !is_acp_chunk_line(&clean) {
            self.events
                .push(format!("child[{}]: {clean}", self.issue_id));
            log_ev(&self.issue_id, "stdout", &clean);
        }
        for row in self.rows.push_line(&clean) {
            self.store_row(row);
        }
    }

    /// Store the pending assistant or thinking text.
    fn flush(&mut self) {
        if let Some(row) = self.rows.flush() {
            self.store_row(row);
        }
    }

    fn store_row(&self, row: ProtocolLine) {
        let payload = serde_json::json!({
            "type": "protocol_event",
            "stream": "stdout",
            "log_row": row.row_type,
            "text": row.text,
            "detail": row.detail,
        })
        .to_string();
        self.store.insert_event(
            Some(&self.run_id),
            &self.issue_id,
            EVENT_KIND,
            &payload,
            chrono::Utc::now(),
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    struct NullSink;
    impl cap_runner::RunnerEventSink for NullSink {
        fn push(&self, _line: String) {}
    }

    /// Event store that records every payload.
    #[derive(Default)]
    struct RecordingStore {
        payloads: Mutex<Vec<Value>>,
    }
    impl cap_runner::RunnerEventStore for RecordingStore {
        fn insert_event(
            &self,
            _run_id: Option<&str>,
            _issue_identifier: &str,
            _kind: &'static str,
            payload: &str,
            _ts: DateTime<Utc>,
        ) {
            self.payloads
                .lock()
                .unwrap()
                .push(serde_json::from_str(payload).unwrap());
        }
    }
    impl RecordingStore {
        fn rows(&self) -> Vec<(String, String)> {
            self.payloads
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p["type"] == "protocol_event")
                .map(|p| {
                    (
                        p["log_row"].as_str().unwrap().to_string(),
                        p["text"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        }
    }

    #[test]
    fn agy_args_run_acp_without_prompts_or_telemetry() {
        assert_eq!(
            agy_args(),
            [
                "acp",
                "--disable-telemetry",
                "--dangerously-skip-permissions"
            ]
        );
    }

    fn write_script(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("fake-agy.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A fake ACP agent. It logs every received line to
    /// `$AGENT_WORKSPACE/received.log`. `set_config` and `prompt` are the case
    /// bodies for those two requests.
    fn fake_agy(set_config: &str, prompt: &str) -> String {
        format!(
            r#"log="$AGENT_WORKSPACE/received.log"
reply() {{ printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$1"; }}
update() {{ printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"session-fixture","update":%s}}}}\n' "$1"; }}
chunk() {{ update "{{\"sessionUpdate\":\"agent_message_chunk\",\"messageId\":\"m1\",\"content\":{{\"type\":\"text\",\"text\":\"$1\"}}}}"; }}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$log"
    id=$(printf '%s' "$line" | grep -o '"id":[0-9]*' | head -1 | sed 's/"id"://')
    method=$(printf '%s' "$line" | grep -o '"method":"[^"]*"' | head -1 | sed 's/"method":"//;s/"//')
    case "$method" in
        initialize) reply '{{"protocolVersion":1}}' ;;
        session/new) reply '{{"sessionId":"session-fixture"}}' ;;
        session/set_config_option)
{set_config}
            ;;
        session/prompt)
{prompt}
            ;;
    esac
done
"#
        )
    }

    const ACCEPT: &str = "reply '{}'";
    const END_TURN: &str = r#"reply '{"stopReason":"end_turn"}'"#;

    /// Spawn the real driver against `script` with a fresh workspace.
    ///
    /// Retries up to 3 times on ETXTBSY (os error 26): under parallel `cargo
    /// test` a sibling fork may briefly hold the script's fd open.
    async fn spawn_against(
        dir: &Path,
        script: &Path,
        store: Arc<RecordingStore>,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> RunnerHandle {
        let workspaces = dir.join("workspaces");
        let workspace = workspaces.join("ISSUE-1");
        std::fs::create_dir_all(&workspace).unwrap();
        for attempt in 0u8..3 {
            let params = SpawnParams::builder(
                script.to_str().unwrap(),
                "agy",
                &workspace,
                &workspaces,
                dir,
                "initial prompt".to_string(),
                "ISSUE-1".to_string(),
                "run-1".to_string(),
                10_000,
                Arc::new(NullSink),
                store.clone(),
                Arc::new(Mutex::new(Utc::now())),
            )
            .model(model.map(str::to_string))
            .thinking(thinking.map(str::to_string))
            .build();
            match spawn_agy(params).await {
                Ok(h) => return h,
                Err(e) if attempt < 2 && is_etxtbsy(&e) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("spawn: {e:#}"),
            }
        }
        unreachable!()
    }

    fn is_etxtbsy(e: &anyhow::Error) -> bool {
        e.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.raw_os_error() == Some(26))
        })
    }

    async fn wait_for_turn_ended(handle: &mut RunnerHandle) {
        for _ in 0..200 {
            if handle.try_recv_turn_ended() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no TurnEnded within deadline");
    }

    fn is_alive(pid: u32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
    }

    fn received(dir: &Path) -> Vec<Value> {
        std::fs::read_to_string(dir.join("workspaces/ISSUE-1/received.log"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn happy_path_turn_then_finish_returns_normal() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), &fake_agy(ACCEPT, END_TURN));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;

        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        // Without a model or thinking level, no config option is set.
        let methods: Vec<String> = received(dir.path())
            .iter()
            .map(|m| m["method"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(methods, ["initialize", "session/new", "session/prompt"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn continue_sends_second_prompt_on_the_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), &fake_agy(ACCEPT, END_TURN));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;

        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Continue {
            prompt: "second prompt".to_string(),
        });
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        let prompts: Vec<(String, String)> = received(dir.path())
            .iter()
            .filter(|m| m["method"] == "session/prompt")
            .map(|m| {
                (
                    m["params"]["sessionId"].as_str().unwrap().to_string(),
                    m["params"]["prompt"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(
            prompts,
            [
                ("session-fixture".into(), "initial prompt".into()),
                ("session-fixture".into(), "second prompt".into()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kill_while_idle_is_interrupted_and_ends_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), &fake_agy(ACCEPT, END_TURN));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;
        let pid = handle.pid();
        wait_for_turn_ended(&mut handle).await;

        let exit = handle.request_kill_and_wait(KillReason::OperatorStop).await;
        assert!(matches!(exit, ExitKind::Interrupted { .. }), "got {exit:?}");

        for _ in 0..200 {
            if !is_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("child {pid} survived the kill");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn model_is_set_before_thought_level() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), &fake_agy(ACCEPT, END_TURN));
        let mut handle = spawn_against(
            dir.path(),
            &script,
            Arc::default(),
            Some("gemini-helium"),
            Some("low"),
        )
        .await;
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        let options: Vec<(String, String)> = received(dir.path())
            .iter()
            .filter(|m| m["method"] == "session/set_config_option")
            .map(|m| {
                (
                    m["params"]["configId"].as_str().unwrap().to_string(),
                    m["params"]["value"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            options,
            [
                ("model".into(), "gemini-helium".into()),
                ("thought_level".into(), "low".into()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_config_error_is_abnormal_and_stored() {
        let dir = tempfile::tempdir().unwrap();
        let reject = r#"printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"unknown model"}}\n' "$id""#;
        let script = write_script(dir.path(), &fake_agy(reject, END_TURN));
        let store = Arc::new(RecordingStore::default());
        let handle = spawn_against(
            dir.path(),
            &script,
            store.clone(),
            Some("no-such-model"),
            None,
        )
        .await;

        assert_eq!(handle.wait().await, ExitKind::Abnormal(None));
        assert_eq!(store.rows(), [("error".into(), "unknown model".into())]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn permission_request_gets_an_allow_answer() {
        let dir = tempfile::tempdir().unwrap();
        // The request reuses the prompt id: it must not end the turn.
        let prompt = r#"printf '{"jsonrpc":"2.0","id":%s,"method":"session/request_permission","params":{"options":[{"optionId":"deny","kind":"reject_once"},{"optionId":"go","kind":"allow_once"}]}}\n' "$id"
            IFS= read -r answer
            printf '%s\n' "$answer" >> "$log"
            reply '{"stopReason":"end_turn"}'"#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        let answer = received(dir.path()).pop().unwrap();
        assert_eq!(
            answer["result"]["outcome"],
            serde_json::json!({ "outcome": "selected", "optionId": "go" })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsupported_server_request_gets_method_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = r#"printf '{"jsonrpc":"2.0","id":"request-1","method":"fs/read_text_file","params":{}}\n'
            IFS= read -r answer
            printf '%s\n' "$answer" >> "$log"
            reply '{"stopReason":"end_turn"}'"#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        let answer = received(dir.path()).pop().unwrap();
        assert_eq!(answer["id"], "request-1");
        assert_eq!(answer["error"]["code"], -32601);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn null_id_notification_gets_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        // The first line the agent reads back must answer the request, not the
        // notification before it.
        let prompt = r#"printf '{"jsonrpc":"2.0","id":null,"method":"session/update","params":{}}\n'
            printf '{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{}}\n'
            IFS= read -r answer
            printf '%s\n' "$answer" >> "$log"
            reply '{"stopReason":"end_turn"}'"#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        // `initialize`, `session/new`, `session/prompt`, then that first line.
        assert_eq!(received(dir.path())[3]["id"], 7);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exit_while_idle_is_normal() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = r#"reply '{"stopReason":"end_turn"}'
            exit 0"#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let mut handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;
        wait_for_turn_ended(&mut handle).await;

        // No turn decision: only the closed stdout can end the run.
        assert_eq!(handle.wait().await, ExitKind::Normal);
    }

    /// Sink that records every line.
    #[derive(Default)]
    struct RecordingSink {
        lines: Mutex<Vec<String>>,
    }
    impl cap_runner::RunnerEventSink for RecordingSink {
        fn push(&self, line: String) {
            self.lines.lock().unwrap().push(line);
        }
    }

    fn output(events: Arc<dyn cap_runner::RunnerEventSink>) -> AgyOutput {
        AgyOutput {
            issue_id: "ISSUE-1".to_string(),
            run_id: "run-1".to_string(),
            events,
            store: Arc::new(RecordingStore::default()),
            last_event_at: Arc::new(Mutex::new(DateTime::UNIX_EPOCH)),
            rows: AcpRowAssembler::default(),
        }
    }

    #[test]
    fn chunk_line_advances_last_event_at_but_skips_the_sink() {
        let sink = Arc::new(RecordingSink::default());
        let mut output = output(sink.clone());
        output.emit_line(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Three "}}}}"#,
        );
        assert!(sink.lines.lock().unwrap().is_empty());
        assert!(*output.last_event_at.lock().unwrap() > DateTime::UNIX_EPOCH);
    }

    // The paused clock skips the 30 s wait.
    #[tokio::test(start_paused = true)]
    async fn request_times_out_when_the_child_does_not_read_stdin() {
        let mut child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut client = AcpClient {
            stdin: &mut stdin,
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            next_id: 1,
            output: output(Arc::new(NullSink)),
        };
        // Larger than the OS pipe buffer, so the write cannot complete.
        let request = serde_json::json!({ "padding": "x".repeat(4 * 1024 * 1024) });

        let response = tokio::time::timeout(REQUEST_TIMEOUT * 2, client.request(1, request)).await;
        assert_eq!(response.expect("request must time out by itself"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chunks_are_stored_as_one_assistant_row() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = r#"chunk "Three "
            update '{"sessionUpdate":"usage_update"}'
            chunk "pears."
            reply '{"stopReason":"end_turn"}'"#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let store = Arc::new(RecordingStore::default());
        let mut handle = spawn_against(dir.path(), &script, store.clone(), None, None).await;
        wait_for_turn_ended(&mut handle).await;

        assert_eq!(store.rows(), [("assistant".into(), "Three pears.".into())]);
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prompt_error_is_abnormal_and_stored_after_pending_text() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = r#"chunk "Partial."
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"quota"}}\n' "$id""#;
        let script = write_script(dir.path(), &fake_agy(ACCEPT, prompt));
        let store = Arc::new(RecordingStore::default());
        let handle = spawn_against(dir.path(), &script, store.clone(), None, None).await;

        assert_eq!(handle.wait().await, ExitKind::Abnormal(None));
        assert_eq!(
            store.rows(),
            [
                ("assistant".into(), "Partial.".into()),
                ("error".into(), "quota".into()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exit_during_a_turn_is_abnormal() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), &fake_agy(ACCEPT, "exit 0"));
        let handle = spawn_against(dir.path(), &script, Arc::default(), None, None).await;

        assert_eq!(handle.wait().await, ExitKind::Abnormal(None));
    }
}
