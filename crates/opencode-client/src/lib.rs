//! Client for an OpenCode 2.x server (tested with 2.5.1): spawn `opencode
//! serve` with a per-spawn password, drive sessions, and read typed events.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Context, Error, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::{Client, Method, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::{Child, ChildStdin, Command};

/// Basic auth user OpenCode pairs with `OPENCODE_PASSWORD`.
const USER: &str = "opencode";
/// Longest wait for `opencode auth export`.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct OpenCodeServer {
    base_url: String,
    password: String,
    child: Child,
    /// Held open for the life of the handle: `--stdio` ends the server on EOF.
    /// Kept outside `child`, because `Child::wait` closes its own stdin.
    _stdin: Option<ChildStdin>,
}

impl std::fmt::Debug for OpenCodeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCodeServer")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct OpenCodeClient {
    base_url: String,
    password: String,
    client: Client,
}

/// A session's model, with the optional reasoning effort as `variant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelRef {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl ModelRef {
    /// Parse `provider/model`. `None` when there is no provider part.
    pub fn parse(model: &str) -> Option<Self> {
        let (provider, id) = model.split_once('/')?;
        Some(Self {
            provider_id: provider.to_string(),
            id: id.to_string(),
            variant: None,
        })
    }

    pub fn with_variant(mut self, variant: Option<&str>) -> Self {
        self.variant = variant.map(str::to_string);
        self
    }
}

/// One `/api/event` frame.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenCodeEvent {
    /// The frame as received, for logs.
    pub raw: String,
    /// The event `type`.
    pub kind: String,
    pub session_id: Option<String>,
    pub data: Value,
    /// Tool name of a `session.tool.*` event. OpenCode names a tool only when
    /// its input starts, so the stream remembers it for each call id.
    pub tool_name: Option<String>,
}

pub struct EventStream {
    stream: futures_util::stream::BoxStream<'static, reqwest::Result<Bytes>>,
    buffer: String,
    tools: HashMap<String, String>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct Identified {
    id: String,
}

/// One entry of `opencode auth export`. Holds a secret: no `Debug`.
#[derive(Deserialize, Serialize)]
struct Credential {
    id: String,
    #[serde(rename = "integrationID")]
    integration_id: String,
    label: String,
    #[serde(skip_serializing, default)]
    active: bool,
    value: Value,
}

/// Number of times `spawn` will retry after the child exits before becoming
/// healthy (e.g. because another process grabbed the reserved port first).
const SPAWN_ATTEMPTS: u32 = 3;

/// Distinguishes "child exited before the health check passed" (retryable,
/// since it's usually a port race) from any other spawn failure.
enum SpawnOnceError {
    ExitedBeforeHealthy(Error),
    Other(Error),
}

impl OpenCodeServer {
    pub async fn spawn(
        command: impl Into<OsString>,
        args: impl IntoIterator<Item = OsString>,
        env: impl IntoIterator<Item = (OsString, OsString)>,
        cwd: &Path,
    ) -> Result<Self> {
        let command = command.into();
        let args = args.into_iter().collect::<Vec<_>>();
        let env = env.into_iter().collect::<Vec<_>>();
        for attempt in 1..=SPAWN_ATTEMPTS {
            match Self::spawn_once(command.clone(), args.clone(), env.clone(), cwd).await {
                Ok(server) => return Ok(server),
                Err(SpawnOnceError::ExitedBeforeHealthy(_)) if attempt < SPAWN_ATTEMPTS => {
                    continue;
                }
                Err(SpawnOnceError::ExitedBeforeHealthy(e)) => return Err(e),
                Err(SpawnOnceError::Other(e)) => return Err(e),
            }
        }
        unreachable!("loop always returns on its last iteration")
    }

