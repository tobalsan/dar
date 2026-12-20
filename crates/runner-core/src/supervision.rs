use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use cap_runner::{
    ExitKind, KillReason, RunnerEventSink, RunnerEventStore, RunnerHandle, SpawnParams,
};
use chrono::Utc;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::classify_protocol_line;
use crate::strip_ansi;

/// Configure a child command to run in its own process group, so signalling the
/// negative pid reaches the whole subtree.
pub fn setup_process_group(cmd: &mut Command) -> &mut Command {
    cmd.process_group(0)
}

// ---------------------------------------------------------------------------
// Structured event logging hook
// ---------------------------------------------------------------------------

/// Structured event logger: `(issue, event, msg)`.
pub type LogHook = fn(&str, &str, &str);

static LOG_HOOK: Mutex<Option<LogHook>> = Mutex::new(None);

/// Install the structured event logger used by the spawn/supervision path
/// (typically the host's `logging::ev`). Falls back to plain `tracing` when
/// unset.
pub fn set_log_hook(hook: LogHook) {
    *LOG_HOOK.lock().expect("log hook mutex poisoned") = Some(hook);
}

/// Emit one structured runner event via the installed hook (or `tracing`).
pub fn log_ev(issue: &str, event: &str, msg: &str) {
    let hook = *LOG_HOOK.lock().expect("log hook mutex poisoned");
    match hook {
        Some(f) => f(issue, event, msg),
        None => tracing::info!(issue = %issue, event = %event, "{msg}"),
    }
}

// ---------------------------------------------------------------------------
// Child env scrubbing (.env-loaded keys never reach spawned children)
// ---------------------------------------------------------------------------

static SCRUBBED_ENV_KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn scrubbed_key_set() -> &'static Mutex<HashSet<String>> {
    SCRUBBED_ENV_KEYS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Record an env key that was loaded from `.env` so child spawns scrub it.
pub fn register_scrubbed_env_key(key: String) {
    scrubbed_key_set().lock().unwrap().insert(key);
}

/// Remove env vars that came from `.env` from a child command environment.
pub fn scrub_loaded_env<C>(cmd: &mut C)
where
    C: EnvRemove,
{
    let Some(keys) = SCRUBBED_ENV_KEYS.get() else {
        return;
    };
    for key in keys.lock().unwrap().iter() {
        cmd.env_remove(key);
    }
}

pub trait EnvRemove {
    fn env_remove<K: AsRef<std::ffi::OsStr>>(&mut self, key: K) -> &mut Self;
}

impl EnvRemove for std::process::Command {
    fn env_remove<K: AsRef<std::ffi::OsStr>>(&mut self, key: K) -> &mut Self {
        std::process::Command::env_remove(self, key)
    }
}

impl EnvRemove for tokio::process::Command {
    fn env_remove<K: AsRef<std::ffi::OsStr>>(&mut self, key: K) -> &mut Self {
        tokio::process::Command::env_remove(self, key)
    }
}

// ---------------------------------------------------------------------------
// Shared backend helpers
// ---------------------------------------------------------------------------

/// Resolve the configured runner command, falling back to the backend default.
pub fn effective_command(command: &str, default: &str) -> OsString {
    if command.trim().is_empty() {
        OsString::from(default)
    } else {
        OsString::from(command)
    }
}

