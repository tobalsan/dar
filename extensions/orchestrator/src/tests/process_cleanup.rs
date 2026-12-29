use super::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

const RUNNER: &str = r#"#!/bin/sh
set -eu
cd "$AGENT_WORKSPACE_ROOT/.."
proof="$PWD/$AGENT_RUN_ID"
printf '%s\n' "${DAR_RUN_MARKER:-missing}" > "$proof.marker"
[ "$AGENT_ISSUE_IDENTIFIER" != DEMO-SKIP ] || export DAR_TEST_STRIP=1
for mode in normal stubborn; do
    DAR_TEST_CHILD="$proof.$mode" DAR_TEST_MODE="$mode" \
        ./fixture --exact tests::process_cleanup::detached_fixture --nocapture \
        </dev/null >/dev/null 2>&1 &
done
count=0
while [ ! -f "$proof.normal" ] || [ ! -f "$proof.stubborn" ]; do
    count=$((count + 1))
    [ "$count" -lt 250 ] || exit 18
    sleep 0.02
done
case "$AGENT_ISSUE_IDENTIFIER" in
    DEMO-OK|DEMO-SKIP) exit 0 ;;
    DEMO-ERR)
        if mkdir first-attempt 2>/dev/null; then exit 17; fi ;;
esac
sleep 25
"#;

#[test]
fn detached_fixture() {
    let Some(path) = std::env::var_os("DAR_TEST_CHILD").map(PathBuf::from) else {
        return;
    };
    nix::unistd::setsid().unwrap();
    if std::env::var("DAR_TEST_MODE").as_deref() == Ok("stubborn") {
        unsafe {
            nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGTERM,
                nix::sys::signal::SigHandler::SigIgn,
            )
        }
        .unwrap();
    }
    let pending = path.with_extension(format!("{}.pending", std::process::id()));
    fs::write(&pending, std::process::id().to_string()).unwrap();
    let strip = std::env::var_os("DAR_TEST_STRIP").is_some()
        && std::env::var("DAR_TEST_MODE").as_deref() == Ok("stubborn");
    if strip {
        unsafe {
            nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGTERM,
                nix::sys::signal::SigHandler::Handler(note_term),
            )
        }
        .unwrap();
    }
    fs::rename(pending, path).unwrap();
    if strip {
        while !TERM_RECEIVED.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Become a process that no longer carries the run marker.
        let error = Command::new("sleep")
            .arg("25")
            .env_remove("DAR_RUN_MARKER")
            .exec();
        panic!("fixture exec failed: {error}");
    }
    std::thread::sleep(Duration::from_secs(25));
}

static TERM_RECEIVED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_term(_: std::ffi::c_int) {
    TERM_RECEIVED.store(true, Ordering::Relaxed);
}

struct Host {
    root: TempDir,
    store: Arc<Store>,
    shutdown: watch::Sender<bool>,
    loop_task: tokio::task::JoinHandle<Result<()>>,
}

impl Host {
    fn start(issues: &[&str], timeout_ms: u64, concurrency: usize) -> Self {
        let root = tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        fs::create_dir(path.join("issues")).unwrap();
        for issue in issues {
            write_issue(&path, issue, "todo");
        }
        let runner = path.join("runner.sh");
        fs::write(&runner, RUNNER).unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(std::env::current_exe().unwrap(), path.join("fixture")).unwrap();

        let workflow = format!(
            r#"---
tracker:
  kind: files
  path: issues
  active_states: [todo]
  terminal_states: [done]
polling:
  interval_ms: 500
  max_concurrent: {concurrency}
  max_retries: 3
  retry_backoff_ms: 50
workspace:
  root: workspaces
---
Run the fixture.
"#
        );
        fs::write(path.join("WORKFLOW.md"), &workflow).unwrap();
        let frontmatter = parse_workflow_md(&workflow).unwrap().frontmatter;
        let mut cfg = test_config(runner.display().to_string());
        cfg.runner.use_ = "cli".to_string();
        cfg.runner.max_run_timeout_ms = timeout_ms;
        let effective = EffectiveLoopConfig::resolve(&cfg, &frontmatter);
        let store = Arc::new(Store::open(&path.join("store.db")).unwrap());
        let (state, control) = test_state(store.clone());
        let orch = Orchestrator::with_hitl_notifier(
            cfg,
            AgentPaths::new(path.clone()),
            Arc::new(FileTracker::new(
                path.join("issues"),
                vec!["todo".into()],
                vec!["done".into()],
            )),
            Arc::new(runner_cli::CliRunner),
            default_runner_services(),
            PromptRenderer::load(&path.join("WORKFLOW.md")).unwrap(),
            effective,
            state,
            control,
            Arc::new(crate::hitl::NoopHitlNotifier),
        );
        let (shutdown, shutdown_rx) = watch::channel(false);
        let loop_task = tokio::spawn(orch.run(shutdown_rx));
        Self {
            root,
            store,
            shutdown,
            loop_task,
        }
    }