    async fn spawn_once(
        command: OsString,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        cwd: &Path,
    ) -> Result<Self, SpawnOnceError> {
        let port = reserve_local_port().map_err(SpawnOnceError::Other)?;
        let base_url = format!("http://127.0.0.1:{port}");
        let port_arg = OsString::from(port.to_string());
        let args = args
            .into_iter()
            .map(|arg| if arg == "0" { port_arg.clone() } else { arg })
            .collect::<Vec<_>>();
        let password = uuid::Uuid::new_v4().simple().to_string();
        let mut cmd = Command::new(command);
        runner_core::scrub_loaded_env(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            // With `--stdio`, OpenCode drops the password from its environment,
            // so tool processes do not get it. It also ends with its owner.
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.envs(env);
        cmd.env("OPENCODE_PASSWORD", &password);
        runner_core::setup_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .context("spawning opencode serve")
            .map_err(SpawnOnceError::Other)?;
        let stdin = child.stdin.take();
        let mut server = Self {
            base_url,
            password,
            child,
            _stdin: stdin,
        };
        let client = server.client();
        let health = client.wait_for_health(Duration::from_secs(20));
        tokio::pin!(health);
        tokio::select! {
            result = &mut health => {
                if let Err(e) = result {
                    let _ = server.kill_and_wait(Duration::from_secs(1)).await;
                    return Err(SpawnOnceError::Other(e));
                }
            }
            status = server.child.wait() => {
                let status = status
                    .context("waiting for opencode serve during health check")
                    .map_err(SpawnOnceError::Other)?;
                return Err(SpawnOnceError::ExitedBeforeHealthy(anyhow!(
                    "opencode server exited before becoming healthy: {status}"
                )));
            }
        }
        Ok(server)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn client(&self) -> OpenCodeClient {
        OpenCodeClient::new(self.base_url.clone(), self.password.clone())
    }

    pub async fn wait(&mut self) -> Result<ExitStatus> {
        self.child
            .wait()
            .await
            .context("waiting for opencode serve")
    }

    /// Stop the server: SIGTERM to its process group, then SIGKILL after
    /// `grace`. OpenCode answers SIGTERM with exit code 143.
    pub async fn kill_and_wait(&mut self, grace: Duration) -> Result<ExitStatus> {
        if let Some(pid) = self.pid() {
            runner_core::term_then_kill(pid, grace);
        }
        self.wait().await
    }
}

impl OpenCodeClient {
    pub fn new(base_url: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            password: password.into(),
            client: Client::new(),
        }
    }

    pub async fn wait_for_health(&self, timeout: Duration) -> Result<()> {
        let healthy = async {
            loop {
                // OpenCode serves a web UI for unknown routes, so only a JSON
                // body with a version proves this is the 2.x API.
                if let Ok(response) = self.request(Method::GET, "/api/info").send().await {
                    if response.status().is_success()
                        && response
                            .json::<Value>()
                            .await
                            .is_ok_and(|info| info["version"].is_string())
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        tokio::time::timeout(timeout, healthy)
            .await
            .map_err(|_| anyhow!("opencode server did not become healthy; DAR needs OpenCode 2.x"))
    }

    pub async fn create_session(&self, title: &str, model: Option<&ModelRef>) -> Result<String> {
        let mut body = json!({ "title": title });
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        let session = self
            .post("/api/session", &body, "creating opencode session")
            .await?
            .json::<Envelope<Identified>>()
            .await
            .context("decoding opencode session")?;
        Ok(session.data.id)
    }

    pub async fn select_model(&self, session_id: &str, model: &ModelRef) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/model"),
            &json!({ "model": model }),
            "selecting opencode model",
        )
        .await?;
        Ok(())
    }

    /// Send a prompt. A prompt during a running turn steers it.
    pub async fn send_prompt(&self, session_id: &str, prompt: &str) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/prompt"),
            &json!({ "text": prompt }),
            "sending opencode prompt",
        )
        .await?;
        Ok(())
    }