/// Environment variables shared by the external runners.
///
/// Full list:
///   - `AGENT_ISSUE_IDENTIFIER` — issue identifier (e.g. `PROJ-42`)
///   - `AGENT_ISSUE_ID`         — same value (alias for back-compat with scripts)
///   - `AGENT_RUN_ID`           — unique run attempt ID
///   - `DAR_RUN_MARKER`        — non-secret ownership marker equal to the run attempt ID
///   - `AGENT_PROJECT_ID`       — project/agent ID
///   - `AGENT_WORKSPACE`        — absolute path to the per-issue workspace dir
///   - `AGENT_WORKSPACE_ROOT`   — absolute path to the shared workspaces root
///   - `AGENT_PROMPT`           — rendered prompt text
///   - `AGENT_WORKER_PROMPT`    — same as `AGENT_PROMPT` (alias)
///   - `AGENT_MODEL`            — model name (only when configured)
///   - `AGENT_WORKER_MODEL`     — same as `AGENT_MODEL` (alias, only when configured)
///   - `AGENT_SESSION_DIR`      — path to the per-issue session directory (session runners only)
///
/// Also forces git into a non-interactive mode so agent-run git commands never
/// block on an editor, pager, or credential prompt (which would otherwise hang
/// the child for the full stall window and park the run):
///   - `GIT_EDITOR=true`          — `git commit`/`rebase` editor invocations succeed instantly
///   - `GIT_SEQUENCE_EDITOR=true` — interactive rebase todo editor auto-accepts
///   - `GIT_TERMINAL_PROMPT=0`    — credential/host prompts fail fast instead of waiting on a TTY
///   - `GIT_PAGER=cat` / `PAGER=cat` — paged output never blocks waiting for a TTY
pub fn common_env(p: &SpawnParams<'_>) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        (
            OsString::from("AGENT_ISSUE_IDENTIFIER"),
            OsString::from(&p.issue_id),
        ),
        (
            OsString::from("AGENT_ISSUE_ID"),
            OsString::from(&p.issue_id),
        ),
        (OsString::from("AGENT_RUN_ID"), OsString::from(&p.run_id)),
        (
            OsString::from(crate::process_cleanup::RUN_MARKER),
            OsString::from(&p.run_id),
        ),
        (
            OsString::from("AGENT_PROJECT_ID"),
            OsString::from(&p.issue_id),
        ),
        (
            OsString::from("AGENT_WORKSPACE"),
            p.workspace.as_os_str().to_os_string(),
        ),
        (
            OsString::from("AGENT_WORKSPACE_ROOT"),
            p.workspace_root.as_os_str().to_os_string(),
        ),
        (OsString::from("AGENT_PROMPT"), OsString::from(&p.prompt)),
        (
            OsString::from("AGENT_WORKER_PROMPT"),
            OsString::from(&p.prompt),
        ),
        // Non-interactive git: no editor/pager/credential prompt can hang a child.
        (OsString::from("GIT_EDITOR"), OsString::from("true")),
        (
            OsString::from("GIT_SEQUENCE_EDITOR"),
            OsString::from("true"),
        ),
        (OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0")),
        (OsString::from("GIT_PAGER"), OsString::from("cat")),
        (OsString::from("PAGER"), OsString::from("cat")),
    ];
    if let Some(model) = &p.model {
        env.push((OsString::from("AGENT_MODEL"), OsString::from(model)));
        env.push((OsString::from("AGENT_WORKER_MODEL"), OsString::from(model)));
    }
    env
}

/// Append `AGENT_SESSION_DIR` to a backend env.
pub fn env_with_session_dir(
    mut env: Vec<(OsString, OsString)>,
    session_dir: &Path,
) -> Vec<(OsString, OsString)> {
    env.push((
        OsString::from("AGENT_SESSION_DIR"),
        session_dir.as_os_str().to_os_string(),
    ));
    env
}

// ---------------------------------------------------------------------------
// Generic backend spawn
// ---------------------------------------------------------------------------

/// One backend's fully-built spawn recipe: command/args/stdin/env/session-dir.
/// Backend crates construct this; `spawn_backend` does everything else.
pub struct BackendSpec {
    pub command: OsString,
    pub args: Vec<OsString>,
    pub stdin_payload: Option<Vec<u8>>,
    pub event_kind: &'static str,
    pub session_dir: Option<PathBuf>,
    pub env: Vec<(OsString, OsString)>,
}