    async fn attempt(&self, issue: &str, ordinal: usize) -> (String, [u32; 2]) {
        let run_id = eventually("run attempt", || {
            self.store
                .list_runs_paged(0, 20)
                .unwrap()
                .into_iter()
                .rev()
                .filter(|run| run.issue_identifier == issue)
                .nth(ordinal - 1)
                .map(|run| run.run_id)
        })
        .await;
        let pids = eventually("detached fixtures ready", || {
            let read = |mode| {
                fs::read_to_string(self.root.path().join(format!("{run_id}.{mode}")))
                    .ok()?
                    .parse()
                    .ok()
            };
            Some([read("normal")?, read("stubborn")?])
        })
        .await;
        assert_eq!(
            fs::read_to_string(self.root.path().join(format!("{run_id}.marker")))
                .unwrap()
                .trim(),
            run_id,
        );
        (run_id, pids)
    }

    async fn assert_cleanup(&self, issue: &str, run_id: &str, pids: [u32; 2]) {
        let event = eventually("process_cleanup lifecycle event", || {
            self.store
                .list_events_since(issue, 0, 100)
                .unwrap()
                .into_iter()
                .find(|event| {
                    event.run_id.as_deref() == Some(run_id)
                        && event.kind == "lifecycle"
                        && event.payload.starts_with("process_cleanup ")
                })
        })
        .await;
        assert_eq!(
            event.payload,
            "process_cleanup matched=2 exited_after_term=1 killed=1 skipped=0 failed=0"
        );
        eventually("detached processes stopped", || {
            pids.iter().all(|&pid| !alive(pid)).then_some(())
        })
        .await;
    }

    async fn stop(self) {
        self.shutdown.send(true).unwrap();
        self.loop_task.await.unwrap().unwrap();
    }
}

fn write_issue(root: &Path, issue: &str, state: &str) {
    let path = root.join("issues").join(format!("{issue}.md"));
    let pending = path.with_extension("tmp");
    fs::write(
        &pending,
        format!("---\nid: {issue}\nidentifier: {issue}\ntitle: Fixture\nstate: {state}\n---\n"),
    )
    .unwrap();
    fs::rename(pending, path).unwrap();
}

