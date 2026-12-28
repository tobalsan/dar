//! End-to-end integration test for the `opencode serve` + host MCP bridge path.
//!
//! Drives a real OpenCode 2.x `opencode serve` child (the exact HTTP/SSE protocol
//! `runner-opencode` drives) wired to the host-owned `example-mcp-bridge` via an
//! `mcp.servers.dar` block in `OPENCODE_CONFIG_CONTENT`, the same document the
//! production runner writes. With `codemode` off, opencode surfaces the host
//! tools as direct tools named `dar_<tool>`.
//!
//! Two paths are exercised, both in the SAME session to prove session survival:
//!   1. Happy path — ask the agent to call `echo_upper` with valid input and
//!      assert the in-host result `HELLO FROM SPIKE [via-config]` returns in a
//!      `session.tool.success` event of a direct `dar_echo_upper` call.
//!   2. Failure path — ask the agent to call `echo_upper` with a malformed
//!      argument (no `text`). The bridge returns a structured `isError` result
//!      (NOT a transport fault); the session does not stall and stays usable for
//!      a follow-up turn that completes normally.
//!
//! The non-empty `--suffix` passed to the bridge stands in for resolved
//! `extensions.example-tool.suffix` config: it only appears in the result if the
//! bridge threaded extension config into the tool's register() pass, guarding
//! the config-parity contract on the opencode path too.
//!
//! Gated: skips (passes) unless `opencode` is installed and authed and
//! `DAR_OPENCODE_E2E=1` is set, so CI without an opencode login is
//! unaffected.
//!
//! Run it explicitly with:
//!   DAR_OPENCODE_E2E=1 cargo test -p example-tool --test opencode_serve_e2e -- --nocapture

use std::ffi::OsString;
use std::process::Command;
use std::time::Duration;

use opencode_client::{EventStream, OpenCodeEvent, OpenCodeServer};

const SUFFIX: &str = " [via-config]";
/// A model of the host OpenCode Go login.
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

fn opencode_available() -> bool {
    std::env::var("DAR_OPENCODE_E2E").as_deref() == Ok("1")
        && Command::new("opencode")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// The config document DAR writes, with the bridge as the `dar` MCP server.
fn config_content(bridge: &str) -> String {
    let bridge = cap_runner::HostToolBridge {
        command: bridge.to_string(),
        args: vec!["--suffix".to_string(), SUFFIX.to_string()],
    };
    runner_core::opencode_config(Some(MODEL), Some(&bridge)).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn opencode_serve_calls_echo_upper_through_host_bridge_and_survives_failure() {
    if !opencode_available() {
        eprintln!("skipping opencode e2e: set DAR_OPENCODE_E2E=1 with opencode installed + authed");
        return;
    }

    let bridge = env!("CARGO_BIN_EXE_example-mcp-bridge");
    let workspace = tempfile::tempdir().unwrap();
    let session_dir = workspace.path().join("sess");
    let config_dir = session_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    let content = config_content(bridge);
    let config_path = config_dir.join("opencode.json");
    std::fs::write(&config_path, &content).unwrap();

    let env: Vec<(OsString, OsString)> = vec![
        (
            OsString::from("OPENCODE_CONFIG"),
            config_path.clone().into_os_string(),
        ),
        (
            OsString::from("OPENCODE_CONFIG_DIR"),
            config_dir.clone().into_os_string(),
        ),
        (
            OsString::from("OPENCODE_CONFIG_CONTENT"),
            OsString::from(content),
        ),
        (
            OsString::from("XDG_DATA_HOME"),
            session_dir.join("data").into_os_string(),
        ),
        (
            OsString::from("XDG_STATE_HOME"),
            session_dir.join("state").into_os_string(),
        ),
        (
            OsString::from("XDG_CACHE_HOME"),
            session_dir.join("cache").into_os_string(),
        ),
    ];

    let args = vec![
        OsString::from("serve"),
        OsString::from("--hostname"),
        OsString::from("127.0.0.1"),
        OsString::from("--port"),
        OsString::from("0"),
    ];

    let mut server = OpenCodeServer::spawn(OsString::from("opencode"), args, env, workspace.path())
        .await
        .expect("spawn opencode serve");
    let client = server.client();
    client
        .seed_credentials(std::ffi::OsStr::new("opencode"))
        .await
        .expect("seed the host opencode login");
    let mut events = client.events().await.expect("open opencode event stream");
    let session_id = client
        .create_session("ALG-258-e2e", None)
        .await
        .expect("create session");

    // ---- Happy path: valid echo_upper call returns in-session over SSE -------
    let expected = format!("HELLO FROM SPIKE{SUFFIX}");
    client
        .send_prompt(
            &session_id,
            "Call the dar_echo_upper host tool with {\"text\":\"hello from spike\"}. \
             Then reply with exactly the tool's output text and nothing else.",
        )
        .await
        .expect("send happy-path prompt");
    let happy = turn(&mut events, &session_id).await;
    assert!(
        happy
            .iter()
            .any(|event| is_echo(event, "session.tool.success")
                && event.data.to_string().contains(&expected)),
        "expected a direct dar_echo_upper call to return {expected:?}"
    );

    // ---- Failure path: malformed call -> structured isError, no stall --------
    client
        .send_prompt(
            &session_id,
            "Call the dar_echo_upper host tool with NO arguments at all (an empty \
             object {}). Report back whether the tool returned an error and the error text.",
        )
        .await
        .expect("send malformed-call prompt");
    // The turn reaching `succeeded` proves the session did not stall.
    let failed = turn(&mut events, &session_id).await;
    assert!(
        failed
            .iter()
            .any(|event| is_echo(event, "session.tool.failed")
                || (is_echo(event, "session.tool.success")
                    && event.data.to_string().contains("requires a 'text'"))),
        "expected the malformed call to surface a structured failure in-session"
    );

    // ---- Survival: a follow-up turn still completes normally -----------------
    let survive_expected = "STILL ALIVE [via-config]";
    client
        .send_prompt(
            &session_id,
            "Now call dar_echo_upper with {\"text\":\"still alive\"} and reply with \
             exactly the tool's output text and nothing else.",
        )
        .await
        .expect("send survival prompt");
    let survived = turn(&mut events, &session_id).await;
    assert!(
        survived
            .iter()
            .any(|event| event.data.to_string().contains(survive_expected)),
        "follow-up turn did not produce {survive_expected:?}"
    );

    server
        .kill_and_wait(Duration::from_secs(5))
        .await
        .expect("stop opencode serve");
}

fn is_echo(event: &OpenCodeEvent, kind: &str) -> bool {
    event.kind == kind && event.tool_name.as_deref() == Some("dar_echo_upper")
}

/// The events of one turn, up to the session's `execution.succeeded`.
async fn turn(events: &mut EventStream, session_id: &str) -> Vec<OpenCodeEvent> {
    let mut seen = Vec::new();
    let drain = async {
        loop {
            let event = events
                .next_event()
                .await
                .expect("event stream")
                .expect("event stream closed");
            if event.session_id.as_deref() != Some(session_id) {
                continue;
            }
            match event.kind.as_str() {
                "session.execution.succeeded" => return,
                "session.execution.failed" | "session.execution.interrupted" => {
                    panic!("turn did not succeed: {}", event.data)
                }
                _ => seen.push(event),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(240), drain)
        .await
        .expect("turn timed out");
    seen
}