/// Spawn an agent child for one issue. Asserts workspace containment, sets up
/// its own process group, pipes the turn request/prompt to stdin, and
/// supervises the child in a background task that streams output and enforces
/// the per-turn timeout.
pub async fn spawn_backend(spec: BackendSpec, p: SpawnParams<'_>) -> Result<RunnerHandle> {
    host_api::assert_contained(p.workspace_root, p.workspace)
        .context("workspace containment check failed; refusing to spawn child")?;

    if let Some(dir) = &spec.session_dir {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating runner session dir {}", dir.display()))?;
    }

    let mut cmd = Command::new(&spec.command);
    for arg in &spec.args {
        cmd.arg(arg);
    }
    scrub_loaded_env(&mut cmd);
    cmd.envs(spec.env);
    cmd.current_dir(p.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    setup_process_group(&mut cmd);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "spawning `{}` in {}",
            spec.command.to_string_lossy(),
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
    persist_runner_event(
        p.store.as_ref(),
        Some(&p.run_id),
        &p.issue_id,
        spec.event_kind,
        serde_json::json!({
            "type": "spawn",
            "runner": p.runner_kind,
            "pid": pid,
            "command": spec.command.to_string_lossy(),
            "args": spec.args.iter().map(|a| a.to_string_lossy().to_string()).collect::<Vec<_>>(),
            "session_dir": spec.session_dir.as_ref().map(|d| d.display().to_string()),
        }),
    );

    // Write the turn request / prompt to stdin, then close it (EOF).
    if let (Some(mut stdin), Some(payload)) = (child.stdin.take(), spec.stdin_payload) {
        tokio::spawn(async move {
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.flush().await;
            // drop(stdin) closes the pipe → child sees EOF.
        });
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let mut pumps = Vec::new();
    if let Some(out) = stdout {
        pumps.push(spawn_line_pump(
            out,
            p.issue_id.clone(),
            p.run_id.clone(),
            "stdout",
            spec.event_kind,
            Arc::clone(&p.events),
            Arc::clone(&p.store),
            Arc::clone(&p.last_event_at),
            log_ev,
        ));
    }
    if let Some(err) = stderr {
        pumps.push(spawn_line_pump(
            err,
            p.issue_id.clone(),
            p.run_id.clone(),
            "stderr",
            spec.event_kind,
            Arc::clone(&p.events),
            Arc::clone(&p.store),
            Arc::clone(&p.last_event_at),
            log_ev,
        ));
    }

    let (kill_tx, kill_rx) = oneshot::channel::<KillReason>();
    let timeout = Duration::from_millis(p.max_run_timeout_ms);
    let issue_id = p.issue_id.clone();

    let done = tokio::spawn(async move {
        let exit = supervise(child, pid, timeout, kill_rx, move |kind, message| {
            log_ev(&issue_id, kind, &message);
        })
        .await;
        // A process can exit before its final pipe lines reach the store. The
        // completion signal includes draining both pumps, bounded for children
        // that leave descendants holding their output pipes open.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        for mut pump in pumps {
            if tokio::time::timeout_at(deadline, &mut pump).await.is_err() {
                let _ = kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
                if tokio::time::timeout(Duration::from_secs(1), &mut pump)
                    .await
                    .is_err()
                {
                    pump.abort();
                    let _ = pump.await;
                }
            }
        }
        exit
    });

    Ok(RunnerHandle::new(pid, kill_tx, done))
}

fn persist_runner_event(
    store: &dyn RunnerEventStore,
    run_id: Option<&str>,
    issue_id: &str,
    kind: &'static str,
    value: serde_json::Value,
) {
    let payload = value.to_string();
    store.insert_event(run_id, issue_id, kind, &payload, Utc::now());
}

/// Drive the child: wait for exit, the per-turn timeout, or a kill request.
pub async fn supervise<F>(
    mut child: tokio::process::Child,
    pid: u32,
    timeout: Duration,
    kill_rx: oneshot::Receiver<KillReason>,
    mut log: F,
) -> ExitKind
where
    F: FnMut(&str, String) + Send,
{
    let kind = tokio::select! {
        status = child.wait() => {
            match status {
                Ok(s) if s.success() => {
                    log("exit", "code=0 (normal)".to_string());
                    return ExitKind::Normal;
                }
                Ok(s) => {
                    let code = s.code();
                    log("exit", format!("status={s} (abnormal)"));
                    return ExitKind::Abnormal(code);
                }
                Err(e) => {
                    log("exit", format!("wait error: {e} (abnormal)"));
                    return ExitKind::Abnormal(None);
                }
            }
        }
        _ = tokio::time::sleep(timeout) => {
            log("timeout", "turn_timeout_ms exceeded; killing".to_string());
            ExitKind::Interrupted { reason: "turn_timeout" }
        }
        reason = kill_rx => {
            match reason {
                Ok(KillReason::Timeout) => log("kill", "reason=timeout".to_string()),
                Ok(KillReason::OperatorStop) => log("kill", "reason=operator_stop".to_string()),
                Ok(KillReason::Reconcile) => log("kill", "reason=reconcile".to_string()),
                Err(_) => log("kill", "handle dropped".to_string()),
            }
            ExitKind::Abnormal(None)
        }
    };

    term_then_kill(pid, Duration::from_secs(5));
    let _ = child.wait().await;
    kind
}

/// Stream one byte source line-by-line into an event sink + event store.
/// Each line is ANSI-stripped, classified via JSON parsing (or text heuristic
/// fallback), then stored with a normalized `log_row` type.
#[allow(clippy::too_many_arguments)]
pub fn spawn_line_pump<R, F>(
    reader: R,
    issue_id: String,
    run_id: String,
    stream: &'static str,
    runner_event_kind: &'static str,
    events: std::sync::Arc<dyn RunnerEventSink>,
    store: std::sync::Arc<dyn RunnerEventStore>,
    last_event_at: std::sync::Arc<std::sync::Mutex<chrono::DateTime<Utc>>>,
    mut log: F,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    F: FnMut(&str, &str, &str) + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let ts = Utc::now();
                    let clean = strip_ansi(&line);
                    let pl = classify_protocol_line(stream, &clean);
                    let formatted = format!("child[{issue_id}]: {clean}");
                    events.push(formatted);
                    if let Ok(mut t) = last_event_at.lock() {
                        *t = ts;
                    }
                    log(&issue_id, stream, &clean);
                    let payload = serde_json::json!({
                        "type": "protocol_event",
                        "stream": stream,
                        "log_row": pl.row_type,
                        "text": pl.text,
                        "detail": pl.detail,
                    })
                    .to_string();
                    store.insert_event(Some(&run_id), &issue_id, runner_event_kind, &payload, ts);
                }
                Ok(None) => break,
                Err(e) => {
                    let message = format!("read error: {e}");
                    log(&issue_id, stream, &message);
                    break;
                }
            }
        }
    })
}