    /// Ask for a compaction. The response only acknowledges it: it settles on
    /// `session.compaction.ended` or `session.compaction.failed`.
    pub async fn compact(&self, session_id: &str) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/compact"),
            &json!({}),
            "compacting opencode session",
        )
        .await?;
        Ok(())
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/interrupt"),
            &json!({}),
            "interrupting opencode session",
        )
        .await?;
        Ok(())
    }

    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/permission/{request_id}/reply"),
            &json!({ "decision": decision }),
            "responding to opencode permission request",
        )
        .await?;
        Ok(())
    }

    /// Answer a form. `answer` maps each field key to its value.
    pub async fn reply_form(&self, session_id: &str, form_id: &str, answer: &Value) -> Result<()> {
        self.post(
            &format!("/api/session/{session_id}/form/{form_id}/reply"),
            &json!({ "answer": answer }),
            "answering opencode question",
        )
        .await?;
        Ok(())
    }

    /// True when the server knows `session_id` (persisted in its sqlite store,
    /// so ids survive server restarts). 404 is "no", not an error.
    pub async fn session_exists(&self, session_id: &str) -> Result<bool> {
        let response = self
            .request(Method::GET, &format!("/api/session/{session_id}"))
            .send()
            .await
            .context("checking opencode session")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        response
            .error_for_status()
            .context("checking opencode session")?;
        Ok(true)
    }

    /// Replace this server's credentials with the host's OpenCode login, from
    /// `<command> auth export`. Call it before the first prompt. A failed
    /// export leaves the server's credentials; a later failure can leave the
    /// login incomplete. No error holds export output.
    pub async fn seed_credentials(&self, command: &OsStr) -> Result<()> {
        let mut exported = export_credentials(command).await?;
        // A new entry becomes the active one, so the active entry goes last.
        exported.sort_by_key(|credential| credential.active);

        tokio::time::timeout(EXPORT_TIMEOUT, self.replace_credentials(&exported))
            .await
            .map_err(|_| anyhow!("replacing opencode credentials timed out"))?
    }

    async fn replace_credentials(&self, exported: &[Credential]) -> Result<()> {
        const LISTING: &str = "listing opencode credentials";
        let current = self
            .request(Method::GET, "/api/credential")
            .send()
            .await
            .context(LISTING)?
            .error_for_status()
            .context(LISTING)?
            .json::<Envelope<Vec<Identified>>>()
            .await
            .map_err(|_| anyhow!("decoding opencode credentials failed"))?;
        for credential in current.data {
            self.request(
                Method::DELETE,
                &format!("/api/credential/{}", credential.id),
            )
            .send()
            .await
            .context("removing an opencode credential")?
            .error_for_status()
            .context("removing an opencode credential")?;
        }
        for credential in exported {
            self.post(
                "/api/credential",
                &json!(credential),
                "adding an opencode credential",
            )
            .await?;
        }
        Ok(())
    }

    pub async fn events(&self) -> Result<EventStream> {
        let response = self
            .request(Method::GET, "/api/event")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .context("opening opencode event stream")?
            .error_for_status()
            .context("opening opencode event stream")?;
        Ok(EventStream {
            stream: response.bytes_stream().boxed(),
            buffer: String::new(),
            tools: HashMap::new(),
        })
    }

    async fn post(
        &self,
        path: &str,
        body: &Value,
        action: &'static str,
    ) -> Result<reqwest::Response> {
        self.request(Method::POST, path)
            .json(body)
            .send()
            .await
            .context(action)?
            .error_for_status()
            .context(action)
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base_url))
            .basic_auth(USER, Some(&self.password))
    }
}

