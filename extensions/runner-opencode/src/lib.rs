//! OpenCode runner extension: one `opencode serve` child, one live session.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use cap_runner::{
    ExitKind, HostToolBridge, KillReason, RunnerEventSink, RunnerEventStore, RunnerHandle,
    SpawnParams, TurnDecision, TurnEnded,
};
use chrono::{DateTime, Utc};
use host_api::{Extension, RegisterCtx};
use opencode_client::{ModelRef, OpenCodeClient, OpenCodeEvent, OpenCodeServer};
use runner_core::{
    classify_opencode_event, common_env, effective_command, env_with_session_dir, log_ev,
    opencode_config, write_opencode_config,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

const EVENT_KIND: &str = "runner.opencode";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

pub struct RunnerOpenCodeExtension;

impl Extension for RunnerOpenCodeExtension {
    fn id(&self) -> &'static str {
        "runner-opencode"
    }

    fn register<'a>(&'a self, ctx: &'a mut RegisterCtx) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            ctx.services
                .service::<dyn cap_runner::Runner>("opencode", Arc::new(OpenCodeRunner))?;
            Ok(())
        })
    }
}

pub struct OpenCodeRunner;

impl cap_runner::Runner for OpenCodeRunner {
    fn spawn<'a>(
        &self,
        params: SpawnParams<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<RunnerHandle>> + Send + 'a>,
    > {
        Box::pin(async move { spawn_opencode(params).await })
    }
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

async fn spawn_opencode(p: SpawnParams<'_>) -> Result<RunnerHandle> {
    host_api::assert_contained(p.workspace_root, p.workspace)
        .context("workspace containment check failed; refusing to spawn opencode")?;

    let model = effective_model(p.model.as_deref(), p.provider.as_deref());
    let thinking = p
        .thinking
        .as_deref()
        .map(str::trim)
        .filter(|level| !level.is_empty());
    let model_ref = model
        .as_deref()
        .and_then(ModelRef::parse)
        .map(|reference| reference.with_variant(thinking));
    if thinking.is_some() && model_ref.is_none() {
        anyhow::bail!(
            "runner.thinking needs runner.model (provider/model): an OpenCode variant belongs to a model"
        );
    }
    let session_dir = session_dir(&p);
    std::fs::create_dir_all(session_dir.join("config"))
        .with_context(|| format!("creating opencode config dir {}", session_dir.display()))?;
    write_opencode_config(&session_dir, model.as_deref(), p.host_tool_bridge.as_ref())?;

    let command = effective_command(p.command, "opencode");
    let args = opencode_args(0);
    let env = opencode_env(
        &p,
        &session_dir,
        model.as_deref(),
        p.host_tool_bridge.as_ref(),
    );
    let server = OpenCodeServer::spawn(command.clone(), args.clone(), env, p.workspace).await?;
    let pid = server.pid().context("opencode serve has no pid")?;

    log_ev(
        &p.issue_id,
        "spawn",
        &format!(
            "runner={} pid={pid} cwd={}",
            p.runner_kind,
            p.workspace.display()
        ),
    );
    persist_event(
        p.store.as_ref(),
        Some(&p.run_id),
        &p.issue_id,
        serde_json::json!({
            "type": "spawn",
            "runner": p.runner_kind,
            "pid": pid,
            "command": command.to_string_lossy(),
            "args": args.iter().map(|a| {
                if a == "0" { "<ephemeral>".to_string() } else { a.to_string_lossy().to_string() }
            }).chain(["--stdio".to_string()]).collect::<Vec<_>>(),
            "base_url": server.base_url(),
            "session_dir": session_dir.display().to_string(),
        }),
    );

    let (kill_tx, kill_rx) = oneshot::channel::<KillReason>();
    let (ended_tx, ended_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEnded>();
    let (decision_tx, decision_rx) = tokio::sync::mpsc::unbounded_channel::<TurnDecision>();
    let ctx = TurnLoopCtx {
        issue_id: p.issue_id.clone(),
        run_id: p.run_id.clone(),
        prompt: p.prompt.clone(),
        command: command.clone(),
        model: model_ref,
        events: Arc::clone(&p.events),
        store: Arc::clone(&p.store),
        last_event_at: Arc::clone(&p.last_event_at),
    };
    let timeout = Duration::from_millis(p.max_run_timeout_ms);
    let io = TurnIo {
        server,
        kill_rx,
        ended_tx,
        decision_rx,
    };
    let done = tokio::spawn(async move { run_turn_loop(&ctx, io, timeout).await });
    Ok(RunnerHandle::with_turns(
        pid,
        kill_tx,
        done,
        ended_rx,
        decision_tx,
    ))
}

fn session_dir(p: &SpawnParams<'_>) -> PathBuf {
    p.agent_root.join("opencode-sessions").join(&p.issue_id)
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

fn opencode_env(
    p: &SpawnParams<'_>,
    session_dir: &Path,
    model: Option<&str>,
    bridge: Option<&HostToolBridge>,
) -> Vec<(OsString, OsString)> {
    let config_dir = session_dir.join("config");
    let mut env = env_with_session_dir(common_env(p), session_dir);
    env.push((
        OsString::from("OPENCODE_CONFIG"),
        config_dir.join("opencode.json").as_os_str().to_os_string(),
    ));
    env.push((
        OsString::from("OPENCODE_CONFIG_DIR"),
        config_dir.as_os_str().to_os_string(),
    ));
    env.push((
        OsString::from("OPENCODE_CONFIG_CONTENT"),
        OsString::from(opencode_config(model, bridge).to_string()),
    ));
    env.push((
        OsString::from("XDG_DATA_HOME"),
        session_dir.join("data").as_os_str().to_os_string(),
    ));
    env.push((
        OsString::from("XDG_STATE_HOME"),
        session_dir.join("state").as_os_str().to_os_string(),
    ));
    env.push((
        OsString::from("XDG_CACHE_HOME"),
        session_dir.join("cache").as_os_str().to_os_string(),
    ));
    env
}

struct TurnLoopCtx {
    issue_id: String,
    run_id: String,
    prompt: String,
    command: OsString,
    model: Option<ModelRef>,
    events: Arc<dyn RunnerEventSink>,
    store: Arc<dyn RunnerEventStore>,
    last_event_at: Arc<Mutex<DateTime<Utc>>>,
}

struct TurnIo {
    server: OpenCodeServer,
    kill_rx: oneshot::Receiver<KillReason>,
    ended_tx: UnboundedSender<TurnEnded>,
    decision_rx: UnboundedReceiver<TurnDecision>,
}

async fn run_turn_loop(ctx: &TurnLoopCtx, io: TurnIo, timeout: Duration) -> ExitKind {
    let TurnIo {
        mut server,
        mut kill_rx,
        ended_tx,
        mut decision_rx,
    } = io;
    let client = server.client();
    let deadline = tokio::time::Instant::now() + timeout;
    // The export can be slow: a stop or the run deadline must still win.
    let seeded = tokio::select! {
        seeded = client.seed_credentials(&ctx.command) => seeded,
        _ = tokio::time::sleep_until(deadline) => {
            log_ev(&ctx.issue_id, "timeout", "max_run_timeout_ms exceeded; killing");
            let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
            return ExitKind::Interrupted { reason: "turn_timeout" };
        }
        reason = &mut kill_rx => {
            return kill_exit(&ctx.issue_id, &mut server, reason).await;
        }
    };
    if let Err(e) = seeded {
        log_ev(
            &ctx.issue_id,
            "auth",
            &format!("host opencode login not applied: {e:#}"),
        );
    }
    let mut events = match client.events().await {
        Ok(events) => events,
        Err(e) => {
            log_ev(
                &ctx.issue_id,
                "error",
                &format!("opening event stream failed: {e:#}"),
            );
            let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
            return ExitKind::Abnormal(None);
        }
    };
    let session_id = match client
        .create_session(&ctx.issue_id, ctx.model.as_ref())
        .await
    {
        Ok(id) => id,
        Err(e) => {
            log_ev(
                &ctx.issue_id,
                "error",
                &format!("creating session failed: {e:#}"),
            );
            let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
            return ExitKind::Abnormal(None);
        }
    };
    persist_event(
        ctx.store.as_ref(),
        Some(&ctx.run_id),
        &ctx.issue_id,
        serde_json::json!({ "type": "session", "session_id": session_id }),
    );

    if let Err(e) = client.send_prompt(&session_id, &ctx.prompt).await {
        log_ev(
            &ctx.issue_id,
            "error",
            &format!("sending prompt failed: {e:#}"),
        );
        let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
        return ExitKind::Abnormal(None);
    }

    loop {
        let boundary = tokio::select! {
            event = events.next_event() => match event {
                Ok(Some(event)) => {
                    emit_event(ctx, &event);
                    if let Err(e) = approve_permission(&client, &event).await {
                        log_ev(
                            &ctx.issue_id,
                            "error",
                            &format!("permission auto-response failed: {e:#}"),
                        );
                        let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                        return ExitKind::Abnormal(None);
                    }
                    let own = event.session_id.as_deref() == Some(session_id.as_str());
                    match event.kind.as_str() {
                        "session.execution.failed" | "session.execution.interrupted" if own => {
                            log_ev(
                                &ctx.issue_id,
                                "error",
                                &format!("turn ended without success: {}", event.data),
                            );
                            let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                            return ExitKind::Abnormal(None);
                        }
                        kind => own && kind == "session.execution.succeeded",
                    }
                }
                Ok(None) => {
                    log_ev(&ctx.issue_id, "error", "event stream closed unexpectedly");
                    let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                    return ExitKind::Abnormal(None);
                }
                Err(e) => {
                    log_ev(&ctx.issue_id, "error", &format!("event stream failed: {e:#}"));
                    let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                    return ExitKind::Abnormal(None);
                }
            },
            status = server.wait() => {
                return classify_child_exit(&ctx.issue_id, status);
            }
            _ = tokio::time::sleep_until(deadline) => {
                log_ev(&ctx.issue_id, "timeout", "max_run_timeout_ms exceeded; killing");
                let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                return ExitKind::Interrupted { reason: "turn_timeout" };
            }
            reason = &mut kill_rx => {
                return kill_exit(&ctx.issue_id, &mut server, reason).await;
            }
        };

        if !boundary {
            continue;
        }
        if ended_tx.send(TurnEnded).is_err() {
            return finish(&ctx.issue_id, &mut server).await;
        }
        let decision = tokio::select! {
            decision = decision_rx.recv() => decision,
            status = server.wait() => {
                return classify_child_exit(&ctx.issue_id, status);
            }
            _ = tokio::time::sleep_until(deadline) => {
                log_ev(&ctx.issue_id, "timeout", "max_run_timeout_ms exceeded awaiting decision; killing");
                let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                return ExitKind::Interrupted { reason: "turn_timeout" };
            }
            reason = &mut kill_rx => {
                return kill_exit(&ctx.issue_id, &mut server, reason).await;
            }
        };
        match decision {
            Some(TurnDecision::Continue { prompt }) => {
                if let Err(e) = client.send_prompt(&session_id, &prompt).await {
                    log_ev(
                        &ctx.issue_id,
                        "error",
                        &format!("sending continuation failed: {e:#}"),
                    );
                    let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
                    return ExitKind::Abnormal(None);
                }
            }
            Some(TurnDecision::Finish) | None => return finish(&ctx.issue_id, &mut server).await,
        }
    }
}

fn classify_child_exit(issue_id: &str, status: Result<std::process::ExitStatus>) -> ExitKind {
    match status {
        Ok(status) if status.success() => {
            log_ev(issue_id, "exit", "code=0 (normal)");
            ExitKind::Normal
        }
        Ok(status) => {
            log_ev(issue_id, "exit", &format!("status={status} (abnormal)"));
            ExitKind::Abnormal(status.code())
        }
        Err(e) => {
            log_ev(issue_id, "exit", &format!("wait error: {e:#} (abnormal)"));
            ExitKind::Abnormal(None)
        }
    }
}

async fn finish(issue_id: &str, server: &mut OpenCodeServer) -> ExitKind {
    log_ev(issue_id, "finish", "stopping opencode server");
    classify_finish_exit(issue_id, server.kill_and_wait(SHUTDOWN_GRACE).await)
}

/// Exit status after DAR itself stopped the server. OpenCode answers SIGTERM
/// with exit code 143, and a SIGKILL leaves a signal status: both are a clean
/// shutdown at a turn boundary. Another non-zero code is still abnormal.
fn classify_finish_exit(issue_id: &str, status: Result<std::process::ExitStatus>) -> ExitKind {
    match status {
        Ok(status) if matches!(status.code(), None | Some(143)) => {
            log_ev(issue_id, "exit", "server stopped (normal)");
            ExitKind::Normal
        }
        other => classify_child_exit(issue_id, other),
    }
}

async fn kill_exit(
    issue_id: &str,
    server: &mut OpenCodeServer,
    reason: Result<KillReason, oneshot::error::RecvError>,
) -> ExitKind {
    match reason {
        Ok(KillReason::Timeout) => log_ev(issue_id, "kill", "reason=timeout"),
        Ok(KillReason::OperatorStop) => log_ev(issue_id, "kill", "reason=operator_stop"),
        Ok(KillReason::Reconcile) => log_ev(issue_id, "kill", "reason=reconcile"),
        Err(_) => log_ev(issue_id, "kill", "handle dropped"),
    }
    let _ = server.kill_and_wait(SHUTDOWN_GRACE).await;
    ExitKind::Interrupted { reason: "killed" }
}

/// Headless runs approve every request, sub-agent sessions included.
async fn approve_permission(client: &OpenCodeClient, event: &OpenCodeEvent) -> Result<()> {
    if event.kind != "permission.asked" {
        return Ok(());
    }
    let (Some(session_id), Some(request_id)) = (&event.session_id, event.data["id"].as_str())
    else {
        return Ok(());
    };
    client
        .reply_permission(session_id, request_id, "once")
        .await
}

fn emit_event(ctx: &TurnLoopCtx, event: &OpenCodeEvent) {
    let ts = Utc::now();
    // Liveness + live log always fire, even for streaming events, so the
    // stall timer and the frontend-log feed see every frame.
    ctx.events
        .push(format!("child[{}]: {}", ctx.issue_id, event.raw));
    if let Ok(mut t) = ctx.last_event_at.lock() {
        *t = ts;
    }
    log_ev(&ctx.issue_id, "sse", &event.raw);

    let Some(row) = classify_opencode_event(&event.kind, &event.data, event.tool_name.as_deref())
    else {
        return;
    };
    let payload = serde_json::json!({
        "type": "protocol_event",
        "stream": "sse",
        "event": event.kind,
        "log_row": row.row_type,
        "text": row.text,
        "detail": row.detail,
        "raw": event.raw,
    })
    .to_string();
    ctx.store
        .insert_event(Some(&ctx.run_id), &ctx.issue_id, EVENT_KIND, &payload, ts);
}

fn persist_event(
    store: &dyn RunnerEventStore,
    run_id: Option<&str>,
    issue_id: &str,
    value: serde_json::Value,
) {
    store.insert_event(run_id, issue_id, EVENT_KIND, &value.to_string(), Utc::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct NullSink;
    impl cap_runner::RunnerEventSink for NullSink {
        fn push(&self, _line: String) {}
    }

    struct NullStore;
    impl cap_runner::RunnerEventStore for NullStore {
        fn insert_event(
            &self,
            _run_id: Option<&str>,
            _issue_identifier: &str,
            _kind: &'static str,
            _payload: &str,
            _ts: DateTime<Utc>,
        ) {
        }
    }

    #[derive(Default)]
    struct RecordingStore {
        events: Mutex<Vec<String>>,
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
            self.events.lock().unwrap().push(payload.to_string());
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        lines: Mutex<Vec<String>>,
    }
    impl cap_runner::RunnerEventSink for RecordingSink {
        fn push(&self, line: String) {
            self.lines.lock().unwrap().push(line);
        }
    }

    #[test]
    fn session_dir_is_per_issue_under_agent_root() {
        let workspace_root = Path::new("/tmp/agent/workspaces");
        let workspace = Path::new("/tmp/agent/workspaces/ISSUE-1");
        let p = params(None, workspace, workspace_root);
        assert_eq!(
            session_dir(&p),
            PathBuf::from("/tmp/agent/opencode-sessions/ISSUE-1")
        );
    }

    #[test]
    fn opencode_args_use_headless_server_only() {
        assert_eq!(
            opencode_args(4179),
            vec![
                OsString::from("serve"),
                OsString::from("--hostname"),
                OsString::from("127.0.0.1"),
                OsString::from("--port"),
                OsString::from("4179"),
            ]
        );
    }

    #[test]
    fn opencode_env_points_storage_and_config_at_issue_dir() {
        let workspace_root = Path::new("/tmp/agent/workspaces");
        let workspace = Path::new("/tmp/agent/workspaces/ISSUE-1");
        let p = params(
            Some("anthropic/claude-sonnet".into()),
            workspace,
            workspace_root,
        );
        let session_dir = session_dir(&p);
        let model = effective_model(p.model.as_deref(), p.provider.as_deref());
        let env = opencode_env(&p, &session_dir, model.as_deref(), None);
        assert!(env.contains(&(
            OsString::from("OPENCODE_CONFIG"),
            OsString::from("/tmp/agent/opencode-sessions/ISSUE-1/config/opencode.json")
        )));
        assert!(env.contains(&(
            OsString::from("OPENCODE_CONFIG_DIR"),
            OsString::from("/tmp/agent/opencode-sessions/ISSUE-1/config")
        )));
        let content = env
            .iter()
            .find(|(key, _)| key == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, value)| value.to_string_lossy().to_string())
            .expect("OPENCODE_CONFIG_CONTENT missing");
        let config: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(config["permissions"][0]["effect"], "allow");
        assert_eq!(config["model"], "anthropic/claude-sonnet");
        assert!(env.contains(&(
            OsString::from("XDG_DATA_HOME"),
            OsString::from("/tmp/agent/opencode-sessions/ISSUE-1/data")
        )));
        assert!(env.contains(&(
            OsString::from("AGENT_SESSION_DIR"),
            OsString::from("/tmp/agent/opencode-sessions/ISSUE-1")
        )));
        assert!(env.contains(&(
            OsString::from("AGENT_MODEL"),
            OsString::from("anthropic/claude-sonnet")
        )));
    }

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
    fn effective_model_no_provider_returns_model_unchanged() {
        assert_eq!(
            effective_model(Some("minimax-m3"), None),
            Some("minimax-m3".to_string())
        );
    }

    #[test]
    fn effective_model_no_model_returns_none() {
        assert_eq!(effective_model(None, Some("x")), None);
    }

    fn write_script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-opencode.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn params<'a>(
        model: Option<String>,
        workspace: &'a Path,
        workspace_root: &'a Path,
    ) -> SpawnParams<'a> {
        SpawnParams::builder(
            "",
            "opencode",
            workspace,
            workspace_root,
            Path::new("/tmp/agent"),
            "prompt".to_string(),
            "ISSUE-1".to_string(),
            "run-1".to_string(),
            10_000,
            Arc::new(NullSink),
            Arc::new(NullStore),
            Arc::new(Mutex::new(Utc::now())),
        )
        .model(model)
        .build()
    }

    fn stored_rows(store: &RecordingStore) -> Vec<(String, String)> {
        store
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|p| serde_json::from_str::<serde_json::Value>(p).unwrap())
            .filter(|p| p["type"] == "protocol_event")
            .map(|p| {
                (
                    p["log_row"].as_str().unwrap().to_string(),
                    p["text"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    struct Fake {
        dir: tempfile::TempDir,
        store: Arc<RecordingStore>,
        sink: Arc<RecordingSink>,
        /// What the fake `opencode auth export` runs.
        export: &'static str,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                store: Arc::default(),
                sink: Arc::default(),
                export: "echo '[]'",
            }
        }

        /// Retries on ETXTBSY (os error 26): under parallel `cargo test` a
        /// sibling fork may briefly hold the script's fd open.
        async fn spawn(&self, model: Option<&str>, thinking: Option<&str>) -> Result<RunnerHandle> {
            let script = write_script(self.dir.path(), &FAKE_SERVER.replace("EXPORT", self.export));
            let workspaces = self.dir.path().join("workspaces");
            let workspace = workspaces.join("ISSUE-1");
            std::fs::create_dir_all(&workspace).unwrap();
            for attempt in 0u8.. {
                let params = SpawnParams::builder(
                    script.to_str().unwrap(),
                    "opencode",
                    &workspace,
                    &workspaces,
                    self.dir.path(),
                    "initial prompt".to_string(),
                    "ISSUE-1".to_string(),
                    "run-1".to_string(),
                    10_000,
                    Arc::clone(&self.sink) as Arc<dyn cap_runner::RunnerEventSink>,
                    Arc::clone(&self.store) as Arc<dyn cap_runner::RunnerEventStore>,
                    Arc::new(Mutex::new(Utc::now())),
                )
                .model(model.map(str::to_string))
                .thinking(thinking.map(str::to_string))
                .build();
                match spawn_opencode(params).await {
                    Err(e) if attempt < 2 && is_etxtbsy(&e) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    result => return result,
                }
            }
            unreachable!()
        }

        /// The requests the fake server received, as `(path, body)`.
        fn requests(&self) -> Vec<(String, serde_json::Value)> {
            std::fs::read_to_string(self.dir.path().join("workspaces/ISSUE-1/requests.log"))
                .unwrap_or_default()
                .lines()
                .map(|line| {
                    let (path, body) = line.split_once(' ').unwrap();
                    (path.to_string(), serde_json::from_str(body).unwrap())
                })
                .collect()
        }
    }

    /// Returns true when `e` (or any source in its chain) is ETXTBSY (os error 26).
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

    /// An OpenCode 2.x server: Basic auth with the password from the
    /// environment, HTML for unknown routes, exit 143 on SIGTERM. A prompt
    /// with "fail" in it is rejected by the provider.
    const FAKE_SERVER: &str = r#"[ "$1" = auth ] && { EXPORT; exit 0; }
PORT=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) shift; PORT="$1" ;;
  esac
  shift
done
exec python3 - "$PORT" <<'PY'
import base64, json, os, queue, signal, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

signal.signal(signal.SIGTERM, lambda *_: os._exit(143))
AUTH = "Basic " + base64.b64encode(("opencode:" + os.environ["OPENCODE_PASSWORD"]).encode()).decode()
events = queue.Queue()
turn = 0

def emit(kind, session="ses_1", **data):
    events.put({"id": "evt", "type": kind, "data": dict(sessionID=session, **data)})

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def _send(self, code, kind, body):
        self.send_response(code)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def _json(self, obj):
        self._send(200, "application/json", json.dumps(obj).encode())
    def _denied(self):
        if self.headers.get("authorization") == AUTH:
            return False
        self._send(401, "text/plain", b"")
        return True
    def do_GET(self):
        if self._denied(): return
        if self.path == "/api/info":
            return self._json({"version": "2.5.1"})
        if self.path == "/api/event":
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            while True:
                event = events.get()
                if event is None:
                    time.sleep(0.3)
                    continue
                self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
                self.wfile.flush()
        self._send(200, "text/html", b"<html></html>")
    def do_POST(self):
        global turn
        if self._denied(): return
        body = self.rfile.read(int(self.headers.get("content-length", "0") or "0")).decode()
        with open("requests.log", "a") as f:
            f.write(self.path + " " + (body or "null") + "\n")
        if self.path == "/api/session":
            return self._json({"data": {"id": "ses_1"}})
        if self.path == "/api/session/ses_1/prompt":
            turn += 1
            self._json({"data": {}})
            if "fail" in json.loads(body)["text"]:
                emit("session.execution.failed", error={"type": "provider", "message": "Variant unavailable for acme/m1: xhigh"})
                return
            if turn == 1:
                events.put({"id": "evt", "type": "permission.asked", "data": {"id": "per_1", "sessionID": "ses_1"}})
            emit("session.text.delta", delta="do")
            emit("session.reasoning.ended", text="ponder")
            emit("session.tool.input.started", id="call_1", name="dar_echo")
            emit("session.tool.called", id="call_1", input={"text": "hi"})
            emit("session.tool.success", id="call_1", content=[{"type": "text", "text": "HI"}])
            emit("session.execution.succeeded", session="ses_sub")
            events.put(None)
            emit("session.text.ended", text="done %d" % turn)
            emit("session.execution.succeeded")
            return
        if self.path == "/api/session/ses_1/permission/per_1/reply":
            return self._send(204, "text/plain", b"")
        self._send(200, "text/html", b"<html></html>")

ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn two_turns_in_one_session_store_rows_and_finish_as_normal() {
        let fake = Fake::new();
        let mut handle = fake.spawn(None, None).await.unwrap();
        wait_for_turn_ended(&mut handle).await;
        // The sub-agent's `succeeded` came first: it must not end the turn.
        assert!(stored_rows(&fake.store).contains(&("assistant".into(), "done 1".into())));
        handle.send_turn_decision(TurnDecision::Continue {
            prompt: "second prompt".to_string(),
        });
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Finish);
        assert_eq!(handle.wait().await, ExitKind::Normal);

        let turn = |n: u8| {
            [
                ("thinking", "ponder".to_string()),
                ("tool_call", "dar_echo".to_string()),
                ("tool_output", "HI".to_string()),
                ("assistant", format!("done {n}")),
            ]
            .map(|(row, text)| (row.to_string(), text))
        };
        assert_eq!(stored_rows(&fake.store), [turn(1), turn(2)].concat());
        // Deltas still reach the live log.
        assert!(fake
            .sink
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("session.text.delta")));
        let requests = fake.requests();
        let prompts = requests
            .iter()
            .filter(|(path, _)| path == "/api/session/ses_1/prompt")
            .map(|(_, body)| body["text"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(prompts, ["initial prompt", "second prompt"]);
        assert!(requests.contains(&(
            "/api/session/ses_1/permission/per_1/reply".to_string(),
            serde_json::json!({ "decision": "once" })
        )));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn thinking_reaches_the_session_model_and_a_rejected_turn_is_abnormal() {
        let fake = Fake::new();
        let mut handle = fake.spawn(Some("acme/m1"), Some("xhigh")).await.unwrap();
        wait_for_turn_ended(&mut handle).await;
        handle.send_turn_decision(TurnDecision::Continue {
            prompt: "please fail".to_string(),
        });
        assert_eq!(handle.wait().await, ExitKind::Abnormal(None));

        assert_eq!(
            fake.requests()[0].1["model"],
            serde_json::json!({ "providerID": "acme", "id": "m1", "variant": "xhigh" })
        );
        let errors = stored_rows(&fake.store)
            .into_iter()
            .filter(|(row, _)| row == "error")
            .collect::<Vec<_>>();
        assert_eq!(
            errors,
            vec![(
                "error".to_string(),
                "Variant unavailable for acme/m1: xhigh".to_string()
            )]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn thinking_without_a_model_fails_at_spawn() {
        let err = Fake::new()
            .spawn(None, Some("high"))
            .await
            .err()
            .expect("a variant needs a model");
        assert!(format!("{err:#}").contains("runner.model"), "{err:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_during_the_login_export_sends_no_prompt() {
        let mut fake = Fake::new();
        fake.export = "exec sleep 20";
        let handle = fake.spawn(None, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let exit = tokio::time::timeout(
            Duration::from_secs(10),
            handle.request_kill_and_wait(KillReason::OperatorStop),
        )
        .await
        .expect("stop must not wait for the export");
        assert_eq!(exit, ExitKind::Interrupted { reason: "killed" });
        assert!(fake.requests().is_empty());
    }

    #[test]
    fn finish_treats_exit_143_and_signals_as_normal_but_not_other_codes() {
        use std::os::unix::process::ExitStatusExt;
        let finish =
            |raw: i32| classify_finish_exit("ISSUE-1", Ok(std::process::ExitStatus::from_raw(raw)));
        assert_eq!(finish(143 << 8), ExitKind::Normal);
        assert_eq!(finish(9), ExitKind::Normal);
        assert_eq!(finish(1 << 8), ExitKind::Abnormal(Some(1)));
    }
}