/// Send SIGTERM to the child's process group, wait `grace`, then SIGKILL.
pub fn term_then_kill(pid: u32, grace: Duration) {
    let pgid = Pid::from_raw(-(pid as i32));
    let _ = kill(pgid, Signal::SIGTERM);
    std::thread::spawn(move || {
        std::thread::sleep(grace);
        let _ = kill(pgid, Signal::SIGKILL);
    });
}

/// Poll until all PIDs in `pids` are no longer alive, or until `timeout` elapses.
pub fn wait_for_pids_dead(pids: &[u32], timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    let poll_interval = Duration::from_millis(100);
    loop {
        let alive: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|&pid| {
                let p = Pid::from_raw(pid as i32);
                kill(p, None).is_ok()
            })
            .collect();
        if alive.is_empty() {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            tracing::warn!(
                pids = ?alive,
                "stale PIDs still alive after wait timeout; proceeding anyway"
            );
            break;
        }
        std::thread::sleep(poll_interval.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    struct NullSink;
    impl RunnerEventSink for NullSink {
        fn push(&self, _line: String) {}
    }

    struct NullStore;
    impl RunnerEventStore for NullStore {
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

    fn env_value<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsString> {
        env.iter()
            .find(|(k, _)| k == OsString::from(key).as_os_str())
            .map(|(_, v)| v)
    }

    #[test]
    fn common_env_forces_noninteractive_git() {
        let events: Arc<dyn RunnerEventSink> = Arc::new(NullSink);
        let store: Arc<dyn RunnerEventStore> = Arc::new(NullStore);
        let last_event_at = Arc::new(Mutex::new(Utc::now()));
        let params = SpawnParams::builder(
            "fake",
            "fake",
            Path::new("/agent/workspaces/ISSUE-1"),
            Path::new("/agent/workspaces"),
            Path::new("/agent"),
            "do the thing".to_string(),
            "ISSUE-1".to_string(),
            "run-1".to_string(),
            60_000,
            Arc::clone(&events),
            Arc::clone(&store),
            Arc::clone(&last_event_at),
        )
        .build();

        let env = common_env(&params);

        assert_eq!(env_value(&env, "GIT_EDITOR"), Some(&OsString::from("true")));
        assert_eq!(
            env_value(&env, "GIT_SEQUENCE_EDITOR"),
            Some(&OsString::from("true"))
        );
        assert_eq!(
            env_value(&env, "GIT_TERMINAL_PROMPT"),
            Some(&OsString::from("0"))
        );
        assert_eq!(env_value(&env, "GIT_PAGER"), Some(&OsString::from("cat")));
        assert_eq!(env_value(&env, "PAGER"), Some(&OsString::from("cat")));
    }

    #[derive(Default)]
    struct CapturedLines(Mutex<Vec<String>>);

    impl RunnerEventStore for CapturedLines {
        fn insert_event(
            &self,
            _run_id: Option<&str>,
            _issue: &str,
            _kind: &'static str,
            payload: &str,
            _ts: DateTime<Utc>,
        ) {
            self.0.lock().unwrap().push(payload.to_string());
        }
    }

    #[test]
    fn fast_cli_and_fake_persist_final_lines_before_completion() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            for kind in ["cli", "fake"] {
                for run in 0..12 {
                    let store = Arc::new(CapturedLines::default());
                    let prompt = format!("FINAL-{kind}-{run}");
                    let params = SpawnParams::builder(
                        "sh", kind, root.path(), root.path(), root.path(), prompt.clone(),
                        "job".into(), format!("run-{run}"), 5000, Arc::new(NullSink), store.clone(), Arc::new(Mutex::new(Utc::now())),
                    ).build();
                    let spec = BackendSpec {
                        command: "sh".into(),
                        args: vec!["-c".into(), if kind == "fake" {
                            "printf '%s\\n' \"$AGENT_PROMPT\"".into()
                        } else {
                            "i=0; while [ $i -lt 128 ]; do echo line-$i; i=$((i+1)); done; printf '%s\\n' \"$AGENT_PROMPT\"; echo FINAL-STDERR >&2".into()
                        }],
                        stdin_payload: None,
                        event_kind: if kind == "fake" { "runner.fake" } else { "runner.cli" },
                        session_dir: None,
                        env: common_env(&params),
                    };
                    let handle = spawn_backend(spec, params).await.unwrap();
                    assert!(matches!(handle.wait().await, ExitKind::Normal));
                    let lines = store.0.lock().unwrap();
                    assert!(lines.iter().any(|line| line.contains(&prompt)), "{kind} finalized before final stdout line");
                    if kind == "cli" {
                        assert!(lines.iter().any(|line| line.contains("FINAL-STDERR")), "cli finalized before final stderr line");
                    }
                }
            }
        });
    }

    #[test]
    fn exited_runner_with_descendant_holding_pipes_has_bounded_completion() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let store = Arc::new(CapturedLines::default());
            let params = SpawnParams::builder(
                "sh",
                "cli",
                root.path(),
                root.path(),
                root.path(),
                String::new(),
                "job".into(),
                "run".into(),
                5000,
                Arc::new(NullSink),
                store.clone(),
                Arc::new(Mutex::new(Utc::now())),
            )
            .build();
            let spec = BackendSpec {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    "sleep 30 & echo descendant=$!; echo FINAL".into(),
                ],
                stdin_payload: None,
                event_kind: "runner.cli",
                session_dir: None,
                env: common_env(&params),
            };
            let handle = spawn_backend(spec, params).await.unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(4), handle.wait())
                .await
                .expect("pipe drain hung after parent exited");
            assert!(matches!(outcome, ExitKind::Normal));
            let pid = {
                let lines = store.0.lock().unwrap();
                assert!(lines.iter().any(|line| line.contains("FINAL")));
                lines
                    .iter()
                    .find_map(|line| {
                        let value: serde_json::Value = serde_json::from_str(line).ok()?;
                        value["text"]
                            .as_str()?
                            .strip_prefix("descendant=")?
                            .parse::<i32>()
                            .ok()
                    })
                    .expect("descendant pid was captured")
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if kill(Pid::from_raw(pid), None) == Err(nix::errno::Errno::ESRCH) {
                    break;
                }
                let output = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .expect("reading descendant process state");
                let state = String::from_utf8_lossy(&output.stdout);
                // Linux can retain the killed orphan as a zombie until its
                // adoptive parent reaps it; kill(pid, 0) still succeeds then.
                if output.status.success() && state.trim().starts_with('Z') {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "descendant {pid} survived pipe cleanup: stat={:?}, ps_exit={}, ps_stderr={:?}",
                    state.trim(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim(),
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }
}