/// The host login, read with the host environment and kept in memory only.
async fn export_credentials(command: &OsStr) -> Result<Vec<Credential>> {
    let mut cmd = Command::new(command);
    runner_core::scrub_loaded_env(&mut cmd);
    cmd.args(["auth", "export", "--standalone"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(EXPORT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("opencode auth export timed out"))?
        .context("running opencode auth export")?;
    if !output.status.success() {
        return Err(anyhow!("opencode auth export failed: {}", output.status));
    }
    // A decode error can quote the input, so it is not passed on.
    let credentials = serde_json::from_slice::<Vec<Credential>>(&output.stdout)
        .map_err(|_| anyhow!("opencode auth export printed an unknown format"))?;
    if credentials.is_empty() {
        return Err(anyhow!("opencode auth export found no login"));
    }
    Ok(credentials)
}

impl EventStream {
    pub async fn next_event(&mut self) -> Result<Option<OpenCodeEvent>> {
        loop {
            if let Some((raw, rest)) = split_sse_frame(&self.buffer) {
                self.buffer = rest;
                if let Some(event) = self.decode(&raw) {
                    return Ok(Some(event));
                }
                continue;
            }
            let Some(chunk) = self.stream.next().await else {
                let raw = std::mem::take(&mut self.buffer);
                return Ok(self.decode(&raw));
            };
            let chunk = chunk.context("reading opencode event stream")?;
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    fn decode(&mut self, frame: &str) -> Option<OpenCodeEvent> {
        let raw = frame_data(frame)?;
        let mut value = serde_json::from_str::<Value>(&raw).ok()?;
        let kind = value.get("type")?.as_str()?.to_string();
        let data = value.get_mut("data").map(Value::take).unwrap_or_default();
        let session_id = data
            .get("sessionID")
            .or_else(|| data.pointer("/form/sessionID"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut tool_name = None;
        if kind.starts_with("session.tool.") {
            let call = data.get("id").and_then(Value::as_str).unwrap_or_default();
            let key = format!("{}/{call}", session_id.as_deref().unwrap_or_default());
            tool_name = match kind.as_str() {
                "session.tool.input.started" => {
                    let name = data.get("name").and_then(Value::as_str).map(str::to_string);
                    if let Some(name) = &name {
                        self.tools.insert(key, name.clone());
                    }
                    name
                }
                "session.tool.success" | "session.tool.failed" => self.tools.remove(&key),
                _ => self.tools.get(&key).cloned(),
            };
        }
        Some(OpenCodeEvent {
            raw,
            kind,
            session_id,
            data,
            tool_name,
        })
    }
}

fn reserve_local_port() -> Result<u16> {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .context("reserving local opencode port")?;
    Ok(listener.local_addr()?.port())
}

fn split_sse_frame(buffer: &str) -> Option<(String, String)> {
    if let Some(pos) = buffer.find("\n\n") {
        return Some((buffer[..pos].to_string(), buffer[pos + 2..].to_string()));
    }
    if let Some(pos) = buffer.find("\r\n\r\n") {
        return Some((buffer[..pos].to_string(), buffer[pos + 4..].to_string()));
    }
    None
}

/// The joined `data:` lines of one server-sent event frame.
fn frame_data(frame: &str) -> Option<String> {
    let data = frame
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|value| value.trim_start().trim_end_matches('\r'))
        .collect::<Vec<_>>();
    (!data.is_empty()).then(|| data.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State};
    use axum::response::sse::{Event, Sse};
    use axum::response::IntoResponse;
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    use futures_util::stream;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener as TokioTcpListener;

    async fn serve(app: Router) -> OpenCodeClient {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        OpenCodeClient::new(format!("http://{addr}"), "pw-test")
    }

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    fn record(seen: &Seen, what: impl Into<String>, body: Value) {
        seen.lock().unwrap().push((what.into(), body));
    }

    #[tokio::test]
    async fn health_rejects_the_html_fallback_and_names_the_needed_version() {
        let app = Router::new().route(
            "/api/info",
            get(|| async { axum::response::Html("<html></html>") }),
        );
        let client = serve(app).await;
        let err = client
            .wait_for_health(Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("OpenCode 2.x"), "{err:#}");
    }

    #[tokio::test]
    async fn session_model_reference_uses_id_provider_and_variant() {
        async fn create(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
            record(&seen, "create", body);
            Json(json!({ "data": { "id": "ses_1" } }))
        }
        async fn select(State(seen): State<Seen>, Json(body): Json<Value>) -> impl IntoResponse {
            record(&seen, "select", body);
            axum::http::StatusCode::NO_CONTENT
        }
        let seen = Seen::default();
        let app = Router::new()
            .route("/api/session", post(create))
            .route("/api/session/ses_1/model", post(select))
            .with_state(seen.clone());
        let client = serve(app).await;
        let model = ModelRef::parse("acme/group/m1")
            .unwrap()
            .with_variant(Some("high"));

        assert_eq!(
            client.create_session("T-1", Some(&model)).await.unwrap(),
            "ses_1"
        );
        client.create_session("T-2", None).await.unwrap();
        client.select_model("ses_1", &model).await.unwrap();

        let reference = json!({ "providerID": "acme", "id": "group/m1", "variant": "high" });
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (
                    "create".to_string(),
                    json!({ "title": "T-1", "model": reference })
                ),
                ("create".to_string(), json!({ "title": "T-2" })),
                ("select".to_string(), json!({ "model": reference })),
            ]
        );
    }

    #[tokio::test]
    async fn session_exists_reports_found_and_missing() {
        async fn session(Path(session): Path<String>) -> impl IntoResponse {
            if session == "ses_1" {
                Json(json!({ "data": { "id": "ses_1" } })).into_response()
            } else {
                axum::http::StatusCode::NOT_FOUND.into_response()
            }
        }
        let client = serve(Router::new().route("/api/session/:session", get(session))).await;
        assert!(client.session_exists("ses_1").await.unwrap());
        assert!(!client.session_exists("missing").await.unwrap());
    }

    fn write_script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("fake-opencode.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    async fn credential_server(seen: Seen) -> OpenCodeClient {
        async fn list() -> Json<Value> {
            Json(json!({ "data": [{ "id": "cred_old" }] }))
        }
        async fn remove(State(seen): State<Seen>, Path(id): Path<String>) -> impl IntoResponse {
            record(&seen, format!("delete {id}"), Value::Null);
            axum::http::StatusCode::NO_CONTENT
        }
        async fn add(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
            record(&seen, "add", body);
            Json(json!({ "data": {} }))
        }
        serve(
            Router::new()
                .route("/api/credential", get(list).post(add))
                .route("/api/credential/:id", delete(remove))
                .with_state(seen),
        )
        .await
    }

    #[tokio::test]
    async fn seeding_replaces_credentials_and_adds_the_active_entry_last() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            r#"[ "$1 $2 $3" = "auth export --standalone" ] || exit 1
cat <<'JSON'
[{"id":"cred_new","integrationID":"acme","label":"b","active":true,"value":{"type":"key","key":"k-new"}},
 {"id":"cred_spare","integrationID":"acme","label":"a","active":false,"value":{"type":"key","key":"k-spare"}}]
JSON"#,
        );
        let seen = Seen::default();
        let client = credential_server(seen.clone()).await;

        client.seed_credentials(script.as_os_str()).await.unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("delete cred_old".to_string(), Value::Null),
                (
                    "add".to_string(),
                    json!({"id":"cred_spare","integrationID":"acme","label":"a","value":{"type":"key","key":"k-spare"}})
                ),
                (
                    "add".to_string(),
                    json!({"id":"cred_new","integrationID":"acme","label":"b","value":{"type":"key","key":"k-new"}})
                ),
            ]
        );
    }

    #[tokio::test]
    async fn seeding_keeps_the_session_credentials_when_the_export_is_unusable() {
        for body in ["echo k-secret; exit 3", "echo '[]'", "echo '\"k-secret\"'"] {
            let dir = tempfile::tempdir().unwrap();
            let script = write_script(dir.path(), body);
            let seen = Seen::default();
            let client = credential_server(seen.clone()).await;

            let err = client
                .seed_credentials(script.as_os_str())
                .await
                .unwrap_err();

            assert!(!format!("{err:#}").contains("k-secret"), "{err:#}");
            assert!(seen.lock().unwrap().is_empty(), "{body}");
        }
    }

    #[tokio::test]
    async fn events_carry_the_session_and_resolve_the_tool_name() {
        async fn events(
        ) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            Sse::new(stream::iter(
                [
                    r#"{"id":"e1","type":"session.tool.input.started","data":{"sessionID":"s1","id":"call_1","name":"dar_echo"}}"#,
                    r#"{"id":"e2","type":"session.tool.called","data":{"sessionID":"s1","id":"call_1","input":{}}}"#,
                    r#"{"id":"e3","type":"session.tool.success","data":{"sessionID":"s1","id":"call_1","content":[]}}"#,
                    r#"{"id":"e4","type":"form.created","data":{"form":{"id":"frm_1","sessionID":"s1"}}}"#,
                ]
                .map(|data| Ok(Event::default().data(data))),
            ))
        }
        let client = serve(Router::new().route("/api/event", get(events))).await;
        let mut stream = client.events().await.unwrap();
        let mut seen = Vec::new();
        while let Some(event) = stream.next_event().await.unwrap() {
            seen.push((event.kind, event.session_id, event.tool_name));
        }
        let s1 = || Some("s1".to_string());
        let echo = || Some("dar_echo".to_string());
        assert_eq!(
            seen,
            vec![
                ("session.tool.input.started".to_string(), s1(), echo()),
                ("session.tool.called".to_string(), s1(), echo()),
                ("session.tool.success".to_string(), s1(), echo()),
                ("form.created".to_string(), s1(), None),
            ]
        );
    }

    /// An OpenCode 2.x server: Basic auth with the password from the
    /// environment, HTML for unknown routes, exit 143 on SIGTERM.
    const CLEAN_SERVER: &str = r#"PORT=""