async fn eventually<T>(description: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
    loop {
        if let Some(result) = check() {
            return result;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn alive(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    output.status.success()
        && !String::from_utf8_lossy(&output.stdout)
            .trim()
            .starts_with('Z')
}

#[tokio::test]
async fn cleans_up_after_normal_completion() {
    let host = Host::start(&["DEMO-OK"], 20_000, 1);
    let (run, pids) = host.attempt("DEMO-OK", 1).await;
    let finished = eventually("normal runner exit", || {
        host.store
            .list_runs_paged(0, 10)
            .unwrap()
            .into_iter()
            .find(|row| row.run_id == run && row.finished_at.is_some())
    })
    .await;
    assert_eq!(finished.exit_code, Some(0));
    write_issue(host.root.path(), "DEMO-OK", "done");
    host.assert_cleanup("DEMO-OK", &run, pids).await;
    host.stop().await;
}

#[tokio::test]
async fn cleans_up_after_runner_timeout() {
    let host = Host::start(&["DEMO-SLOW"], 1_500, 1);
    let (run, pids) = host.attempt("DEMO-SLOW", 1).await;
    host.assert_cleanup("DEMO-SLOW", &run, pids).await;
    let runs = host.store.list_runs_paged(0, 10).unwrap();
    let timed_out = runs.iter().find(|row| row.run_id == run).unwrap();
    assert_eq!(timed_out.outcome.as_deref(), Some("interrupted"));
    assert!(host
        .store
        .list_events_since("DEMO-SLOW", 0, 100)
        .unwrap()
        .iter()
        .any(|event| event.run_id.as_deref() == Some(&run)
            && event.payload == "Interrupted turn_timeout"));
    host.stop().await;
}

#[tokio::test]
async fn reconcile_cleans_up_after_issue_leaves_active_state() {
    let host = Host::start(&["DEMO-PAUSE"], 20_000, 1);
    let (run, pids) = host.attempt("DEMO-PAUSE", 1).await;
    write_issue(host.root.path(), "DEMO-PAUSE", "paused");
    host.assert_cleanup("DEMO-PAUSE", &run, pids).await;
    let runs = host.store.list_runs_paged(0, 10).unwrap();
    assert_eq!(runs[0].outcome.as_deref(), Some("released"));
    host.stop().await;
}

#[tokio::test]
async fn failed_attempt_spares_concurrent_attempt_retry_and_unmarked_control() {
    let host = Host::start(&["DEMO-ERR", "DEMO-PEER"], 20_000, 2);
    let mut control = Command::new(host.root.path().join("fixture"))
        .args(["--exact", "tests::process_cleanup::detached_fixture"])
        .current_dir(host.root.path())
        .env_remove("DAR_RUN_MARKER")
        .env("DAR_TEST_CHILD", host.root.path().join("unmarked"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    eventually("unmarked control ready", || {
        host.root.path().join("unmarked").exists().then_some(())
    })
    .await;

    let (failed, failed_pids) = host.attempt("DEMO-ERR", 1).await;
    let (peer, peer_pids) = host.attempt("DEMO-PEER", 1).await;
    let (retry, retry_pids) = host.attempt("DEMO-ERR", 2).await;
    assert_ne!(failed, retry);
    assert_ne!(peer, retry);
    assert_ne!(failed, peer);
    assert!(
        alive(failed_pids[1]),
        "retry should start during the cleanup grace period"
    );

    host.assert_cleanup("DEMO-ERR", &failed, failed_pids).await;
    let runs = host.store.list_runs_paged(0, 10).unwrap();
    let failed_run = runs.iter().find(|row| row.run_id == failed).unwrap();
    assert_eq!(failed_run.exit_code, Some(17));
    assert_eq!(failed_run.outcome.as_deref(), Some("RetryQueued"));
    assert!(peer_pids.into_iter().chain(retry_pids).all(alive));
    assert!(control.try_wait().unwrap().is_none());
    control.kill().unwrap();
    control.wait().unwrap();

    write_issue(host.root.path(), "DEMO-PEER", "paused");
    write_issue(host.root.path(), "DEMO-ERR", "paused");
    tokio::join!(
        host.assert_cleanup("DEMO-PEER", &peer, peer_pids),
        host.assert_cleanup("DEMO-ERR", &retry, retry_pids),
    );
    host.stop().await;
}

#[tokio::test]
async fn records_each_skip_and_left_over_process_of_an_attempt() {
    let host = Host::start(&["DEMO-SKIP"], 20_000, 1);
    let (run, [_, stripped]) = host.attempt("DEMO-SKIP", 1).await;
    write_issue(host.root.path(), "DEMO-SKIP", "done");
    let events = eventually("process_cleanup records", || {
        let events: Vec<String> = host
            .store
            .list_events_since("DEMO-SKIP", 0, 100)
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.run_id.as_deref() == Some(run.as_str())
                    && event.kind == "lifecycle"
                    && event.payload.starts_with("process_cleanup")
            })
            .map(|event| event.payload)
            .collect();
        events
            .iter()
            .any(|event| event.starts_with("process_cleanup_left_over "))
            .then_some(events)
    })
    .await;
    let record = |pass, phase| {
        format!(
            "process_cleanup_skip pass={pass} phase={phase} pid={stripped} \
             name=\"sleep\" reason=marker absent"
        )
    };
    assert_eq!(
        events,
        [
            "process_cleanup matched=2 exited_after_term=1 killed=0 skipped=1 failed=0".into(),
            record(1, "KILL"),
            record(2, "TERM"),
            record(3, "TERM"),
            format!("process_cleanup_left_over pid={stripped} name=\"sleep\" reason=marker absent"),
        ]
    );
    assert!(alive(stripped));
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(stripped as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    host.stop().await;
}