STDIO=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --port) shift; PORT="$1" ;;
    --stdio) STDIO=1 ;;
  esac
  shift
done
exec 3<&0
exec python3 - "$PORT" "$STDIO" <<'PY'
import base64, json, os, signal, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

signal.signal(signal.SIGTERM, lambda *_: os._exit(143))
AUTH = "Basic " + base64.b64encode(("opencode:" + os.environ["OPENCODE_PASSWORD"]).encode()).decode()

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args): pass
    def _send(self, code, kind, body):
        self.send_response(code)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.headers.get("authorization") != AUTH:
            return self._send(401, "text/plain", b"")
        if self.path == "/api/info":
            return self._send(200, "application/json", json.dumps({"version": "2.5.1"}).encode())
        self._send(200, "text/html", b"<html></html>")

# `--stdio`: the server ends when its owner closes the pipe.
def owner():
    while os.read(3, 4096):
        pass
    os._exit(0)

if sys.argv[2]:
    threading.Thread(target=owner, daemon=True).start()
ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY"#;

    fn serve_args() -> [OsString; 5] {
        ["serve", "--hostname", "127.0.0.1", "--port", "0"].map(OsString::from)
    }

    #[tokio::test]
    async fn server_spawn_authenticates_and_stops_with_exit_143() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), CLEAN_SERVER);
        let mut server = OpenCodeServer::spawn(script.as_os_str(), serve_args(), [], dir.path())
            .await
            .unwrap();
        let status = server.kill_and_wait(Duration::from_secs(2)).await.unwrap();
        assert_eq!(status.code(), Some(143));
    }

    #[tokio::test]
    async fn server_ends_when_its_owner_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), CLEAN_SERVER);
        let server = OpenCodeServer::spawn(script.as_os_str(), serve_args(), [], dir.path())
            .await
            .unwrap();
        let client = server.client();
        drop(server);
        for _ in 0..50 {
            if client
                .wait_for_health(Duration::from_millis(500))
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("opencode serve outlived its owner");
    }

    #[tokio::test]
    async fn server_spawn_reports_abnormal_health_failure() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "exit 42");
        let err = OpenCodeServer::spawn(script.as_os_str(), serve_args(), [], dir.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exited"), "{err:#}");
    }
}
