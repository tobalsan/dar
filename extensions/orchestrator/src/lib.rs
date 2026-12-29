//! The orchestration loop (PRD steps 1-9).
//!
//! Owns an in-memory run registry of `max_concurrent` slots, a retry queue with
//! exponential backoff, and the short continuation retry. Ticks every
//! `poll_interval_ms`, draining `ControlMsg`s between/within ticks. It observes
//! issue state and controls child-process lifetime. The only tracker writes it
//! performs are safety/parking writes to needs-human.
//!
//! Run-state machine per slot:
//!   dispatch -> Running
//!   reconcile finds missing/terminal/non-active -> kill -> Cancelled, release
//!   normal exit (0) + still active        -> continuation retry (1s)
//!   normal exit (0) + terminal/neither    -> Succeeded, release
//!   abnormal exit                         -> backoff retry, or Failed at cap
//!   operator Stop                         -> kill -> Cancelled (no retry)
//!
//! ## WORKFLOW.md hot-reload
//!
//! At the start of each tick the orchestrator calls `prompt.maybe_reload()`. On
//! a successful reload it re-derives `effective_cfg` from the new frontmatter +
//! the base `agent_cfg`. If the tracker's active/terminal states changed the
//! tracker is rebuilt so `poll_candidates` uses the new filter immediately.
//! Loop-timing changes (poll_interval_ms) take effect on the next sleep.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use host_api::Extension;
use orchestrator_api::{
    DispatchRequested, RunRequested, RunSnapshot, CONTROL_TOPIC, DISPATCH_REQUESTED_TOPIC,
    RUN_REQUESTED_TOPIC, RUN_SNAPSHOT_TOPIC,
};
use system_files::bus::{SystemContext, SYSTEM_CONTEXT_TOPIC};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;

use crate::agent_config_reload::AgentConfigReloader;
use crate::config::AgentConfig;
use crate::domain::Issue;
use crate::hitl::{HitlNotification, HitlNotify};
use crate::paths::{issue_workspace, issue_workspace_path, workflow_key, AgentPaths};
use crate::prompt::PromptRenderer;
use crate::runner::{ExitKind, KillReason, RunnerHandle, SpawnParams, TurnDecision};
use crate::state::{
    ActiveRun, AgentInfo, AppState, ControlMsg, ControlReply, HistoryEntry, QueueItem, RetryItem,
    RunStatus,
};
use crate::store::{
    new_run_id, NewClaim, NewEvent, NewHeartbeat, NewRun, RunFinish, Store,
    ACTIVE_CONTINUATION_MARKER,
};
use crate::workflow_config::EffectiveLoopConfig;
use std::path::Path;
use std::sync::Mutex;
use tokio::process::Command;

pub mod agent_config_reload;
pub mod config;
pub mod domain;
pub mod dotenv;
pub mod hitl;
pub mod logging;
pub mod paths;
pub mod prompt;
pub mod reload_secrets;
pub mod run_query;
pub mod runner;
pub mod state;
pub mod store;
pub mod thinking;
pub mod tracker;

pub mod workflow_config;

/// Max backoff cap for dispatch/abnormal-exit retries (30 minutes).
const BACKOFF_CAP: Duration = Duration::from_secs(30 * 60);
/// Short continuation retry delay for normal-exit-but-still-active (1s).
const CONTINUATION_DELAY: Duration = Duration::from_secs(1);
/// Static nudge fed to a turn-capable runner when the issue is still active at a
/// turn boundary: continue the same live session for another turn.
const TURN_CONTINUE_PROMPT: &str = "Continue working on this issue. Re-read the issue file; if the work is complete, update the issue state accordingly, otherwise keep going.";

struct ApplyOutcome {
    tracker_applied: bool,
    runner_applied: bool,
}

fn warn_restart_required(field: &str) {
    logging::ev(
        "-",
        "agent_config_reload",
        &format!("agent.yaml field `{field}` changed; restart required"),
    );
}

/// Compose the spawned runner's prompt: the assembled system context first,
/// then the rendered `WORKFLOW.md` prompt, in that order.
///
/// This is the prompt → [`SpawnParams`] composition point. The system context
/// is prepended *outside* the `WORKFLOW.md` minijinja render and outside
/// `WORKFLOW.md` itself, so `PromptRenderer` output stays byte-for-byte
/// unchanged. An empty/absent [`SystemContext`] returns the rendered prompt
/// verbatim — no stray leading block.
fn compose_runner_prompt(system_context: &SystemContext, rendered_prompt: String) -> String {
    if system_context.is_empty() {
        return rendered_prompt;
    }
    let mut out = String::with_capacity(system_context.text.len() + rendered_prompt.len() + 1);
    out.push_str(&system_context.text);
    if !system_context.text.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&rendered_prompt);
    out
}

fn revert_runner_fields(new_eff: &mut EffectiveLoopConfig, current: &EffectiveLoopConfig) {
    new_eff.runner_kind.clone_from(&current.runner_kind);
    new_eff.runner_command.clone_from(&current.runner_command);
    new_eff.model.clone_from(&current.model);
    new_eff.provider.clone_from(&current.provider);
    new_eff.thinking.clone_from(&current.thinking);
    new_eff.max_run_timeout_ms = current.max_run_timeout_ms;
    new_eff.stall_timeout_ms = current.stall_timeout_ms;
    new_eff.max_turns = current.max_turns;
}

#[derive(Default)]
pub struct OrchestratorExtension {
    /// Shared late-bound store cell behind the registered `RunQuery` service.
    /// `register()` creates the wrapper from this cell; `start()` fills it once
    /// the SQLite store is opened.
    store_cell: Arc<std::sync::OnceLock<Arc<Store>>>,
}

/// Startup banner for the dashboard URL.
///
/// With an explicit fixed port we announce the URL directly. With the default
/// OS-assigned port (`0`) the configured value is meaningless, so we report the
/// *actual* bound port from the host when known, and otherwise point the
/// operator at the unified `dar dash` aggregator.
fn dashboard_banner(
    bind: std::net::IpAddr,
    port: u16,
    bound: Option<std::net::SocketAddr>,
) -> String {
    if port != 0 {
        return format!("dar running; dashboard on http://{bind}:{port}/");
    }
    match bound {
        Some(addr) => format!(
            "dar running; dashboard on http://{}:{}/ (run `dar dash` for the fleet view)",
            if bind.is_unspecified() {
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
            } else {
                bind
            },
            addr.port()
        ),
        None => "dar running; run `dar dash` for the dashboard".to_string(),
    }
}

impl Extension for OrchestratorExtension {
    fn id(&self) -> &'static str {
        "orchestrator"
    }

    fn register<'a>(
        &'a self,
        ctx: &'a mut host_api::RegisterCtx,
    ) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            ctx.bus
                .register_retained(RUN_SNAPSHOT_TOPIC, RunSnapshot::empty())?;
            ctx.bus
                .register_broadcast::<orchestrator_api::ControlMsg>(CONTROL_TOPIC, 64)?;
            ctx.bus
                .register_broadcast::<RunRequested>(RUN_REQUESTED_TOPIC, 64)?;
            ctx.bus
                .register_broadcast::<DispatchRequested>(DISPATCH_REQUESTED_TOPIC, 64)?;
            let run_query: Arc<dyn orchestrator_api::RunQuery> = Arc::new(
                crate::run_query::RunQueryWrapper::new(Arc::clone(&self.store_cell)),
            );
            ctx.services
                .service::<dyn orchestrator_api::RunQuery>("orchestrator", run_query)?;
            // Agent-facing `reload_secrets` tool. Registered here (register
            // pass) so it is reachable in every process that builds the tool
            // registry — including the host `__mcp-bridge` subprocess the
            // runner talks to. Resolved leniently: a stripped composition
            // without the registry still boots the orchestrator.
            if let Ok(registry) = ctx
                .services
                .get_named::<dyn tool_registry::ToolRegistryHandle>(
                    tool_registry::TOOL_REGISTRY_SERVICE,
                )
            {
                crate::reload_secrets::register_into(
                    registry.as_ref(),
                    ctx.paths.root().to_path_buf(),
                )?;
            }
            Ok(())
        })
    }

    fn start<'a>(&'a self, ctx: host_api::StartCtx) -> host_api::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let root = ctx.paths.root().to_path_buf();
            let workflow_root = ctx.paths.workflow_root().to_path_buf();
            let paths = if workflow_root == root {
                AgentPaths::new(root)
            } else {
                let key = workflow_key(&workflow_root.join("WORKFLOW.md"));
                let state_dir = root.join("workflows").join(key);
                AgentPaths::with_workflow(root, workflow_root, state_dir)
            };
            std::fs::create_dir_all(paths.logs_dir())
                .with_context(|| format!("creating logs dir {}", paths.logs_dir().display()))?;
            let log_guard = logging::init(&paths.log_file())?;
            logging::set_event_bus(ctx.host.bus.clone());

            dotenv::load_agent_env(&paths.root)?;
            let agent_cfg = config::load(&paths.root)?;
            agent_cfg.validate().context("invalid agent.yaml")?;

            // Read the agent's system-file identity context from the retained
            // topic published by the `system-context` substrate extension, which
            // starts before the orchestrator. Absent topic / empty assembly
            // leaves the runner prompt byte-for-byte unchanged.
            let system_context = ctx
                .host
                .bus
                .read_retained::<SystemContext>(SYSTEM_CONTEXT_TOPIC)
                .unwrap_or_default();

            let store = Arc::new(
                Store::open(&paths.store_db()).context("opening SQLite persistence store")?,
            );
            // Bind the late-bound store cell so the registered `RunQuery`
            // service (dashboard run-detail drawer) can read persisted runs.
            let _ = self.store_cell.set(Arc::clone(&store));
            cleanup_stale_runs(&store);

            // Passive agent: no WORKFLOW.md for this workflow → no loop.
            // Boot on runner + foreground + extensions alone; skip the tracker
            // build, runner resolve and the tick loop entirely.
            if !paths.workflow_md().exists() {
                let dashboard = dashboard_banner(
                    agent_cfg.dashboard.bind,
                    agent_cfg.dashboard.port,
                    ctx.host.http_addr(),
                );
                let message = format!("Orchestration loop disabled; {dashboard}");
                tracing::info!(issue = %"-", event = %"startup", "{message}");
                ctx.host
                    .bus
                    .publish(
                        host_api::STARTUP_BANNER_TOPIC,
                        Some(host_api::LogEvent {
                            time: logging::now_stamp(),
                            level: "INFO".to_string(),
                            target: "issue=- event=startup".to_string(),
                            message,
                        }),
                    )
                    .context("publishing passive startup banner")?;
                ctx.host
                    .bus
                    .publish(
                        RUN_SNAPSHOT_TOPIC,
                        passive_snapshot(
                            &agent_cfg,
                            paths.root.display().to_string(),
                            paths.workflow_label(),
                        ),
                    )
                    .context("publishing passive run snapshot")?;
                // No loop task to own the writer guard; keep the process-wide log
                // writer alive for the agent's lifetime (TUI/scheduler/etc. log
                // through it). Dropping it here would tear down logging at boot.
                std::mem::forget(log_guard);
                return Ok(());
            }
            let hitl = hitl::BurstHitlNotifier::from_config(&agent_cfg.hitl.notifier)?;
            let prompt = PromptRenderer::load(&paths.workflow_md())?;
            prompt
                .snapshot()
                .frontmatter
                .validate_loop()
                .context("incomplete WORKFLOW.md loop config")?;
            let effective_cfg =
                EffectiveLoopConfig::resolve(&agent_cfg, &prompt.snapshot().frontmatter);
            thinking::validate_thinking_for_runner(
                runner_service_id(&effective_cfg.runner_kind),
                effective_cfg.thinking.as_deref(),
            )
            .context("invalid thinking/effort level")?;

            // Tracker dimensions come entirely from the resolved (frontmatter)
            // loop config.
            let services = ctx.host.services.clone();
            let env_reload_consumers = services.get_named::<host_api::EnvReloadConsumers>(
                host_api::ENV_RELOAD_CONSUMERS_SERVICE,
            )?;
            let tracker =
                tracker::build_configured(&services, &effective_cfg, paths.workflow_root.clone())?;
            let runner_id = runner_service_id(&effective_cfg.runner_kind);
            let runner = services.get_named::<dyn cap_runner::Runner>(runner_id)?;

            let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
            let history_seed = store
                .load_recent_runs(state::HistoryRing::CAP)
                .unwrap_or_default();
            let agent_info = AgentInfo {
                id: agent_cfg.id.clone(),
                folder: paths.root.display().to_string(),
                tracker: effective_cfg.tracker_kind.clone(),
                runner: effective_cfg.runner_kind.clone(),
                workflow: paths.workflow_label(),
            };
            let app_state = AppState::new(
                agent_info,
                control_tx.clone(),
                Arc::clone(&store),
                history_seed,
            );

            // Let the agent-facing `reload_secrets` tool reach this live
            // orchestrator: it publishes `ControlMsg::ReloadSecrets` on this bus
            // so the tracker token swap goes through the single writer.
            crate::reload_secrets::set_control_bus(Arc::clone(&ctx.host.bus));

            let mut api_control_rx = ctx
                .host
                .bus
                .subscribe::<orchestrator_api::ControlMsg>(CONTROL_TOPIC)?;
            let mut run_requested_rx = ctx
                .host
                .bus
                .subscribe::<RunRequested>(RUN_REQUESTED_TOPIC)?;
            let mut dispatch_requested_rx = ctx
                .host
                .bus
                .subscribe::<DispatchRequested>(DISPATCH_REQUESTED_TOPIC)?;
            let bridge_tx = control_tx.clone();
            tokio::spawn(async move {
                while let Ok(msg) = api_control_rx.recv().await {
                    bridge_control_msg(&bridge_tx, msg).await;
                }
            });
            let run_request_tx = control_tx.clone();
            tokio::spawn(async move {
                while let Ok(msg) = run_requested_rx.recv().await {
                    bridge_request_msg(&run_request_tx, msg.identifier);
                }
            });
            let dispatch_request_tx = control_tx.clone();
            tokio::spawn(async move {
                while let Ok(msg) = dispatch_requested_rx.recv().await {
                    bridge_request_msg(&dispatch_request_tx, msg.identifier);
                }
            });

            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let mut host_shutdown = ctx.shutdown.clone();
            tokio::spawn(async move {
                host_shutdown.cancelled().await;
                let _ = shutdown_tx.send(true);
            });

            let bind = effective_cfg.dashboard_bind;
            let port = effective_cfg.dashboard_port;
            let orchestrator = Orchestrator::with_hitl_notifier(
                agent_cfg,
                paths,
                Arc::clone(&tracker),
                runner,
                services,
                prompt,
                effective_cfg,
                app_state,
                control_rx,
                hitl,
            )
            .with_env_reload_consumers(env_reload_consumers)
            .with_snapshot_bus(ctx.host.bus.clone())
            .with_system_context(system_context)
            .with_host_http_addr(ctx.host.http_addr())
            .with_startup_banner(dashboard_banner(bind, port, ctx.host.http_addr()));
            tokio::spawn(async move {
                let _guard = log_guard;
                if let Err(e) = orchestrator.run(shutdown_rx).await {
                    tracing::error!("orchestrator exited: {e:#}");
                }
            });
            Ok(())
        })
    }
}

fn cleanup_stale_runs(store: &Store) {
    match store.open_run_pids() {
        Ok(pids) if !pids.is_empty() => {
            for &pid in &pids {
                runner::term_then_kill(pid, std::time::Duration::from_secs(5));
            }
            runner::wait_for_pids_dead(&pids, std::time::Duration::from_secs(8));
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("loading stale run PIDs failed: {e:#}"),
    }
    if let Err(e) = store.mark_crashed_runs() {
        tracing::warn!("mark_crashed_runs failed: {e:#}");
    }
}

fn passive_snapshot(
    agent_cfg: &AgentConfig,
    folder: String,
    workflow: Option<String>,
) -> RunSnapshot {
    RunSnapshot {
        agent: orchestrator_api::AgentInfo {
            id: agent_cfg.id.clone(),
            folder,
            tracker: String::new(),
            runner: runner_service_id(&agent_cfg.runner.use_).to_string(),
            model: agent_cfg.runner.model.clone(),
            provider: agent_cfg.runner.provider.clone(),
            thinking: agent_cfg.runner.thinking.clone(),
            workflow,
        },
        version: 1,
        ..RunSnapshot::empty()
    }
}

fn bridge_request_msg(tx: &tokio::sync::mpsc::UnboundedSender<ControlMsg>, identifier: String) {
    let (reply, _rx) = tokio::sync::oneshot::channel();
    let _ = tx.send(ControlMsg::Claim { identifier, reply });
}

async fn bridge_control_msg(
    tx: &tokio::sync::mpsc::UnboundedSender<ControlMsg>,
    msg: orchestrator_api::ControlMsg,
) {
    match msg {
        orchestrator_api::ControlMsg::Stop => {
            let _ = tx.send(ControlMsg::Stop);
        }
        orchestrator_api::ControlMsg::Pause => {
            let _ = tx.send(ControlMsg::Pause);
        }
        orchestrator_api::ControlMsg::Resume => {
            let _ = tx.send(ControlMsg::Resume);
        }
        orchestrator_api::ControlMsg::Tick { reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx.send(ControlMsg::Tick { reply: local_tx }).is_err() {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
        orchestrator_api::ControlMsg::Claim { identifier, reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(ControlMsg::Claim {
                    identifier,
                    reply: local_tx,
                })
                .is_err()
            {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
        orchestrator_api::ControlMsg::Release { run_id, reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(ControlMsg::Release {
                    run_id,
                    reply: local_tx,
                })
                .is_err()
            {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
        orchestrator_api::ControlMsg::Interrupt { run_id, reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(ControlMsg::Interrupt {
                    run_id,
                    reply: local_tx,
                })
                .is_err()
            {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
        orchestrator_api::ControlMsg::Kill { run_id, reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(ControlMsg::Kill {
                    run_id,
                    reply: local_tx,
                })
                .is_err()
            {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
        orchestrator_api::ControlMsg::ReloadSecrets { reply } => {
            let (local_tx, local_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(ControlMsg::ReloadSecrets { reply: local_tx })
                .is_err()
            {
                orchestrator_api::send_reply(
                    &reply,
                    orchestrator_api::ControlReply::err("orchestrator unavailable"),
                );
                return;
            }
            forward_reply(reply, local_rx).await;
        }
    }
}

async fn forward_reply(
    reply: orchestrator_api::ControlReplyTx,
    rx: tokio::sync::oneshot::Receiver<ControlReply>,
) {
    match rx.await {
        Ok(value) => orchestrator_api::send_reply(
            &reply,
            orchestrator_api::ControlReply {
                ok: value.ok,
                message: value.message,
            },
        ),
        Err(_) => orchestrator_api::send_reply(
            &reply,
            orchestrator_api::ControlReply::err("orchestrator unavailable"),
        ),
    }
}

/// One occupied run slot.
struct RunSlot {
    identifier: String,
    issue: Issue,
    workspace: String,
    handle: Option<RunnerHandle>,
    attempt: u32,
    /// Turn boundaries already consumed for this run (turn-capable runners). The
    /// orchestrator stops asking the runner to continue once this reaches
    /// `max_turns`; one run row spans all turns.
    turns_used: u32,
    /// SQLite run_id for this dispatch attempt. Used for finish_run / event writes.
    run_id: String,
    started_at: DateTime<Utc>,
    /// SQLite claim_id from `insert_claim` at dispatch; released at finish.
    claim_id: Option<i64>,
    last_event_at: Arc<Mutex<DateTime<Utc>>>,
}

/// One pending retry. `continuation` retries do NOT count against `max_retries`.
struct Retry {
    identifier: String,
    attempt: u32,
    due_at: DateTime<Utc>,
    last_error: String,
    continuation: bool,
}

pub struct Orchestrator {
    /// Agent definition used as the fallback when WORKFLOW.md frontmatter omits
    /// a field. Live-safe fields are refreshed from agent.yaml on mtime change.
    agent_cfg: AgentConfig,
    agent_config_reloader: AgentConfigReloader,
    env_reloader: dotenv::EnvReloader,
    env_reload_consumers: Option<Arc<host_api::EnvReloadConsumers>>,
    paths: AgentPaths,
    tracker: Arc<dyn crate::tracker::Tracker>,
    tracker_auth_failed: bool,
    runner: Arc<dyn cap_runner::Runner>,
    runner_services: host_api::ServiceRegistry,
    prompt: PromptRenderer,
    /// Assembled cross-surface identity context (`AGENTS.md` + `system_files`).
    /// Prepended to the rendered `WORKFLOW.md` prompt at spawn time, *outside*
    /// the minijinja render. Empty by default so absent system files leave the
    /// runner prompt byte-for-byte identical to today.
    system_context: SystemContext,
    /// Effective loop config derived from agent_cfg + WORKFLOW.md frontmatter.
    /// Re-derived on every successful WORKFLOW.md reload.
    effective_cfg: EffectiveLoopConfig,
    state: AppState,
    control_rx: UnboundedReceiver<ControlMsg>,
    hitl: Arc<dyn HitlNotify>,

    // In-memory run registry.
    slots: Vec<RunSlot>,
    claims: HashSet<String>,
    retries: Vec<Retry>,
    snapshot_bus: Option<Arc<host_api::EventBus>>,
    /// One-shot startup banner, emitted after the first tick completes.
    startup_banner: Option<String>,
    /// Actual listener address, passed to bridge children so ephemeral ports
    /// target this exact live host rather than the configured port `0`.
    host_http_addr: Option<std::net::SocketAddr>,
}

impl Orchestrator {
    #[cfg(test)]
    pub fn new(
        agent_cfg: AgentConfig,
        paths: AgentPaths,
        tracker: Arc<dyn crate::tracker::Tracker>,
        prompt: PromptRenderer,
        effective_cfg: EffectiveLoopConfig,
        state: AppState,
        control_rx: UnboundedReceiver<ControlMsg>,
    ) -> Self {
        Self::with_hitl_notifier(
            agent_cfg,
            paths,
            tracker,
            default_runner(),
            default_runner_services(),
            prompt,
            effective_cfg,
            state,
            control_rx,
            Arc::new(crate::hitl::NoopHitlNotifier),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_hitl_notifier(
        agent_cfg: AgentConfig,
        paths: AgentPaths,
        tracker: Arc<dyn crate::tracker::Tracker>,
        runner: Arc<dyn cap_runner::Runner>,
        runner_services: host_api::ServiceRegistry,
        prompt: PromptRenderer,
        effective_cfg: EffectiveLoopConfig,
        state: AppState,
        control_rx: UnboundedReceiver<ControlMsg>,
        hitl: Arc<dyn HitlNotify>,
    ) -> Self {
        Self {
            agent_cfg,
            agent_config_reloader: AgentConfigReloader::new(&paths.root),
            env_reloader: dotenv::EnvReloader::new(&paths.root),
            env_reload_consumers: None,
            paths,
            tracker,
            tracker_auth_failed: false,
            runner,
            runner_services,
            prompt,
            system_context: SystemContext::default(),
            effective_cfg,
            state,
            control_rx,
            hitl,
            slots: Vec::new(),
            claims: HashSet::new(),
            retries: Vec::new(),
            snapshot_bus: None,
            startup_banner: None,
            host_http_addr: None,
        }
    }

    pub fn with_snapshot_bus(mut self, bus: Arc<host_api::EventBus>) -> Self {
        self.snapshot_bus = Some(bus);
        self
    }

    pub fn with_host_http_addr(mut self, addr: Option<std::net::SocketAddr>) -> Self {
        self.host_http_addr = addr;
        self
    }

    pub fn with_env_reload_consumers(
        mut self,
        consumers: Arc<host_api::EnvReloadConsumers>,
    ) -> Self {
        self.env_reload_consumers = Some(consumers);
        self
    }

    /// Retain the assembled system context. Its `text` is prepended to the
    /// rendered `WORKFLOW.md` prompt at the `SpawnParams` composition point —
    /// never inside `PromptRenderer` — preserving `WORKFLOW.md` as the runner
    /// loop only and system files as separate cross-surface identity.
    pub fn with_system_context(mut self, mut system_context: SystemContext) -> Self {
        if !system_context.is_empty() {
            system_context.text = extension_sdk::environment::append_to_identity(
                &system_context.text,
                "orchestrator",
            );
        }
        self.system_context = system_context;
        self
    }

    /// Set the one-shot startup banner. It is emitted only after the first
    /// tick completes — i.e. once the loop is demonstrably running — not at
    /// spawn time, and is delivered via the retained
    /// `host_api::STARTUP_BANNER_TOPIC` (not the broadcast log topic) so a
    /// foreground that subscribes after `start()` returned still observes it.
    pub fn with_startup_banner(mut self, message: String) -> Self {
        self.startup_banner = Some(message);
        self
    }

    /// Main loop. Returns when `shutdown` flips true; kills any active children
    /// first.
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        loop {
            // One full tick of the loop.
            self.tick().await;
            self.emit_startup_banner();
            let poll = self.next_poll_delay();

            // Inter-tick sleep, but stay responsive to control + shutdown.
            let mut pending: Option<ControlMsg> = None;
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = shutdown.changed() => {}
                msg = self.control_rx.recv() => {
                    pending = msg;
                }
            }

            if let Some(msg) = pending {
                self.handle_control(msg).await;
            }

            if *shutdown.borrow() {
                break;
            }
        }

        logging::ev(
            "-",
            "shutdown",
            "orchestrator stopping; killing active runs",
        );
        self.kill_all(KillReason::OperatorStop).await;
        self.hitl.stop();
        Ok(())
    }

    /// Emit the one-shot startup banner after the first tick has completed,
    /// so it only announces a loop that is actually running (the host already
    /// bound the dashboard's HTTP listener before any extension started).
    /// Published on the retained banner topic, which replays to a foreground
    /// that subscribes later; the broadcast log topic would drop it.
    fn emit_startup_banner(&mut self) {
        let Some(message) = self.startup_banner.take() else {
            return;
        };
        tracing::info!(issue = %"-", event = %"startup", "{message}");
        if let Some(bus) = &self.snapshot_bus {
            let _ = bus.publish(
                host_api::STARTUP_BANNER_TOPIC,
                Some(host_api::LogEvent {
                    time: logging::now_stamp(),
                    level: "INFO".to_string(),
                    target: "issue=- event=startup".to_string(),
                    message,
                }),
            );
        }
    }

    /// PRD steps 1-9 for one tick, prefixed with a WORKFLOW.md reload check.
    async fn tick(&mut self) {
        self.maybe_reload_agent_env();
        // Step 1: heartbeat / lastTickAt for currently-live runs.
        self.heartbeat_active_runs();

        // Step 2: detect stalled/released runs before observing child exits.
        self.reconcile().await;

        // Step 2b: drive turn boundaries for turn-capable runs (symphony loop):
        // at each boundary the issue tracker decides continue-same-session vs
        // finish. Runs reconcile() removed or whose child already exited are
        // skipped so collect_finished can classify them.
        self.poll_turns();

        // Step 3: observe child completions.
        self.collect_finished().await;

        // Step 4: load agent.yaml and WORKFLOW.md.
        self.maybe_reload_agent_config();
        self.maybe_reload_workflow();

        // Poll candidates once per tick (after maybe_reload so config changes
        // apply to the filter immediately).
        let candidates = match self.tracker.poll_candidates() {
            Ok(v) => {
                if self.tracker_auth_failed {
                    self.tracker_auth_failed = false;
                    logging::ev(
                        "-",
                        "tracker_auth_recovered",
                        "Linear tracker authentication recovered",
                    );
                }
                v
            }
            Err(e) => {
                let error = format!("{e:#}");
                if !self.tracker_auth_failed && error.contains("Linear API returned HTTP 401") {
                    self.tracker_auth_failed = true;
                    tracing::warn!(issue = %"-", event = %"tracker_auth_failed", "Linear tracker authentication failed; polling will retry");
                }
                logging::ev("-", "poll_error", &error);
                Vec::new()
            }
        };

        // Steps 5-9: release/skip/backoff, respect concurrency, dispatch unless paused.
        if !self.state.paused.load(Ordering::SeqCst) {
            self.dispatch(&candidates).await;
        }

        // Refresh dashboard snapshots last so they reflect post-tick reality.
        self.publish_snapshots(&candidates).await;
    }

    fn maybe_reload_agent_env(&mut self) {
        match self.env_reloader.maybe_reload() {
            Ok(Some(report)) => {
                let changed = self.tracker.reload_secrets();
                let consumers = self
                    .env_reload_consumers
                    .as_ref()
                    .map(|consumers| consumers.reload_all())
                    .unwrap_or_default();
                logging::ev("-", "env_reload", &format!("agent environment reloaded ({} refreshed, {} removed, {} external); tracker token {}; {} opted-in consumers refreshed", report.reloaded.len(), report.removed.len(), report.skipped_external.len(), if changed { "updated" } else { "unchanged" }, consumers));
            }
            Ok(None) => {}
            Err(_) => logging::ev(
                "-",
                "env_reload",
                "agent environment reload rejected; last known-good state retained",
            ),
        }
    }

    fn next_poll_delay(&self) -> Duration {
        let base = self.effective_cfg.poll_interval_ms;
        let jitter = self.effective_cfg.poll_jitter_ms;
        if jitter == 0 {
            return Duration::from_millis(base);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        let span = jitter.saturating_mul(2).saturating_add(1);
        let offset = (now % span) as i128 - jitter as i128;
        Duration::from_millis(base.saturating_add_signed(offset as i64))
    }

    /// Re-read WORKFLOW.md if its mtime changed. On a successful reload:
    /// - Re-derive `effective_cfg` from the new frontmatter.
    /// - Rebuild the tracker if active/terminal states changed.
    ///
    /// When tracker state lists change but the tracker rebuild fails, the
    /// effective_cfg state fields are kept at their current values so the
    /// tracker's internal filter and effective_cfg.active/terminal_states
    /// stay in sync.
    ///
    /// On parse error: `maybe_reload` handles allow_stale internally; log only.
    fn maybe_reload_workflow(&mut self) {
        match self.prompt.maybe_reload() {
            Ok(false) => {}
            Ok(true) => {
                let new_eff = EffectiveLoopConfig::resolve(
                    &self.agent_cfg,
                    &self.prompt.snapshot().frontmatter,
                );
                self.apply_effective_config(new_eff, "workflow_reload");
            }
            Err(e) => {
                logging::ev(
                    "-",
                    "workflow_reload",
                    &format!("WORKFLOW.md reload error: {e:#}"),
                );
            }
        }
    }

    fn maybe_reload_agent_config(&mut self) {
        let Some(mut new_cfg) = (match self.agent_config_reloader.maybe_reload() {
            Ok(cfg) => cfg,
            Err(e) => {
                logging::ev(
                    "-",
                    "agent_config_reload",
                    &format!("agent.yaml reload error: {e:#}"),
                );
                None
            }
        }) else {
            return;
        };

        self.warn_and_freeze_boot_only_fields(&mut new_cfg);
        let old_cfg = self.agent_cfg.clone();
        self.agent_cfg = new_cfg;
        let new_eff =
            EffectiveLoopConfig::resolve(&self.agent_cfg, &self.prompt.snapshot().frontmatter);
        let outcome = self.apply_effective_config(new_eff, "agent_config_reload");

        if !outcome.runner_applied {
            self.agent_cfg.runner = old_cfg.runner;
        }
    }

    fn warn_and_freeze_boot_only_fields(&self, new_cfg: &mut AgentConfig) {
        if new_cfg.id != self.agent_cfg.id {
            warn_restart_required("id");
            new_cfg.id.clone_from(&self.agent_cfg.id);
        }
        if new_cfg.name != self.agent_cfg.name {
            warn_restart_required("name");
            new_cfg.name.clone_from(&self.agent_cfg.name);
        }
        if new_cfg.foreground != self.agent_cfg.foreground {
            warn_restart_required("foreground");
            new_cfg.foreground.clone_from(&self.agent_cfg.foreground);
        }
        if new_cfg.extensions != self.agent_cfg.extensions {
            warn_restart_required("extensions.*");
            new_cfg.extensions.clone_from(&self.agent_cfg.extensions);
        }
        if new_cfg.hitl.notifier != self.agent_cfg.hitl.notifier {
            warn_restart_required("hitl.notifier");
            new_cfg
                .hitl
                .notifier
                .clone_from(&self.agent_cfg.hitl.notifier);
        }
        if new_cfg.dashboard.bind != self.agent_cfg.dashboard.bind {
            warn_restart_required("dashboard.bind");
            new_cfg.dashboard.bind = self.agent_cfg.dashboard.bind;
        }
        if new_cfg.dashboard.port != self.agent_cfg.dashboard.port {
            warn_restart_required("dashboard.port");
            new_cfg.dashboard.port = self.agent_cfg.dashboard.port;
        }
        if new_cfg.dashboard.webhook_secret != self.agent_cfg.dashboard.webhook_secret {
            warn_restart_required("dashboard.webhook_secret");
            new_cfg
                .dashboard
                .webhook_secret
                .clone_from(&self.agent_cfg.dashboard.webhook_secret);
        }
    }

    fn apply_effective_config(
        &mut self,
        mut new_eff: EffectiveLoopConfig,
        event: &str,
    ) -> ApplyOutcome {
        let mut outcome = ApplyOutcome {
            tracker_applied: true,
            runner_applied: true,
        };

        // Rebuild the tracker when state lists change so poll_candidates uses
        // the new filters immediately. On rebuild failure, revert all tracker
        // fields so the tracker instance and effective_cfg stay in sync.
        let tracker_changed = new_eff.active_states != self.effective_cfg.active_states
            || new_eff.terminal_states != self.effective_cfg.terminal_states
            || new_eff.needs_human != self.effective_cfg.needs_human
            || new_eff.tracker_kind != self.effective_cfg.tracker_kind
            || new_eff.tracker_projects != self.effective_cfg.tracker_projects
            || new_eff.tracker_config_path != self.effective_cfg.tracker_config_path
            || new_eff.tracker_workspace != self.effective_cfg.tracker_workspace
            || new_eff.tracker_endpoint != self.effective_cfg.tracker_endpoint
            || new_eff.tracker_team != self.effective_cfg.tracker_team
            || new_eff.tracker_assignee != self.effective_cfg.tracker_assignee
            || new_eff.tracker_delegate != self.effective_cfg.tracker_delegate
            || new_eff.tracker_mention != self.effective_cfg.tracker_mention
            || new_eff.tracker_labels != self.effective_cfg.tracker_labels;

        if tracker_changed {
            // Tracker dimensions are resolved entirely from the (frontmatter)
            // loop config; rebuild from the new resolved config.
            match tracker::build_configured(
                &self.runner_services,
                &new_eff,
                self.paths.workflow_root.clone(),
            ) {
                Ok(t) => {
                    self.tracker = t;
                    logging::ev(
                        "-",
                        event,
                        &format!(
                            "tracker rebuilt: kind={} active={:?} terminal={:?}",
                            new_eff.tracker_kind, new_eff.active_states, new_eff.terminal_states
                        ),
                    );
                }
                Err(e) => {
                    outcome.tracker_applied = false;
                    new_eff.active_states = self.effective_cfg.active_states.clone();
                    new_eff.terminal_states = self.effective_cfg.terminal_states.clone();
                    new_eff.needs_human = self.effective_cfg.needs_human.clone();
                    new_eff.tracker_kind = self.effective_cfg.tracker_kind.clone();
                    new_eff.tracker_projects = self.effective_cfg.tracker_projects.clone();
                    new_eff.tracker_config_path = self.effective_cfg.tracker_config_path.clone();
                    new_eff.tracker_workspace = self.effective_cfg.tracker_workspace.clone();
                    new_eff.tracker_endpoint = self.effective_cfg.tracker_endpoint.clone();
                    new_eff.tracker_team = self.effective_cfg.tracker_team.clone();
                    new_eff.tracker_assignee = self.effective_cfg.tracker_assignee.clone();
                    new_eff.tracker_delegate = self.effective_cfg.tracker_delegate.clone();
                    new_eff.tracker_mention = self.effective_cfg.tracker_mention.clone();
                    new_eff.tracker_labels = self.effective_cfg.tracker_labels.clone();
                    logging::ev(
                        "-",
                        event,
                        &format!("tracker rebuild failed (tracker config unchanged): {e:#}"),
                    );
                }
            }
        }

        let runner_changed = new_eff.runner_kind != self.effective_cfg.runner_kind;
        if runner_changed {
            let runner_id = runner_service_id(&new_eff.runner_kind);
            match self
                .runner_services
                .get_named::<dyn cap_runner::Runner>(runner_id)
            {
                Ok(runner) => {
                    self.runner = runner;
                    logging::ev("-", event, &format!("runner resolved: kind={runner_id}"));
                }
                Err(e) => {
                    outcome.runner_applied = false;
                    logging::ev(
                        "-",
                        event,
                        &format!("runner resolve failed (runner config unchanged): {e:#}"),
                    );
                }
            }
        }

        if let Err(e) = thinking::validate_thinking_for_runner(
            runner_service_id(&new_eff.runner_kind),
            new_eff.thinking.as_deref(),
        ) {
            outcome.runner_applied = false;
            if new_eff.runner_kind != self.effective_cfg.runner_kind {
                let prev_id = runner_service_id(&self.effective_cfg.runner_kind);
                if let Ok(runner) = self
                    .runner_services
                    .get_named::<dyn cap_runner::Runner>(prev_id)
                {
                    self.runner = runner;
                }
            }
            logging::ev(
                "-",
                event,
                &format!("runner/thinking unchanged (invalid combo on reload): {e:#}"),
            );
        }

        if !outcome.runner_applied {
            revert_runner_fields(&mut new_eff, &self.effective_cfg);
        }

        self.effective_cfg = new_eff;
        logging::ev(
            "-",
            event,
            &format!(
                "effective config updated: poll={}ms concurrent={} retries={}",
                self.effective_cfg.poll_interval_ms,
                self.effective_cfg.max_concurrent,
                self.effective_cfg.max_retries,
            ),
        );
        outcome
    }

    /// Step 2b. Drive turn boundaries for turn-capable, still-running slots.
    ///
    /// The tracker is the state machine: at each boundary re-read the issue and
    /// either continue the SAME live session (next turn, same run row) or finish
    /// it gracefully. No protocol signal decides "run done" — `Finish` lets the
    /// child exit normally and `collect_finished` classifies it.
    ///
    /// Decision rules per boundary:
    ///   issue left active (terminal or any non-active)  -> Finish
    ///   active && turns_used <  max_turns               -> Continue (turns_used++)
    ///   active && turns_used >= max_turns               -> Finish (backstop;
    ///       normal-exit-still-active then hits the existing continuation path)
    ///
    /// Slots whose handle is finished are skipped so `collect_finished` can
    /// classify the clean exit (same rule `reconcile` follows).
    fn poll_turns(&mut self) {
        let active = self.effective_cfg.active_states.clone();
        let max_turns = self.effective_cfg.max_turns;

        for idx in 0..self.slots.len() {
            let boundary = match self.slots[idx].handle.as_mut() {
                Some(h) if h.supports_turns() && !h.is_finished() => h.try_recv_turn_ended(),
                _ => false,
            };
            if !boundary {
                continue;
            }

            let identifier = self.slots[idx].identifier.clone();
            // Re-read the issue: active state decides continue vs finish. A
            // tracker error is not evidence that the issue left active, so keep
            // the live session intact and retry the read at the next boundary.
            let state_now = match self.tracker.fetch_one(&identifier) {
                Ok(issue) => issue.map(|i| i.state),
                Err(e) => {
                    logging::ev(
                        &identifier,
                        "turn",
                        &format!("fetch_one error: {e:#}; keeping run"),
                    );
                    if let Some(h) = self.slots[idx].handle.as_ref() {
                        h.send_turn_decision(TurnDecision::Continue {
                            prompt: TURN_CONTINUE_PROMPT.to_string(),
                        });
                    }
                    continue;
                }
            };
            let still_active = state_now.as_ref().is_some_and(|st| active.contains(st));

            let decision = if !still_active {
                logging::ev(&identifier, "turn", "issue left active; finishing run");
                TurnDecision::Finish
            } else if self.slots[idx].turns_used < max_turns {
                // Counts boundaries observed, not turns executed: a runner may
                // swallow a Continue whose boundary went stale (codex), so the
                // cap can only under-run, never over-run.
                self.slots[idx].turns_used += 1;
                logging::ev(
                    &identifier,
                    "turn",
                    &format!(
                        "still active; continuing same session (turn {}/{max_turns})",
                        self.slots[idx].turns_used
                    ),
                );
                TurnDecision::Continue {
                    prompt: TURN_CONTINUE_PROMPT.to_string(),
                }
            } else {
                logging::ev(
                    &identifier,
                    "turn",
                    &format!("max_turns reached ({max_turns}); finishing run"),
                );
                TurnDecision::Finish
            };

            if let Some(h) = self.slots[idx].handle.as_ref() {
                h.send_turn_decision(decision);
            }
        }
    }

    /// Step 2. Re-read each running issue's file; kill+cancel if it is missing,
    /// terminal, or in neither active nor terminal state.
    async fn reconcile(&mut self) {
        let active = &self.effective_cfg.active_states;
        let terminal = &self.effective_cfg.terminal_states;
        let needs_human = self.effective_cfg.needs_human.as_deref();

        let mut to_cancel: Vec<(usize, RunStatus, &'static str, KillReason)> = Vec::new();

        for (idx, slot) in self.slots.iter().enumerate() {
            match &slot.handle {
                None => continue,
                Some(h) if h.is_finished() => continue,
                Some(_) => {}
            }
            let last_event_at = slot
                .last_event_at
                .lock()
                .map(|t| *t)
                .unwrap_or(slot.started_at);
            let stale_for = Utc::now()
                .signed_duration_since(last_event_at)
                .to_std()
                .unwrap_or_default();
            if stale_for > Duration::from_millis(self.effective_cfg.stall_timeout_ms) {
                logging::ev(
                    &slot.identifier,
                    "stalled",
                    "no runner events before timeout; killing",
                );
                to_cancel.push((
                    idx,
                    RunStatus::Stalled,
                    "stalled no runner events",
                    KillReason::Timeout,
                ));
                continue;
            }
            match self.tracker.fetch_one(&slot.identifier) {
                Ok(Some(issue)) => {
                    let st = &issue.state;
                    if terminal.contains(st) {
                        logging::ev(&slot.identifier, "reconcile", "issue terminal; finishing");
                        to_cancel.push((
                            idx,
                            RunStatus::Terminal,
                            "terminal at reconcile",
                            KillReason::Reconcile,
                        ));
                    } else if needs_human == Some(st.as_str()) {
                        logging::ev(
                            &slot.identifier,
                            "reconcile",
                            &format!("issue state {st:?} is needs-human; releasing without retry"),
                        );
                        to_cancel.push((
                            idx,
                            RunStatus::NeedsHuman,
                            "needs-human at reconcile",
                            KillReason::Reconcile,
                        ));
                    } else if !active.contains(st) {
                        logging::ev(
                            &slot.identifier,
                            "reconcile",
                            &format!("issue state {st:?} neither active nor terminal; cancelling"),
                        );
                        to_cancel.push((
                            idx,
                            RunStatus::Released,
                            "non-active at reconcile",
                            KillReason::Reconcile,
                        ));
                    }
                }
                Ok(None) => {
                    logging::ev(
                        &slot.identifier,
                        "reconcile",
                        "issue file missing; cancelling",
                    );
                    to_cancel.push((
                        idx,
                        RunStatus::Orphaned,
                        "issue file missing",
                        KillReason::Reconcile,
                    ));
                }
                Err(e) => {
                    logging::ev(
                        &slot.identifier,
                        "reconcile",
                        &format!("fetch_one error: {e:#}; keeping run"),
                    );
                }
            }
        }

        to_cancel.sort_unstable_by_key(|(idx, _, _, _)| *idx);
        for (idx, status, note, kill_reason) in to_cancel.into_iter().rev() {
            let mut slot = self.slots.remove(idx);
            let pid = slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0);
            if let Some(handle) = slot.handle.take() {
                handle.request_kill(kill_reason);
            }
            if matches!(status, RunStatus::Stalled) {
                self.hitl.notify(HitlNotification::new(
                    "stall",
                    slot.identifier.clone(),
                    note,
                ));
                self.park_issue_for_safety(&slot.issue, note);
            }
            self.record_history(
                &slot.run_id,
                &slot.identifier,
                &slot.issue.id,
                &slot.issue,
                Path::new(&slot.workspace),
                status,
                pid,
                note,
                None,
                slot.claim_id,
            )
            .await;
            // Not retried: terminal = done, missing/non-active = cancelled.
        }
    }

    /// Steps 7/8. For each slot whose child has finished, classify the exit and
    /// either succeed, schedule a continuation/backoff retry, or fail.
    async fn collect_finished(&mut self) {
        let active = &self.effective_cfg.active_states.clone();
        let terminal = &self.effective_cfg.terminal_states.clone();
        let needs_human = self.effective_cfg.needs_human.clone();
        let max_retries = self.effective_cfg.max_retries;

        let mut finished: Vec<usize> = Vec::new();
        for (idx, slot) in self.slots.iter().enumerate() {
            if let Some(h) = &slot.handle {
                if h.is_finished() {
                    finished.push(idx);
                }
            }
        }

        finished.sort_unstable();
        for idx in finished.into_iter().rev() {
            let mut slot = self.slots.remove(idx);
            let pid = slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0);
            let claim_id = slot.claim_id;
            let handle = match slot.handle.take() {
                Some(h) => h,
                None => continue,
            };
            let exit = handle.wait().await;
            let id = slot.identifier.clone();
            let run_id = slot.run_id.clone();

            match exit {
                ExitKind::Normal => {
                    let state_now = self
                        .tracker
                        .fetch_one(&id)
                        .map(|issue| issue.map(|i| i.state));
                    match state_now {
                        Err(e) => {
                            logging::ev(
                                &id,
                                "continuation",
                                &format!("fetch_one error after exit 0: {e:#}; retry 1s"),
                            );
                            let ended_at = Utc::now();
                            if let Err(store_err) = self.state.store.finish_run(
                                &run_id,
                                &RunFinish {
                                    outcome: RunStatus::RetryQueued,
                                    exit_code: Some(0),
                                    finished_at: ended_at,
                                },
                            ) {
                                tracing::warn!(issue = %id, "finish_run SQLite write failed: {store_err:#}");
                            }
                            if let Some(cid) = claim_id {
                                let _ = self.state.store.release_claim(cid, ended_at);
                            }
                            self.claims.remove(&slot.issue.id);
                            self.retries.push(Retry {
                                identifier: id.clone(),
                                attempt: slot.attempt,
                                due_at: Utc::now()
                                    + chrono::Duration::from_std(CONTINUATION_DELAY).unwrap(),
                                last_error: format!("tracker read failed: {e:#}"),
                                continuation: true,
                            });
                        }
                        Ok(Some(ref st)) if terminal.contains(st) => {
                            logging::ev(&id, "succeeded", "terminal after normal exit");
                            self.record_history(
                                &run_id,
                                &id,
                                &slot.issue.id,
                                &slot.issue,
                                Path::new(&slot.workspace),
                                RunStatus::Terminal,
                                pid,
                                "terminal after normal exit",
                                Some(0),
                                claim_id,
                            )
                            .await;
                        }
                        Ok(Some(ref st)) if needs_human.as_deref() == Some(st.as_str()) => {
                            logging::ev(
                                &id,
                                "needs_human",
                                "needs-human state after normal exit; releasing without retry",
                            );
                            self.record_history(
                                &run_id,
                                &id,
                                &slot.issue.id,
                                &slot.issue,
                                Path::new(&slot.workspace),
                                RunStatus::NeedsHuman,
                                pid,
                                "needs-human after normal exit",
                                Some(0),
                                claim_id,
                            )
                            .await;
                        }
                        Ok(Some(ref st)) if active.contains(st) => {
                            logging::ev(&id, "continuation", "still active after exit 0; retry 1s");
                            self.record_history(
                                &run_id,
                                &id,
                                &slot.issue.id,
                                &slot.issue,
                                Path::new(&slot.workspace),
                                RunStatus::Succeeded,
                                pid,
                                // record_history stores "{:?} {note}"; the resulting payload
                                // must equal ACTIVE_CONTINUATION_EVENT for the park barrier.
                                ACTIVE_CONTINUATION_MARKER,
                                Some(0),
                                claim_id,
                            )
                            .await;
                            self.retries.push(Retry {
                                identifier: id.clone(),
                                attempt: slot.attempt,
                                due_at: Utc::now()
                                    + chrono::Duration::from_std(CONTINUATION_DELAY).unwrap(),
                                last_error: String::new(),
                                continuation: true,
                            });
                        }
                        Ok(_) => {
                            logging::ev(
                                &id,
                                "succeeded",
                                "non-active after normal exit; releasing",
                            );
                            self.record_history(
                                &run_id,
                                &id,
                                &slot.issue.id,
                                &slot.issue,
                                Path::new(&slot.workspace),
                                RunStatus::Succeeded,
                                pid,
                                "non-active after normal exit",
                                Some(0),
                                claim_id,
                            )
                            .await;
                        }
                    }
                }
                ExitKind::Interrupted { reason } => {
                    logging::ev(&id, "interrupted", &format!("reason={reason}"));
                    self.record_history(
                        &run_id,
                        &id,
                        &slot.issue.id,
                        &slot.issue,
                        Path::new(&slot.workspace),
                        RunStatus::Interrupted,
                        pid,
                        reason,
                        None,
                        claim_id,
                    )
                    .await;
                }
                ExitKind::Abnormal(exit_code) => {
                    let state_now = self.tracker.fetch_one(&id).ok().flatten().map(|i| i.state);
                    if matches!(
                        (state_now.as_deref(), needs_human.as_deref()),
                        (Some(st), Some(needs_human)) if st == needs_human
                    ) {
                        logging::ev(
                            &id,
                            "needs_human",
                            "needs-human after abnormal exit; releasing without retry",
                        );
                        self.record_history(
                            &run_id,
                            &id,
                            &slot.issue.id,
                            &slot.issue,
                            Path::new(&slot.workspace),
                            RunStatus::NeedsHuman,
                            pid,
                            "needs-human after abnormal exit",
                            exit_code,
                            claim_id,
                        )
                        .await;
                    } else if slot.attempt >= max_retries {
                        logging::ev(
                            &id,
                            "failed",
                            &format!(
                                "abnormal exit; retries exhausted ({}/{})",
                                slot.attempt, max_retries
                            ),
                        );
                        self.park_issue_for_safety(&slot.issue, "worker error; retries exhausted");
                        self.record_history(
                            &run_id,
                            &id,
                            &slot.issue.id,
                            &slot.issue,
                            Path::new(&slot.workspace),
                            RunStatus::Failed,
                            pid,
                            "abnormal exit; retries exhausted",
                            exit_code,
                            claim_id,
                        )
                        .await;
                    } else {
                        let next = slot.attempt + 1;
                        let delay = backoff(self.effective_cfg.retry_backoff_ms, next);
                        let due = Utc::now() + chrono::Duration::from_std(delay).unwrap();
                        logging::ev(
                            &id,
                            "retry_queued",
                            &format!(
                                "abnormal exit; attempt {next}/{max_retries} in {}ms",
                                delay.as_millis()
                            ),
                        );
                        // Close and release this attempt; a new run and claim are opened
                        // when the retry is dispatched.
                        let ended_at = Utc::now();
                        if let Err(e) = self.state.store.finish_run(
                            &run_id,
                            &RunFinish {
                                outcome: RunStatus::RetryQueued,
                                exit_code,
                                finished_at: ended_at,
                            },
                        ) {
                            tracing::warn!(issue = %id, "finish_run SQLite write failed: {e:#}");
                        }
                        if let Some(cid) = claim_id {
                            let _ = self.state.store.release_claim(cid, ended_at);
                        }
                        self.claims.remove(&slot.issue.id);
                        let _ = self.state.store.insert_event(&NewEvent {
                            run_id: Some(&run_id),
                            issue_identifier: &id,
                            kind: "lifecycle",
                            payload: &format!(
                                "retry_queued attempt {next}/{max_retries} in {}ms",
                                delay.as_millis()
                            ),
                            ts: Utc::now(),
                        });
                        self.retries.push(Retry {
                            identifier: id.clone(),
                            attempt: next,
                            due_at: due,
                            last_error: "abnormal exit".to_string(),
                            continuation: false,
                        });
                    }
                }
            }
        }
    }

    /// Steps 4-6. Sort and dispatch the pre-fetched candidate set into free slots.
    async fn dispatch(&mut self, candidates: &[Issue]) {
        let max = self.effective_cfg.max_concurrent;
        if self.slots.len() >= max {
            return;
        }

        let busy: HashSet<String> = self.slots.iter().map(|s| s.issue.id.clone()).collect();
        let busy_identifiers: HashSet<String> =
            self.slots.iter().map(|s| s.identifier.clone()).collect();

        let now = Utc::now();

        // First, dispatch due retries (continuation + backoff), oldest first.
        let mut due_idx: Vec<usize> = self
            .retries
            .iter()
            .enumerate()
            .filter(|(_, r)| r.due_at <= now && !busy_identifiers.contains(&r.identifier))
            .map(|(i, _)| i)
            .collect();
        due_idx.sort_unstable();

        let mut due_retries: Vec<Retry> = Vec::new();
        for idx in due_idx.into_iter().rev() {
            due_retries.push(self.retries.remove(idx));
        }
        due_retries.reverse();

        // Issues parked during THIS dispatch pass. The retry path's park inserts
        // a ParkBarrier run row that breaks the consecutive-completed streak, so
        // without this the same identifier would re-dispatch from the stale
        // fresh-candidate list in the same pass.
        let mut parked_this_pass: HashSet<String> = HashSet::new();

        for retry in due_retries {
            if self.slots.len() >= max {
                self.retries.push(retry);
                continue;
            }
            if self.slots.iter().any(|s| s.identifier == retry.identifier) {
                continue;
            }
            match self.tracker.fetch_one(&retry.identifier) {
                Ok(Some(issue)) if self.effective_cfg.active_states.contains(&issue.state) => {
                    if self.park_if_active_run_barrier_reached(&issue) {
                        parked_this_pass.insert(issue.id.clone());
                        parked_this_pass.insert(issue.identifier.clone());
                        continue;
                    }
                    if self.claims.contains(&issue.id) {
                        self.retries.push(retry);
                        continue;
                    }
                    let label = if retry.continuation {
                        "continuation"
                    } else {
                        "retry"
                    };
                    logging::ev(
                        &retry.identifier,
                        "dispatch",
                        &format!("from {label} attempt={}", retry.attempt),
                    );
                    self.try_dispatch(issue, retry.attempt).await;
                }
                _ => {
                    logging::ev(
                        &retry.identifier,
                        "retry_drop",
                        "no longer active; dropping retry",
                    );
                }
            }
        }

        if self.slots.len() >= max {
            return;
        }

        let retry_ids: HashSet<String> =
            self.retries.iter().map(|r| r.identifier.clone()).collect();
        let mut fresh: Vec<Issue> = candidates
            .iter()
            .filter(|i| {
                !busy.contains(&i.id)
                    && !retry_ids.contains(&i.identifier)
                    && !retry_ids.contains(&i.id)
                    && !self.claims.contains(&i.id)
                    && !parked_this_pass.contains(&i.id)
                    && !parked_this_pass.contains(&i.identifier)
            })
            .cloned()
            .collect();

        if self.tracker.sort_candidates_locally() {
            sort_candidates(&mut fresh);
        }

        for issue in fresh {
            if self.slots.len() >= max {
                break;
            }
            if self.claims.contains(&issue.id) {
                continue;
            }
            if self.park_if_active_run_barrier_reached(&issue) {
                parked_this_pass.insert(issue.id.clone());
                parked_this_pass.insert(issue.identifier.clone());
                continue;
            }
            logging::ev(&issue.identifier, "dispatch", "fresh candidate");
            self.try_dispatch(issue, 0).await;
        }
    }

    /// Build the host MCP bridge descriptor for spawned runners, or `None` when
    /// no extension registered any tool. When present, the agent backend is
    /// pointed at `<this binary> __mcp-bridge --dir <agent root>`, a separate
    /// host-owned process that re-loads the agent's config/secrets and executes
    /// registered tools in-host; the agent only sees tool schemas and results.
    fn host_tool_bridge(&self) -> Option<cap_runner::HostToolBridge> {
        let registry = self
            .runner_services
            .get_named::<dyn tool_registry::ToolRegistryHandle>(
                tool_registry::TOOL_REGISTRY_SERVICE,
            )
            .ok()?;
        if registry.is_empty() {
            return None;
        }
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let mut args = vec![
            "__mcp-bridge".to_string(),
            "--dir".to_string(),
            self.paths.root.display().to_string(),
            "--workflow".to_string(),
            self.paths.workflow_root.display().to_string(),
        ];
        if let Some(addr) = self.host_http_addr {
            args.extend([
                "--host-addr".to_string(),
                bridge_dial_addr(addr).to_string(),
            ]);
        }
        Some(cap_runner::HostToolBridge { command, args })
    }

    /// Render the prompt and spawn a child for one issue, creating a run slot.
    /// On render failure (strict-undefined) the child is NOT spawned; the
    /// attempt is treated as abnormal and scheduled for backoff retry.
    async fn try_dispatch(&mut self, issue: Issue, attempt: u32) {
        if !self.claims.insert(issue.id.clone()) {
            logging::ev(&issue.identifier, "claim_skip", "issue already claimed");
            return;
        }
        // Generate run_id early so pre-spawn failures can persist a runs row.
        let started_at = Utc::now();
        let run_id = new_run_id(&issue.identifier, &started_at);
        let max_retries = self.effective_cfg.max_retries;
        let prompt = match self.prompt.render(&issue, attempt, max_retries) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("WORKFLOW.md render failed: {e:#}");
                logging::ev(&issue.identifier, "render_error", &msg);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("render_error {msg}"),
                    ts: started_at,
                });
                self.schedule_backoff_after_render_failure(
                    &issue,
                    attempt,
                    &run_id,
                    started_at,
                    &format!("render error: {e}"),
                );
                self.claims.remove(&issue.id);
                return;
            }
        };

        let ws_root = self
            .paths
            .workspace_root(&self.effective_cfg.workspace_root);
        if let Err(e) = std::fs::create_dir_all(&ws_root) {
            let msg = format!("creating workspace root {}: {e}", ws_root.display());
            logging::ev(&issue.identifier, "workspace_error", &msg);
            let _ = self.state.store.insert_event(&NewEvent {
                run_id: Some(&run_id),
                issue_identifier: &issue.identifier,
                kind: "lifecycle",
                payload: &format!("workspace_error {msg}"),
                ts: started_at,
            });
            self.schedule_backoff_after_render_failure(
                &issue,
                attempt,
                &run_id,
                started_at,
                "workspace root error",
            );
            self.claims.remove(&issue.id);
            return;
        }
        let workspace_path = match issue_workspace_path(&ws_root, &issue.identifier) {
            Ok(w) => w,
            Err(e) => {
                let msg = format!("{e:#}");
                logging::ev(&issue.identifier, "workspace_error", &msg);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("workspace_error {msg}"),
                    ts: started_at,
                });
                self.schedule_backoff_after_render_failure(
                    &issue,
                    attempt,
                    &run_id,
                    started_at,
                    "workspace error",
                );
                self.claims.remove(&issue.id);
                return;
            }
        };
        if !self.effective_cfg.workspace_reuse && workspace_path.exists() {
            if let Err(e) = std::fs::remove_dir_all(&workspace_path) {
                let msg = format!(
                    "removing existing workspace {}: {e}",
                    workspace_path.display()
                );
                logging::ev(&issue.identifier, "workspace_error", &msg);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("workspace_error {msg}"),
                    ts: started_at,
                });
                self.schedule_backoff_after_render_failure(
                    &issue,
                    attempt,
                    &run_id,
                    started_at,
                    "workspace reuse error",
                );
                self.claims.remove(&issue.id);
                return;
            }
        }
        let existed = workspace_path.exists();
        let workspace = match issue_workspace(&ws_root, &issue.identifier) {
            Ok(w) => w,
            Err(e) => {
                let msg = format!("{e:#}");
                logging::ev(&issue.identifier, "workspace_error", &msg);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("workspace_error {msg}"),
                    ts: started_at,
                });
                self.schedule_backoff_after_render_failure(
                    &issue,
                    attempt,
                    &run_id,
                    started_at,
                    "workspace error",
                );
                self.claims.remove(&issue.id);
                return;
            }
        };
        if !existed {
            if let Err(e) = self
                .run_lifecycle_hook("after_create", &issue, &workspace, &run_id)
                .await
            {
                logging::ev(
                    &issue.identifier,
                    "hook_error",
                    &format!("after_create failed: {e:#}"),
                );
            }
        }

        if let Err(e) = self
            .run_lifecycle_hook("before_run", &issue, &workspace, &run_id)
            .await
        {
            let msg = format!("before_run failed: {e:#}");
            let ended_at = Utc::now();
            logging::ev(&issue.identifier, "hook_failed", &msg);
            // Persist a runs row so this failure is visible in dashboard history
            // and counted by the park barrier.
            if let Err(e) = self.state.store.insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &issue.id,
                issue_identifier: &issue.identifier,
                workspace: &workspace.display().to_string(),
                profile_json: None,
                workflow_path: Some(&self.paths.workflow_md().display().to_string()),
                workflow_sha: None,
                pid: 0,
                worker_id: Some("orchestrator"),
                started_at,
                runner: Some(&self.effective_cfg.runner_kind),
                model: self.effective_cfg.model.as_deref(),
                provider: self.effective_cfg.provider.as_deref(),
                thinking: self.effective_cfg.thinking.as_deref(),
            }) {
                tracing::warn!(issue = %issue.identifier, "insert_run (hook_failed) SQLite write failed: {e:#}");
            }
            let _ = self.state.store.finish_run(
                &run_id,
                &RunFinish {
                    outcome: RunStatus::HookFailed,
                    exit_code: None,
                    finished_at: ended_at,
                },
            );
            self.state.history.push(HistoryEntry {
                identifier: issue.identifier.clone(),
                status: RunStatus::HookFailed,
                pid: 0,
                ended_at,
                note: msg.clone(),
            });
            let _ = self.state.store.insert_event(&NewEvent {
                run_id: Some(&run_id),
                issue_identifier: &issue.identifier,
                kind: "lifecycle",
                payload: &format!("HookFailed {msg}"),
                ts: ended_at,
            });
            self.cleanup_workspace_if_needed(&issue, &workspace, &run_id, RunStatus::HookFailed)
                .await;
            self.claims.remove(&issue.id);
            return;
        }

        let last_event_at = Arc::new(Mutex::new(started_at));
        let runner_events: Arc<dyn cap_runner::RunnerEventSink> = self.state.events.clone();
        let runner_store: Arc<dyn cap_runner::RunnerEventStore> = self.state.store.clone();
        // Prepend the cross-surface system context to the rendered WORKFLOW.md
        // prompt at the SpawnParams composition point — outside PromptRenderer
        // and outside WORKFLOW.md itself. Empty context leaves `prompt` intact.
        let runner_prompt = compose_runner_prompt(&self.system_context, prompt);
        let params = SpawnParams::builder(
            &self.effective_cfg.runner_command,
            &self.effective_cfg.runner_kind,
            &workspace,
            &ws_root,
            &self.paths.root,
            runner_prompt,
            issue.identifier.clone(),
            run_id.clone(),
            self.effective_cfg.max_run_timeout_ms,
            runner_events,
            runner_store,
            Arc::clone(&last_event_at),
        )
        .model(self.effective_cfg.model.clone())
        .provider(self.effective_cfg.provider.clone())
        .thinking(self.effective_cfg.thinking.clone())
        .max_tool_calls(self.agent_cfg.runner.max_tool_calls)
        .host_tool_bridge(self.host_tool_bridge())
        .build();

        match self.runner.spawn(params).await {
            Ok(handle) => {
                let cleanup_run_id = run_id.clone();
                let cleanup_issue = issue.identifier.clone();
                let store = self.state.store.clone();
                let handle = handle.on_exit(move || {
                    tokio::task::spawn_blocking(move || {
                        let report = runner_core::cleanup_marked_processes(
                            &cleanup_run_id,
                            Duration::from_secs(5),
                        );
                        if report.matched == 0 && report.failed == 0 {
                            return;
                        }
                        let counts = format!(
                            "matched={} exited_after_term={} killed={} skipped={} failed={}",
                            report.matched,
                            report.exited_after_term,
                            report.killed,
                            report.skipped,
                            report.failed,
                        );
                        let record = |event: &str, fields: &str| {
                            logging::ev(&cleanup_issue, event, fields);
                            if let Err(error) = store.insert_event(&NewEvent {
                                run_id: Some(&cleanup_run_id),
                                issue_identifier: &cleanup_issue,
                                kind: "lifecycle",
                                payload: &format!("{event} {fields}"),
                                ts: Utc::now(),
                            }) {
                                tracing::warn!(issue = %cleanup_issue, "{event} SQLite write failed: {error:#}");
                            }
                        };
                        record("process_cleanup", &counts);
                        for skip in &report.skips {
                            record("process_cleanup_skip", &skip.to_string());
                        }
                        for process in &report.left_over {
                            record("process_cleanup_left_over", &process.to_string());
                        }
                    });
                });
                let pid = handle.pid();
                // Persist the new run to SQLite.
                if let Err(e) = self.state.store.insert_run(&NewRun {
                    run_id: &run_id,
                    issue_id: &issue.id,
                    issue_identifier: &issue.identifier,
                    workspace: &workspace.display().to_string(),
                    profile_json: None,
                    workflow_path: Some(&self.paths.workflow_md().display().to_string()),
                    workflow_sha: None,
                    pid,
                    worker_id: None,
                    started_at,
                    runner: Some(&self.effective_cfg.runner_kind),
                    model: self.effective_cfg.model.as_deref(),
                    provider: self.effective_cfg.provider.as_deref(),
                    thinking: self.effective_cfg.thinking.as_deref(),
                }) {
                    tracing::warn!(issue = %issue.identifier, "insert_run SQLite write failed: {e:#}");
                }
                // Mirror claim into the claims table for tracking.
                let claim_id = match self.state.store.insert_claim(&NewClaim {
                    run_id: &run_id,
                    issue_id: &issue.id,
                    issue_identifier: &issue.identifier,
                    worker_id: "orchestrator",
                    claimed_at: started_at,
                }) {
                    Ok(claim_id) => Some(claim_id),
                    Err(e) => {
                        tracing::warn!(issue = %issue.identifier, "insert_claim SQLite write failed: {e:#}");
                        handle.request_kill(KillReason::Reconcile);
                        self.state.history.push(HistoryEntry {
                            identifier: issue.identifier.clone(),
                            status: RunStatus::DispatchFailed,
                            pid,
                            ended_at: Utc::now(),
                            note: "persisted claim rejected".to_string(),
                        });
                        let _ = self.state.store.finish_run(
                            &run_id,
                            &RunFinish {
                                outcome: RunStatus::DispatchFailed,
                                exit_code: None,
                                finished_at: Utc::now(),
                            },
                        );
                        self.cleanup_workspace_if_needed(
                            &issue,
                            &workspace,
                            &run_id,
                            RunStatus::DispatchFailed,
                        )
                        .await;
                        self.claims.remove(&issue.id);
                        return;
                    }
                };
                // Lifecycle event: dispatch.
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("dispatch attempt={attempt} pid={pid}"),
                    ts: started_at,
                });
                self.slots.push(RunSlot {
                    identifier: issue.identifier.clone(),
                    workspace: workspace.display().to_string(),
                    issue,
                    handle: Some(handle),
                    attempt,
                    turns_used: 0,
                    run_id,
                    started_at,
                    claim_id,
                    last_event_at,
                });
            }
            Err(e) => {
                let msg = format!("{e:#}");
                logging::ev(&issue.identifier, "spawn_error", &msg);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("spawn_error {msg}"),
                    ts: started_at,
                });
                self.schedule_backoff_after_render_failure(
                    &issue,
                    attempt,
                    &run_id,
                    started_at,
                    "spawn error",
                );
                self.claims.remove(&issue.id);
            }
        }
    }

    /// A pre-spawn failure (render/workspace/spawn) is an abnormal attempt.
    /// Persists a runs row so the failure is visible in dashboard history and
    /// counted by the park barrier, then schedules a backoff retry up to
    /// max_retries (or logs Failed + parks the issue when retries are exhausted).
    fn schedule_backoff_after_render_failure(
        &mut self,
        issue: &Issue,
        attempt: u32,
        run_id: &str,
        started_at: DateTime<Utc>,
        err: &str,
    ) {
        let ended_at = Utc::now();
        let max = self.effective_cfg.max_retries;
        let outcome = if attempt >= max {
            RunStatus::Failed
        } else {
            RunStatus::DispatchFailed
        };
        // Insert the run row so this attempt is visible in history and
        // counted by consecutive_completed_runs (park barrier).
        if let Err(e) = self.state.store.insert_run(&NewRun {
            run_id,
            issue_id: &issue.id,
            issue_identifier: &issue.identifier,
            workspace: "",
            profile_json: None,
            workflow_path: Some(&self.paths.workflow_md().display().to_string()),
            workflow_sha: None,
            pid: 0,
            worker_id: Some("orchestrator"),
            started_at,
            runner: Some(&self.effective_cfg.runner_kind),
            model: self.effective_cfg.model.as_deref(),
            provider: self.effective_cfg.provider.as_deref(),
            thinking: self.effective_cfg.thinking.as_deref(),
        }) {
            tracing::warn!(issue = %issue.identifier, "insert_run (dispatch_failed) SQLite write failed: {e:#}");
        }
        let _ = self.state.store.finish_run(
            run_id,
            &RunFinish {
                outcome,
                exit_code: None,
                finished_at: ended_at,
            },
        );
        self.state.history.push(HistoryEntry {
            identifier: issue.identifier.clone(),
            status: outcome,
            pid: 0,
            ended_at,
            note: err.to_string(),
        });
        if attempt >= max {
            logging::ev(
                &issue.identifier,
                "failed",
                &format!("{err}; retries exhausted"),
            );
            self.park_issue_for_safety(issue, &format!("{err}; retries exhausted"));
            return;
        }
        let next = attempt + 1;
        let delay = backoff(self.effective_cfg.retry_backoff_ms, next);
        let due = Utc::now() + chrono::Duration::from_std(delay).unwrap();
        self.retries.push(Retry {
            identifier: issue.identifier.clone(),
            attempt: next,
            due_at: due,
            last_error: err.to_string(),
            continuation: false,
        });
    }

    /// Handle a dashboard control message. Mutates RUN state only.
    async fn handle_control(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::Stop => {
                logging::ev("-", "control", "stop: cancelling active runs");
                self.persist_system_event("control stop: cancelling active runs");
                self.kill_all(KillReason::OperatorStop).await;
                self.slots.clear();
            }
            ControlMsg::Pause => {
                self.state.paused.store(true, Ordering::SeqCst);
                logging::ev("-", "control", "paused");
                self.persist_system_event("control paused");
            }
            ControlMsg::Resume => {
                self.state.paused.store(false, Ordering::SeqCst);
                logging::ev("-", "control", "resumed");
                self.persist_system_event("control resumed");
            }
            ControlMsg::Tick { reply } => {
                logging::ev("-", "control", "manual tick");
                self.persist_system_event("control manual tick");
                self.tick().await;
                let _ = reply.send(ControlReply::ok("tick complete"));
            }
            ControlMsg::Claim { identifier, reply } => {
                let result = self.control_claim(&identifier).await;
                let _ = reply.send(result);
            }
            ControlMsg::Release { run_id, reply } => {
                let result = self
                    .control_finish(&run_id, RunStatus::Released, "released")
                    .await;
                let _ = reply.send(result);
            }
            ControlMsg::Interrupt { run_id, reply } => {
                let result = self
                    .control_finish(&run_id, RunStatus::Interrupted, "interrupted")
                    .await;
                let _ = reply.send(result);
            }
            ControlMsg::Kill { run_id, reply } => {
                let result = self.control_kill(&run_id).await;
                let _ = reply.send(result);
            }
            ControlMsg::ReloadSecrets { reply } => {
                let result = self.control_reload_secrets();
                let _ = reply.send(result);
            }
        }
    }

    /// Re-read the agent `.env` (overriding only file-loaded keys) and swap the
    /// tracker's cached auth token in place. No run state is touched; this is a
    /// pull-triggered secret refresh, not a run mutation.
    fn control_reload_secrets(&mut self) -> ControlReply {
        let report = match crate::dotenv::reload_agent_env(&self.paths.root) {
            Ok(report) => report,
            Err(e) => {
                logging::ev("-", "control", &format!("reload-secrets failed: {e:#}"));
                return ControlReply::err(format!("reload .env failed: {e:#}"));
            }
        };
        let token_changed = self.tracker.reload_secrets();
        // Never log secret values — only key names and counts.
        let msg = format!(
            "reloaded {} key(s) from .env ({} removed, {} skipped as external); tracker token {}",
            report.reloaded.len(),
            report.removed.len(),
            report.skipped_external.len(),
            if token_changed {
                "updated"
            } else {
                "unchanged"
            }
        );
        logging::ev("-", "control", &msg);
        self.persist_system_event(&format!("control reload-secrets: {msg}"));
        ControlReply::ok(msg)
    }

    async fn control_claim(&mut self, identifier: &str) -> ControlReply {
        if self.slots.len() >= self.effective_cfg.max_concurrent {
            return ControlReply::err("concurrency limit reached");
        }
        match self.tracker.fetch_one(identifier) {
            Ok(Some(issue)) => {
                if self.claims.contains(&issue.id) {
                    return ControlReply::err("issue already claimed");
                }
                self.try_dispatch(issue, 0).await;
                self.publish_snapshots(&[]).await;
                ControlReply::ok("claim dispatched")
            }
            Ok(None) => ControlReply::err("issue not found"),
            Err(e) => ControlReply::err(format!("fetch issue failed: {e:#}")),
        }
    }

    async fn control_finish(
        &mut self,
        run_id: &str,
        status: RunStatus,
        note: &str,
    ) -> ControlReply {
        let Some(idx) = self.slots.iter().position(|slot| slot.run_id == run_id) else {
            return ControlReply::err("run is not active");
        };
        let mut slot = self.slots.remove(idx);
        let pid = slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0);
        if let Some(handle) = slot.handle.take() {
            let _ = handle.request_kill_and_wait(KillReason::OperatorStop).await;
        }
        self.record_history(
            &slot.run_id,
            &slot.identifier,
            &slot.issue.id,
            &slot.issue,
            Path::new(&slot.workspace),
            status,
            pid,
            note,
            None,
            slot.claim_id,
        )
        .await;
        self.publish_snapshots(&[]).await;
        ControlReply::ok(note)
    }

    async fn control_kill(&mut self, run_id: &str) -> ControlReply {
        let Some(idx) = self.slots.iter().position(|slot| slot.run_id == run_id) else {
            return ControlReply::err("run is not active");
        };
        let mut slot = self.slots.remove(idx);
        let pid = slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0);
        if let Some(handle) = slot.handle.take() {
            let _ = handle.request_kill_and_wait(KillReason::OperatorStop).await;
        }
        let mut notes = Vec::new();
        let preserve_workspace = if self.effective_cfg.hooks.before_remove.is_some() {
            if let Err(e) = self
                .run_lifecycle_hook(
                    "before_remove",
                    &slot.issue,
                    Path::new(&slot.workspace),
                    &slot.run_id,
                )
                .await
            {
                let message = format!("before_remove failed: {e:#}");
                self.persist_system_event(&message);
                notes.push(message);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !preserve_workspace {
            if let Err(e) = std::fs::remove_dir_all(&slot.workspace) {
                if std::path::Path::new(&slot.workspace).exists() {
                    let message = format!("workspace remove failed: {e}");
                    self.persist_system_event(&message);
                    notes.push(message);
                }
            }
        }
        let note = if notes.is_empty() {
            "killed".to_string()
        } else {
            format!("killed; {}; workspace preserved", notes.join("; "))
        };
        self.record_history(
            &slot.run_id,
            &slot.identifier,
            &slot.issue.id,
            &slot.issue,
            Path::new(&slot.workspace),
            RunStatus::Killed,
            pid,
            &note,
            None,
            slot.claim_id,
        )
        .await;
        self.publish_snapshots(&[]).await;
        if notes.is_empty() {
            ControlReply::ok("killed")
        } else {
            ControlReply::err(note)
        }
    }

    fn persist_system_event(&self, payload: &str) {
        let _ = self.state.store.insert_event(&NewEvent {
            run_id: None,
            issue_identifier: "-",
            kind: "lifecycle",
            payload,
            ts: Utc::now(),
        });
    }

    fn park_issue_for_safety(&self, issue: &Issue, reason: &str) -> bool {
        let comment = format!(
            "Parking this issue in Needs Human.\n\nReason: {reason}\n\nThis is an orchestrator safety write; normal progress updates remain worker-owned."
        );
        match self.tracker.park_issue_needs_human(issue, &comment) {
            Ok(()) => {
                logging::ev(&issue.identifier, "parked", reason);
                self.hitl.notify(HitlNotification::new(
                    "park",
                    issue.identifier.clone(),
                    reason.to_string(),
                ));
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: None,
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("parked needs-human: {reason}"),
                    ts: Utc::now(),
                });
                true
            }
            Err(e) => {
                logging::ev(
                    &issue.identifier,
                    "park_error",
                    &format!("needs-human safety write failed: {e:#}"),
                );
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: None,
                    issue_identifier: &issue.identifier,
                    kind: "lifecycle",
                    payload: &format!("park_error needs-human safety write failed: {e:#}"),
                    ts: Utc::now(),
                });
                false
            }
        }
    }

    fn park_if_active_run_barrier_reached(&self, issue: &Issue) -> bool {
        let max_active_runs = self.effective_cfg.max_active_runs;
        if max_active_runs == 0 {
            return false;
        }
        let consecutive = match self
            .state
            .store
            .consecutive_completed_runs(&issue.id, max_active_runs + 1)
        {
            Ok(count) => count,
            Err(e) => {
                logging::ev(
                    &issue.identifier,
                    "park_barrier_error",
                    &format!("counting completed active runs failed: {e:#}"),
                );
                return false;
            }
        };
        if consecutive < max_active_runs {
            return false;
        }

        let reason = format!(
            "too many consecutive completed runs without leaving active state ({consecutive}/{max_active_runs})"
        );
        if self.park_issue_for_safety(issue, &reason) {
            self.record_park_barrier(issue, &reason);
        }
        true
    }

    fn record_park_barrier(&self, issue: &Issue, reason: &str) {
        let now = Utc::now();
        let run_id = new_run_id(&issue.identifier, &now);
        let workflow_path = self.paths.workflow_md().display().to_string();
        if let Err(e) = self.state.store.insert_run(&NewRun {
            run_id: &run_id,
            issue_id: &issue.id,
            issue_identifier: &issue.identifier,
            workspace: "",
            profile_json: None,
            workflow_path: Some(&workflow_path),
            workflow_sha: None,
            pid: 0,
            worker_id: Some("orchestrator"),
            started_at: now,
            runner: Some(&self.effective_cfg.runner_kind),
            model: self.effective_cfg.model.as_deref(),
            provider: self.effective_cfg.provider.as_deref(),
            thinking: self.effective_cfg.thinking.as_deref(),
        }) {
            tracing::warn!(issue = %issue.identifier, "insert park_barrier run failed: {e:#}");
            return;
        }
        let _ = self.state.store.finish_run(
            &run_id,
            &RunFinish {
                outcome: RunStatus::ParkBarrier,
                exit_code: None,
                finished_at: now,
            },
        );
        self.state.history.push(HistoryEntry {
            identifier: issue.identifier.clone(),
            status: RunStatus::ParkBarrier,
            pid: 0,
            ended_at: now,
            note: reason.to_string(),
        });
        let _ = self.state.store.insert_event(&NewEvent {
            run_id: Some(&run_id),
            issue_identifier: &issue.identifier,
            kind: "lifecycle",
            payload: &format!("park_barrier {reason}"),
            ts: now,
        });
    }

    /// Record a finished run: update the in-memory history ring, write outcome
    /// to SQLite, release the claim, and persist a terminal lifecycle event.
    #[allow(clippy::too_many_arguments)]
    async fn record_history(
        &mut self,
        run_id: &str,
        identifier: &str,
        issue_id: &str,
        issue: &Issue,
        workspace: &Path,
        status: RunStatus,
        pid: u32,
        note: &str,
        exit_code: Option<i32>,
        claim_id: Option<i64>,
    ) {
        let ended_at = Utc::now();
        if status != RunStatus::Killed {
            if let Err(e) = self
                .run_lifecycle_hook("after_run", issue, workspace, run_id)
                .await
            {
                logging::ev(
                    identifier,
                    "hook_error",
                    &format!("after_run failed: {e:#}"),
                );
            }
        }
        self.state.history.push(HistoryEntry {
            identifier: identifier.to_string(),
            status,
            pid,
            ended_at,
            note: note.to_string(),
        });
        if let Err(e) = self.state.store.finish_run(
            run_id,
            &RunFinish {
                outcome: status,
                exit_code,
                finished_at: ended_at,
            },
        ) {
            tracing::warn!(issue = %identifier, "finish_run SQLite write failed: {e:#}");
        }
        if let Some(cid) = claim_id {
            if let Err(e) = self.state.store.release_claim(cid, ended_at) {
                tracing::warn!(issue = %identifier, "release_claim SQLite write failed: {e:#}");
            }
        }
        self.claims.remove(issue_id);
        let _ = self.state.store.insert_event(&NewEvent {
            run_id: Some(run_id),
            issue_identifier: identifier,
            kind: "lifecycle",
            payload: &format!("{:?} {note}", status),
            ts: ended_at,
        });
        self.cleanup_workspace_if_needed(issue, workspace, run_id, status)
            .await;
    }

    async fn run_lifecycle_hook(
        &self,
        name: &str,
        issue: &Issue,
        workspace: &Path,
        run_id: &str,
    ) -> anyhow::Result<()> {
        let script = match name {
            "after_create" => self.effective_cfg.hooks.after_create.as_deref(),
            "before_run" => self.effective_cfg.hooks.before_run.as_deref(),
            "after_run" => self.effective_cfg.hooks.after_run.as_deref(),
            "before_remove" => self.effective_cfg.hooks.before_remove.as_deref(),
            _ => None,
        };
        let Some(script) = script.filter(|s| !s.trim().is_empty()) else {
            return Ok(());
        };
        let project_id = issue
            .project_slug
            .as_deref()
            .or_else(|| {
                self.effective_cfg
                    .tracker_projects
                    .first()
                    .map(String::as_str)
            })
            .unwrap_or(&self.agent_cfg.id);
        let timeout_ms = self.effective_cfg.hooks.timeout_ms.unwrap_or(120_000);
        let mut command = Command::new("sh");
        dotenv::scrub_loaded_env(command.as_std_mut());
        let mut child = command
            .arg("-c")
            .arg(script)
            .current_dir(workspace)
            .env("AGENT_PROJECT_ID", project_id)
            .env("AGENT_ISSUE_ID", &issue.id)
            .env("AGENT_ISSUE_IDENTIFIER", &issue.identifier)
            .env("AGENT_WORKSPACE", workspace)
            .env("AGENT_RUN_ID", run_id)
            .env_remove("LINEAR_API_KEY")
            .spawn()
            .with_context(|| format!("running {name} hook"))?;
        let status =
            match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await {
                Ok(status) => status.with_context(|| format!("waiting for {name} hook"))?,
                Err(_) => {
                    let kill_error = child.kill().await.err();
                    child
                        .wait()
                        .await
                        .with_context(|| format!("reaping timed out {name} hook"))?;
                    if let Some(error) = kill_error {
                        tracing::debug!("killing timed out {name} hook: {error}");
                    }
                    anyhow::bail!("{name} hook timed out after {timeout_ms}ms");
                }
            };
        if !status.success() {
            anyhow::bail!("{name} hook exited with {status}");
        }
        Ok(())
    }

    async fn cleanup_workspace_if_needed(
        &self,
        issue: &Issue,
        workspace: &Path,
        run_id: &str,
        outcome: RunStatus,
    ) {
        if !self.effective_cfg.cleanup_on_terminal {
            return;
        }
        if !matches!(
            outcome,
            RunStatus::Terminal | RunStatus::HookFailed | RunStatus::DispatchFailed
        ) {
            return;
        }
        if let Err(e) = self
            .run_lifecycle_hook("before_remove", issue, workspace, run_id)
            .await
        {
            logging::ev(
                &issue.identifier,
                "hook_error",
                &format!("before_remove failed: {e:#}"),
            );
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(workspace) {
            if workspace.exists() {
                logging::ev(
                    &issue.identifier,
                    "workspace_cleanup_error",
                    &format!("removing {}: {e}", workspace.display()),
                );
            }
        }
    }

    /// Request-kill every running child for the given reason.
    async fn kill_all(&mut self, reason: KillReason) {
        let make = |r: &KillReason| match r {
            KillReason::Timeout => KillReason::Timeout,
            KillReason::OperatorStop => KillReason::OperatorStop,
            KillReason::Reconcile => KillReason::Reconcile,
        };
        for slot in self.slots.iter_mut() {
            let pid = slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0);
            if let Some(handle) = slot.handle.take() {
                handle.request_kill(make(&reason));
                let ended_at = Utc::now();
                self.state.history.push(HistoryEntry {
                    identifier: slot.identifier.clone(),
                    status: RunStatus::Killed,
                    pid,
                    ended_at,
                    note: "operator stop / shutdown".to_string(),
                });
                if let Err(e) = self.state.store.finish_run(
                    &slot.run_id,
                    &RunFinish {
                        outcome: RunStatus::Killed,
                        exit_code: None,
                        finished_at: ended_at,
                    },
                ) {
                    tracing::warn!(issue = %slot.identifier, "finish_run (kill_all) SQLite write failed: {e:#}");
                }
                if let Some(cid) = slot.claim_id {
                    if let Err(e) = self.state.store.release_claim(cid, ended_at) {
                        tracing::warn!(issue = %slot.identifier, "release_claim (kill_all) SQLite write failed: {e:#}");
                    }
                }
                self.claims.remove(&slot.issue.id);
                let _ = self.state.store.insert_event(&NewEvent {
                    run_id: Some(&slot.run_id),
                    issue_identifier: &slot.identifier,
                    kind: "lifecycle",
                    payload: "Killed operator stop / shutdown",
                    ts: ended_at,
                });
            }
        }
    }

    fn heartbeat_active_runs(&self) {
        let now = Utc::now();
        for slot in &self.slots {
            if slot
                .handle
                .as_ref()
                .map(|h| !h.is_finished())
                .unwrap_or(false)
            {
                let _ = self.state.store.insert_heartbeat(&NewHeartbeat {
                    run_id: &slot.run_id,
                    issue_identifier: &slot.identifier,
                    worker_id: "orchestrator",
                    ts: now,
                });
            }
        }
        let _ = self.state.store.prune_finished_run_heartbeats();
    }

    /// Write the active-run, queue, and retry snapshots to `AppState` for the
    /// dashboard. `candidates` is the list already fetched once this tick.
    async fn publish_snapshots(&self, candidates: &[Issue]) {
        let active_runs: Vec<ActiveRun> = self
            .slots
            .iter()
            .map(|slot| {
                let last_event = self.last_event_line(&slot.identifier).unwrap_or_default();
                ActiveRun {
                    run_id: slot.run_id.clone(),
                    identifier: slot.identifier.clone(),
                    state: slot.issue.state.clone(),
                    workspace: slot.workspace.clone(),
                    pid: slot.handle.as_ref().map(|h| h.pid()).unwrap_or(0),
                    started_at: slot.started_at,
                    last_event,
                    status: RunStatus::Running,
                }
            })
            .collect();
        // Legacy single-active field retained for callers that only display one.
        let active = active_runs.first().cloned();
        {
            let mut guard = self.state.active.write().await;
            *guard = active;
        }
        {
            let mut guard = self.state.active_runs.write().await;
            *guard = active_runs;
        }

        let busy: HashSet<String> = self.slots.iter().map(|s| s.identifier.clone()).collect();
        let retry_ids: HashSet<String> =
            self.retries.iter().map(|r| r.identifier.clone()).collect();
        let mut queue_items: Vec<QueueItem> = {
            let mut v: Vec<Issue> = candidates
                .iter()
                .filter(|i| !busy.contains(&i.identifier) && !retry_ids.contains(&i.identifier))
                .cloned()
                .collect();
            if self.tracker.sort_candidates_locally() {
                sort_candidates(&mut v);
            }
            v.into_iter()
                .map(|i| QueueItem {
                    identifier: i.identifier,
                    title: i.title,
                    state: i.state,
                    priority: i.priority,
                    created_at: i.created_at,
                })
                .collect()
        };
        queue_items.truncate(50);
        {
            let mut guard = self.state.queue.write().await;
            *guard = queue_items;
        }

        let retry_items: Vec<RetryItem> = self
            .retries
            .iter()
            .map(|r| RetryItem {
                identifier: r.identifier.clone(),
                attempt: r.attempt,
                due_at: r.due_at,
                last_error: r.last_error.clone(),
            })
            .collect();
        {
            let mut guard = self.state.retry.write().await;
            *guard = retry_items;
        }

        // Update rate-limit min-remaining from the tracker (LinearTracker updates
        // this on each API call; FileTracker returns None).
        if let Some(remaining) = self.tracker.rate_limit_remaining() {
            self.state
                .rate_limit_min_remaining
                .fetch_min(remaining, std::sync::atomic::Ordering::SeqCst);
        }
        {
            let mut guard = self.state.last_tick_at.write().await;
            *guard = Some(Utc::now());
        }
        self.state
            .version_tx
            .send_modify(|v| *v = v.wrapping_add(1));
        if let Some(bus) = &self.snapshot_bus {
            let _ = bus.publish(RUN_SNAPSHOT_TOPIC, self.snapshot().await);
        }
    }

    async fn snapshot(&self) -> RunSnapshot {
        RunSnapshot {
            agent: orchestrator_api::AgentInfo {
                id: self.state.agent.id.clone(),
                folder: self.state.agent.folder.clone(),
                tracker: self.state.agent.tracker.clone(),
                runner: self.state.agent.runner.clone(),
                model: self.effective_cfg.model.clone(),
                provider: self.effective_cfg.provider.clone(),
                thinking: self.effective_cfg.thinking.clone(),
                workflow: self.state.agent.workflow.clone(),
            },
            paused: self.state.paused.load(Ordering::SeqCst),
            active: self.state.active.read().await.clone().map(api_active_run),
            active_runs: self
                .state
                .active_runs
                .read()
                .await
                .clone()
                .into_iter()
                .map(api_active_run)
                .collect(),
            queue: self
                .state
                .queue
                .read()
                .await
                .clone()
                .into_iter()
                .map(|item| orchestrator_api::QueueItem {
                    identifier: item.identifier,
                    title: item.title,
                    state: item.state,
                    priority: item.priority,
                    created_at: item.created_at,
                })
                .collect(),
            retry: self
                .state
                .retry
                .read()
                .await
                .clone()
                .into_iter()
                .map(|item| orchestrator_api::RetryItem {
                    identifier: item.identifier,
                    attempt: item.attempt,
                    due_at: item.due_at,
                    last_error: item.last_error,
                })
                .collect(),
            events: self.state.events.snapshot(),
            history: self
                .state
                .history
                .snapshot()
                .into_iter()
                .map(|entry| orchestrator_api::HistoryEntry {
                    identifier: entry.identifier,
                    status: api_status(entry.status),
                    pid: entry.pid,
                    ended_at: entry.ended_at,
                    note: entry.note,
                })
                .collect(),
            runs: self
                .state
                .store
                .list_runs(50)
                .unwrap_or_default()
                .into_iter()
                .map(api_run_row)
                .collect(),
            last_tick_at: *self.state.last_tick_at.read().await,
            rate_limit_min_remaining: {
                let value = self
                    .state
                    .rate_limit_min_remaining
                    .load(std::sync::atomic::Ordering::SeqCst);
                if value == i64::MAX {
                    None
                } else {
                    Some(value)
                }
            },
            version: *self.state.version_tx.borrow(),
        }
    }

    fn last_event_line(&self, identifier: &str) -> Option<String> {
        let prefix = format!("child[{identifier}]:");
        self.state
            .events
            .snapshot()
            .into_iter()
            .rev()
            .find(|l| l.starts_with(&prefix))
    }
}

fn bridge_dial_addr(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V4(addr) if addr.ip().is_unspecified() => {
            std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, addr.port()))
        }
        std::net::SocketAddr::V6(addr) if addr.ip().is_unspecified() => {
            std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()))
        }
        addr => addr,
    }
}

#[cfg(test)]
mod bridge_address_tests {
    use super::bridge_dial_addr;

    #[test]
    fn bridge_dials_loopback_for_default_ephemeral_bind() {
        let bound = std::net::SocketAddr::from(([0, 0, 0, 0], 53124));
        assert_eq!(
            bridge_dial_addr(bound),
            std::net::SocketAddr::from(([127, 0, 0, 1], 53124))
        );
    }
}

fn api_active_run(run: ActiveRun) -> orchestrator_api::ActiveRun {
    orchestrator_api::ActiveRun {
        run_id: run.run_id,
        identifier: run.identifier,
        state: run.state,
        workspace: run.workspace,
        pid: run.pid,
        started_at: run.started_at,
        last_event: run.last_event,
        status: api_status(run.status),
    }
}

fn api_run_row(row: store::RunRow) -> orchestrator_api::RunRow {
    orchestrator_api::RunRow {
        run_id: row.run_id,
        issue_id: row.issue_id,
        issue_identifier: row.issue_identifier,
        workspace: row.workspace,
        profile_json: row.profile_json,
        workflow_path: row.workflow_path,
        workflow_sha: row.workflow_sha,
        pid: row.pid,
        worker_id: row.worker_id,
        started_at: row.started_at,
        finished_at: row.finished_at,
        outcome: row.outcome,
        exit_code: row.exit_code,
        process_alive: row.process_alive,
        runner: row.runner,
        model: row.model,
        provider: row.provider,
        thinking: row.thinking,
    }
}

fn api_status(status: RunStatus) -> orchestrator_api::RunStatus {
    match status {
        RunStatus::Running => orchestrator_api::RunStatus::Running,
        RunStatus::RetryQueued => orchestrator_api::RunStatus::RetryQueued,
        RunStatus::Cancelled => orchestrator_api::RunStatus::Cancelled,
        RunStatus::Failed => orchestrator_api::RunStatus::Failed,
        RunStatus::Succeeded => orchestrator_api::RunStatus::Succeeded,
        RunStatus::Interrupted => orchestrator_api::RunStatus::Interrupted,
        RunStatus::Crashed => orchestrator_api::RunStatus::Crashed,
        RunStatus::NeedsHuman => orchestrator_api::RunStatus::NeedsHuman,
        RunStatus::Stalled => orchestrator_api::RunStatus::Stalled,
        RunStatus::Terminal => orchestrator_api::RunStatus::Terminal,
        RunStatus::HookFailed => orchestrator_api::RunStatus::HookFailed,
        RunStatus::DispatchFailed => orchestrator_api::RunStatus::DispatchFailed,
        RunStatus::Released => orchestrator_api::RunStatus::Released,
        RunStatus::Orphaned => orchestrator_api::RunStatus::Orphaned,
        RunStatus::ParkBarrier => orchestrator_api::RunStatus::ParkBarrier,
        RunStatus::Killed => orchestrator_api::RunStatus::Killed,
    }
}

/// Sort candidates: priority asc (null last), then `created_at` asc (null last),
/// then identifier asc.
pub(crate) fn sort_candidates(v: &mut [Issue]) {
    v.sort_by(|a, b| {
        let pa = a.priority;
        let pb = b.priority;
        let prio = match (pa, pb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        if prio != std::cmp::Ordering::Equal {
            return prio;
        }
        let ca = a.created_at;
        let cb = b.created_at;
        let created = match (ca, cb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        if created != std::cmp::Ordering::Equal {
            return created;
        }
        a.identifier.cmp(&b.identifier)
    });
}

/// Backoff for dispatch retries: `min(retry_backoff_ms * 2^attempt, 30min)`.
/// `attempt` is 1-based (first retry = 1).
pub(crate) fn backoff(retry_backoff_ms: u64, attempt: u32) -> Duration {
    let factor = 1u64.checked_shl(attempt).unwrap_or(u64::MAX);
    let ms = retry_backoff_ms.saturating_mul(factor);
    let d = Duration::from_millis(ms);
    if d > BACKOFF_CAP {
        BACKOFF_CAP
    } else {
        d
    }
}

#[cfg(test)]
fn default_runner() -> Arc<dyn cap_runner::Runner> {
    default_runner_services()
        .get_named::<dyn cap_runner::Runner>("pi")
        .expect("pi runner is registered")
}

#[cfg(test)]
fn default_runner_services() -> host_api::ServiceRegistry {
    let mut services = host_api::ServiceRegistry::default();
    let runners: [(&str, Arc<dyn cap_runner::Runner>); 4] = [
        ("pi", Arc::new(runner_pi::PiRunner)),
        ("codex", Arc::new(runner_codex::CodexRunner)),
        ("cli", Arc::new(runner_cli::CliRunner)),
        ("fake", Arc::new(runner_fake::FakeRunner)),
    ];
    for (id, runner) in runners {
        services
            .service::<dyn cap_runner::Runner>(id, runner)
            .expect("runner id is unique");
    }
    services
}

fn runner_service_id(raw: &str) -> &str {
    if raw.trim().is_empty() {
        "pi"
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod process_cleanup;
    use super::*;
    use crate::config::{AgentConfig, DashboardConfig, HitlConfig, RunnerConfig};
    use crate::paths::AgentPaths;
    use crate::prompt::PromptRenderer;
    use crate::state::{AgentInfo, AppState};
    use crate::store::{Store, ACTIVE_CONTINUATION_EVENT};
    use crate::tracker::Tracker;
    use crate::workflow_config::{parse_workflow_md, EffectiveLoopConfig, WorkflowFrontmatter};

    /// WORKFLOW.md frontmatter carrying the loop config the orchestrator tests
    /// rely on (files tracker, todo/done, fast polling). Loop config now lives
    /// in frontmatter, not agent.yaml.
    const TEST_WF_FM: &str = "---\ntracker:\n  kind: files\n  path: issues\n  active_states: [todo]\n  terminal_states: [done]\npolling:\n  interval_ms: 100\n  max_concurrent: 1\n  max_retries: 3\n  retry_backoff_ms: 1000\nworkspace:\n  root: workspaces\n---\n";

    fn test_frontmatter() -> WorkflowFrontmatter {
        parse_workflow_md(TEST_WF_FM).unwrap().frontmatter
    }

    /// Write a WORKFLOW.md carrying `TEST_WF_FM` frontmatter plus `body`, so a
    /// live reload re-derives the same loop config from the file.
    fn write_workflow_md(root: &Path, body: &str) {
        std::fs::write(root.join("WORKFLOW.md"), format!("{TEST_WF_FM}{body}")).unwrap();
    }
    use anyhow::Result;
    use chrono::TimeZone;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use system_files::bus::SystemContextFile;

    #[test]
    fn banner_uses_fixed_port_when_configured() {
        let bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let msg = super::dashboard_banner(bind, 7878, None);
        assert_eq!(msg, "dar running; dashboard on http://127.0.0.1:7878/");
    }

    #[test]
    fn banner_reports_actual_port_for_ephemeral() {
        let bind = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let bound = Some(SocketAddr::from(([0, 0, 0, 0], 53124)));
        let msg = super::dashboard_banner(bind, 0, bound);
        assert!(msg.contains("http://127.0.0.1:53124/"));
        assert!(msg.contains("dar dash"));
    }

    #[test]
    fn banner_falls_back_when_port_unknown() {
        let bind = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let msg = super::dashboard_banner(bind, 0, None);
        assert!(msg.contains("dar dash"));
        assert!(!msg.contains(":0/"));
    }

    #[test]
    fn passive_snapshot_contains_agent_runner_identity() {
        let cfg = AgentConfig {
            id: "agent-1".to_string(),
            name: "Agent 1".to_string(),
            runner: RunnerConfig {
                use_: "".to_string(),
                command: String::new(),
                model: Some("model-1".to_string()),
                provider: Some("provider-1".to_string()),
                thinking: None,
                max_run_timeout_ms: 1000,
                stall_timeout_ms: 1000,
                max_turns: 20,
                max_tool_calls: None,
                context_window: None,
            },
            hitl: HitlConfig::default(),
            dashboard: DashboardConfig::default(),
            foreground: "tui".to_string(),
            providers: Default::default(),
            extensions: Default::default(),
            system_files: None,
            reflect: None,
            sandboxed: false,
        };

        let snapshot = super::passive_snapshot(&cfg, "/tmp/agent".to_string(), None);

        assert_eq!(snapshot.agent.id, "agent-1");
        assert_eq!(snapshot.agent.folder, "/tmp/agent");
        assert_eq!(snapshot.agent.runner, "pi");
        assert_eq!(snapshot.agent.model.as_deref(), Some("model-1"));
        assert_eq!(snapshot.agent.provider.as_deref(), Some("provider-1"));
        assert_eq!(snapshot.agent.workflow, None);
        assert_eq!(snapshot.version, 1);
    }

    #[test]
    fn passive_snapshot_carries_non_default_workflow_label() {
        let cfg = AgentConfig {
            id: "agent-1".to_string(),
            name: "Agent 1".to_string(),
            runner: RunnerConfig {
                use_: "".to_string(),
                command: String::new(),
                model: None,
                provider: None,
                thinking: None,
                max_run_timeout_ms: 1000,
                stall_timeout_ms: 1000,
                max_turns: 20,
                max_tool_calls: None,
                context_window: None,
            },
            hitl: HitlConfig::default(),
            dashboard: DashboardConfig::default(),
            foreground: "tui".to_string(),
            providers: Default::default(),
            extensions: Default::default(),
            system_files: None,
            reflect: None,
            sandboxed: false,
        };

        let snapshot =
            super::passive_snapshot(&cfg, "/tmp/agent".to_string(), Some("triage".to_string()));

        assert_eq!(snapshot.agent.workflow.as_deref(), Some("triage"));
    }

    fn sample_system_context() -> SystemContext {
        SystemContext {
            text: "<system-file path=\"AGENTS.md\">\nidentity body\n</system-file>\n".to_string(),
            files: vec![SystemContextFile {
                path: "AGENTS.md".to_string(),
            }],
            reflect: false,
        }
    }

    #[test]
    fn compose_prepends_system_context_then_workflow_prompt() {
        let ctx = sample_system_context();
        let rendered = "RUNNER LOOP from WORKFLOW.md".to_string();

        let composed = super::compose_runner_prompt(&ctx, rendered.clone());

        // System context comes first, then the rendered WORKFLOW.md prompt.
        assert!(composed.starts_with(&ctx.text));
        assert!(composed.ends_with(&rendered));
        let ctx_at = composed.find("system-file").unwrap();
        let workflow_at = composed.find("RUNNER LOOP").unwrap();
        assert!(
            ctx_at < workflow_at,
            "system context must precede WORKFLOW.md"
        );
        // Exact composition: context text (newline-terminated) then prompt.
        assert_eq!(composed, format!("{}{}", ctx.text, rendered));
    }

    #[test]
    fn compose_empty_context_leaves_prompt_identical() {
        let ctx = SystemContext::default();
        let rendered = "RUNNER LOOP from WORKFLOW.md".to_string();

        let composed = super::compose_runner_prompt(&ctx, rendered.clone());

        // No stray leading block: byte-for-byte identical to today.
        assert_eq!(composed, rendered);
    }

    #[test]
    fn compose_inserts_separator_when_context_lacks_trailing_newline() {
        let ctx = SystemContext {
            text: "NO TRAILING NEWLINE".to_string(),
            files: vec![SystemContextFile {
                path: "AGENTS.md".to_string(),
            }],
            reflect: false,
        };
        let rendered = "WORKFLOW".to_string();

        let composed = super::compose_runner_prompt(&ctx, rendered);

        assert_eq!(composed, "NO TRAILING NEWLINE\nWORKFLOW");
    }

    #[test]
    fn compose_does_not_alter_rendered_workflow_output() {
        // Separation invariant: composing the runner prompt must not change
        // the PromptRenderer / WORKFLOW.md render output. We render once,
        // compose, and assert the rendered prompt is recoverable unchanged as
        // the tail of the composed prompt.
        let temp = tempdir().unwrap();
        std::fs::write(
            temp.path().join("WORKFLOW.md"),
            "Attempt {{ attempt }} for {{ issue.identifier }}.",
        )
        .unwrap();
        let renderer = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let issue = crate::domain::Issue::builder("id-1", "ALG-1", "T", "Todo").build();
        let rendered = renderer.render(&issue, 1, 3).unwrap();

        let ctx = sample_system_context();
        let composed = super::compose_runner_prompt(&ctx, rendered.clone());

        // The WORKFLOW.md render is preserved verbatim as the prompt tail.
        assert!(composed.ends_with(&rendered));
        // And the render itself is independent of the system context.
        let rendered_again = renderer.render(&issue, 1, 3).unwrap();
        assert_eq!(rendered, rendered_again);
    }
    use tempfile::tempdir;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use tokio::sync::oneshot;
    use tracker_files::FileTracker;

    fn issue(id: &str, prio: Option<i32>, created: Option<i64>) -> Issue {
        Issue::builder(id, id, id, "todo")
            .priority(prio)
            .created_at(created.map(|s| Utc.timestamp_opt(s, 0).unwrap()))
            .build()
    }

    fn finished_handle_for_test(pid: u32, kind: ExitKind) -> RunnerHandle {
        let (kill_tx, _kill_rx) = oneshot::channel::<KillReason>();
        let done = tokio::spawn(async move { kind });
        RunnerHandle::new(pid, kill_tx, done)
    }

    fn pending_handle_for_test(pid: u32, kind: ExitKind) -> RunnerHandle {
        let (kill_tx, kill_rx) = oneshot::channel::<KillReason>();
        let done = tokio::spawn(async move {
            let _ = kill_rx.await;
            kind
        });
        RunnerHandle::new(pid, kill_tx, done)
    }

    /// Test-side controls for a turn-capable handle: inject a turn boundary and
    /// observe the orchestrator's decision.
    struct TurnHarness {
        ended_tx: mpsc::UnboundedSender<crate::runner::TurnEnded>,
        decision_rx: mpsc::UnboundedReceiver<TurnDecision>,
    }

    impl TurnHarness {
        /// Await the next decision the orchestrator sent (the supervisor task
        /// forwards it). Panics if none arrives promptly.
        async fn recv_decision(&mut self) -> TurnDecision {
            tokio::time::timeout(Duration::from_secs(1), self.decision_rx.recv())
                .await
                .expect("decision not observed in time")
                .expect("decision channel closed")
        }
    }

    /// A turn-capable handle modelling an opt-in runner with a long-lived
    /// session: it stays alive across `Continue` decisions and resolves `done`
    /// with `ExitKind::Normal` on `Finish` (or on kill). The returned harness
    /// lets the test drive turn boundaries.
    fn turn_handle_for_test(pid: u32) -> (RunnerHandle, TurnHarness) {
        let (kill_tx, mut kill_rx) = oneshot::channel::<KillReason>();
        let (ended_tx, ended_rx) = mpsc::unbounded_channel::<crate::runner::TurnEnded>();
        let (decision_tx, mut decision_rx_internal) = mpsc::unbounded_channel::<TurnDecision>();
        // Bridge so the test can observe decisions while the supervisor task also
        // consumes them to decide when to finish.
        let (obs_tx, obs_rx) = mpsc::unbounded_channel::<TurnDecision>();
        let done = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut kill_rx => return ExitKind::Normal,
                    decision = decision_rx_internal.recv() => match decision {
                        Some(TurnDecision::Finish) => {
                            let _ = obs_tx.send(TurnDecision::Finish);
                            return ExitKind::Normal;
                        }
                        Some(TurnDecision::Continue { prompt }) => {
                            let _ = obs_tx.send(TurnDecision::Continue { prompt });
                            // Same live session continues; keep waiting.
                        }
                        None => return ExitKind::Normal,
                    },
                }
            }
        });
        let handle = RunnerHandle::with_turns(pid, kill_tx, done, ended_rx, decision_tx);
        (
            handle,
            TurnHarness {
                ended_tx,
                decision_rx: obs_rx,
            },
        )
    }

    struct StaticTracker {
        issue: Issue,
        parks: Option<Arc<Mutex<Vec<String>>>>,
        reloads: Option<Arc<std::sync::atomic::AtomicUsize>>,
    }

    struct CachedEnvConsumer(Mutex<String>);

    impl host_api::EnvReloadConsumer for CachedEnvConsumer {
        fn reload_env(&self) -> bool {
            *self.0.lock().unwrap() = std::env::var("WATCHED_ACTIVE_SECRET").unwrap();
            true
        }
    }

    impl Tracker for StaticTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn reload_secrets(&self) -> bool {
            if let Some(reloads) = &self.reloads {
                reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            true
        }

        fn fetch_states(&self, ids: &[String]) -> Result<Vec<Issue>> {
            Ok(ids
                .iter()
                .filter(|id| id.as_str() == self.issue.identifier)
                .map(|_| self.issue.clone())
                .collect())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, id: &str) -> Result<Option<Issue>> {
            if id == self.issue.identifier {
                Ok(Some(self.issue.clone()))
            } else {
                Ok(None)
            }
        }

        fn park_issue_needs_human(&self, _issue: &Issue, comment: &str) -> Result<()> {
            if let Some(parks) = &self.parks {
                parks.lock().unwrap().push(comment.to_string());
            }
            Ok(())
        }
    }

    struct ErrorTracker;

    impl Tracker for ErrorTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_states(&self, _ids: &[String]) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, _id: &str) -> Result<Option<Issue>> {
            anyhow::bail!("transient tracker failure")
        }
    }

    struct MissingTracker;

    impl Tracker for MissingTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_states(&self, _ids: &[String]) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, _id: &str) -> Result<Option<Issue>> {
            Ok(None)
        }
    }

    /// Tracker whose single issue's state can be flipped mid-test (e.g. to a
    /// terminal state) so the turn loop observes a state change at a boundary.
    struct MutableTracker {
        issue: Mutex<Issue>,
    }

    impl MutableTracker {
        fn new(issue: Issue) -> Self {
            Self {
                issue: Mutex::new(issue),
            }
        }

        fn set_state(&self, state: &str) {
            self.issue.lock().unwrap().state = state.to_string();
        }
    }

    impl Tracker for MutableTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_states(&self, _ids: &[String]) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, id: &str) -> Result<Option<Issue>> {
            let issue = self.issue.lock().unwrap();
            if id == issue.identifier || id == issue.id {
                Ok(Some(issue.clone()))
            } else {
                Ok(None)
            }
        }
    }

    struct CandidateTracker {
        issue: Issue,
        parks: Arc<Mutex<Vec<String>>>,
        park_ok: bool,
    }

    impl Tracker for CandidateTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            Ok(vec![self.issue.clone()])
        }

        fn fetch_states(&self, ids: &[String]) -> Result<Vec<Issue>> {
            Ok(ids
                .iter()
                .filter(|id| id.as_str() == self.issue.identifier || id.as_str() == self.issue.id)
                .map(|_| self.issue.clone())
                .collect())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, id: &str) -> Result<Option<Issue>> {
            if id == self.issue.identifier || id == self.issue.id {
                Ok(Some(self.issue.clone()))
            } else {
                Ok(None)
            }
        }

        fn park_issue_needs_human(&self, _issue: &Issue, comment: &str) -> Result<()> {
            if !self.park_ok {
                anyhow::bail!("simulated parking failure");
            }
            self.parks.lock().unwrap().push(comment.to_string());
            Ok(())
        }
    }

    fn test_agent_config() -> AgentConfig {
        AgentConfig {
            id: "test-agent".to_string(),
            name: "Test Agent".to_string(),
            runner: RunnerConfig {
                use_: "fake".to_string(),
                command: "fake".to_string(),
                model: None,
                provider: None,
                thinking: None,
                max_run_timeout_ms: 1000,
                stall_timeout_ms: 300_000,
                max_turns: 20,
                max_tool_calls: None,
                context_window: None,
            },
            hitl: HitlConfig::default(),
            dashboard: DashboardConfig {
                bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 7878,
                webhook_secret: None,
            },
            foreground: "logs".to_string(),
            providers: Default::default(),
            extensions: Default::default(),
            system_files: None,
            reflect: None,
            sandboxed: false,
        }
    }

    /// Serialize the identity/host-only agent.yaml (no loop config, which lives
    /// in WORKFLOW.md now).
    fn write_agent_yaml(root: &Path, cfg: &AgentConfig) {
        let dashboard_secret = cfg
            .dashboard
            .webhook_secret
            .as_ref()
            .map(|secret| format!("  webhook_secret: {secret}\n"))
            .unwrap_or_default();
        let runner_model = cfg
            .runner
            .model
            .as_ref()
            .map(|model| format!("  model: {model}\n"))
            .unwrap_or_default();
        let runner_provider = cfg
            .runner
            .provider
            .as_ref()
            .map(|provider| format!("  provider: {provider}\n"))
            .unwrap_or_default();
        let runner_thinking = cfg
            .runner
            .thinking
            .as_ref()
            .map(|thinking| format!("  thinking: {thinking}\n"))
            .unwrap_or_default();
        let yaml = format!(
            "\
id: {}
name: {}
foreground: {}
runner:
  use: {}
  command: {}
{}{}{}
  max_run_timeout_ms: {}
  stall_timeout_ms: {}
  max_turns: {}
dashboard:
  bind: {}
  port: {}
{}",
            cfg.id,
            cfg.name,
            cfg.foreground,
            cfg.runner.use_,
            cfg.runner.command,
            runner_model,
            runner_provider,
            runner_thinking,
            cfg.runner.max_run_timeout_ms,
            cfg.runner.stall_timeout_ms,
            cfg.runner.max_turns,
            cfg.dashboard.bind,
            cfg.dashboard.port,
            dashboard_secret,
        );
        std::fs::write(root.join("agent.yaml"), yaml).unwrap();
    }

    #[tokio::test]
    async fn tick_reloads_agent_yaml_live_runner_fields() {
        let temp = TempDir::new().unwrap();
        write_workflow_md(temp.path(), "Do {{ issue.title }}");
        let mut agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: None,
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let mut orchestrator = Orchestrator::new(
            agent_cfg.clone(),
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        // Loop timing comes from WORKFLOW.md (unchanged); runner fields are the
        // live-reloadable agent.yaml surface.
        agent_cfg.runner.max_run_timeout_ms = 777;
        agent_cfg.runner.stall_timeout_ms = 888;
        write_agent_yaml(temp.path(), &agent_cfg);
        orchestrator.agent_config_reloader.mark_stale_for_test();

        orchestrator.tick().await;

        assert_eq!(orchestrator.effective_cfg.max_run_timeout_ms, 777);
        assert_eq!(orchestrator.effective_cfg.stall_timeout_ms, 888);
        assert_eq!(orchestrator.effective_cfg.poll_interval_ms, 100);
        assert_eq!(orchestrator.next_poll_delay(), Duration::from_millis(100));
    }

    #[tokio::test]
    async fn control_reload_secrets_rereads_env_and_swaps_tracker() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();
        // A .env with one file-loaded key. Reload should report it and swap the
        // tracker token without touching genuine process env.
        std::env::remove_var("RELOAD_CTRL_KEY");
        std::fs::write(temp.path().join(".env"), "RELOAD_CTRL_KEY=first\n").unwrap();
        // Prime the file-loaded-key registry so reload knows it owns this key.
        crate::dotenv::load_agent_env(temp.path()).unwrap();

        let agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: Some(Arc::clone(&reloads)),
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        // Rotate the value on disk, then trigger the control-path reload.
        std::fs::write(temp.path().join(".env"), "RELOAD_CTRL_KEY=second\n").unwrap();
        let reply = orchestrator.control_reload_secrets();

        assert!(reply.ok, "reload reply not ok: {}", reply.message);
        // Tracker swap was invoked exactly once via the single writer.
        assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The file-loaded key was refreshed in-process; no secret value leaks
        // into the reply message (only names/counts).
        assert_eq!(std::env::var("RELOAD_CTRL_KEY").unwrap(), "second");
        assert!(reply.message.contains("tracker token updated"));
        assert!(!reply.message.contains("second"));

        std::env::remove_var("RELOAD_CTRL_KEY");
    }

    #[tokio::test]
    async fn watched_env_reload_keeps_active_run_state() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();
        std::env::remove_var("WATCHED_ACTIVE_SECRET");
        std::fs::write(temp.path().join(".env"), "WATCHED_ACTIVE_SECRET=old\n").unwrap();
        crate::dotenv::load_agent_env(temp.path()).unwrap();
        let agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(StaticTracker {
            issue: active_issue.clone(),
            parks: None,
            reloads: Some(Arc::clone(&reloads)),
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let consumers = Arc::new(host_api::EnvReloadConsumers::default());
        let cached = Arc::new(CachedEnvConsumer(Mutex::new("old".to_string())));
        consumers.register(cached.clone());
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        )
        .with_env_reload_consumers(consumers);
        let started_at = Utc::now();
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(pending_handle_for_test(42, ExitKind::Normal)),
            attempt: 2,
            turns_used: 0,
            run_id: "active-run".to_string(),
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        std::fs::write(temp.path().join(".env"), "WATCHED_ACTIVE_SECRET=new\n").unwrap();

        orchestrator.tick().await;

        assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(*cached.0.lock().unwrap(), "new");
        assert_eq!(orchestrator.slots.len(), 1);
        assert_eq!(orchestrator.slots[0].run_id, "active-run");
        assert_eq!(orchestrator.slots[0].attempt, 2);
        assert!(!orchestrator.slots[0].handle.as_ref().unwrap().is_finished());
        assert!(orchestrator.retries.is_empty());
        assert!(state.history.snapshot().is_empty());
        std::env::remove_var("WATCHED_ACTIVE_SECRET");
    }

    #[tokio::test]
    async fn malformed_agent_yaml_keeps_last_good_config() {
        let temp = TempDir::new().unwrap();
        write_workflow_md(temp.path(), "Do {{ issue.title }}");
        let agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: None,
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        std::fs::write(temp.path().join("agent.yaml"), "runner: [").unwrap();
        orchestrator.agent_config_reloader.mark_stale_for_test();

        orchestrator.tick().await;

        assert_eq!(orchestrator.effective_cfg.poll_interval_ms, 100);
        assert_eq!(orchestrator.next_poll_delay(), Duration::from_millis(100));
    }

    #[tokio::test]
    async fn unknown_runner_in_agent_yaml_reverts_runner_but_keeps_other_live_fields() {
        let temp = TempDir::new().unwrap();
        write_workflow_md(temp.path(), "Do {{ issue.title }}");
        let mut agent_cfg = test_agent_config();
        agent_cfg.runner.model = Some("old-model".to_string());
        agent_cfg.runner.provider = Some("old-provider".to_string());
        agent_cfg.runner.max_run_timeout_ms = 111;
        agent_cfg.runner.stall_timeout_ms = 222;
        agent_cfg.runner.max_turns = 3;
        write_agent_yaml(temp.path(), &agent_cfg);

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: None,
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let mut orchestrator = Orchestrator::new(
            agent_cfg.clone(),
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        agent_cfg.runner.use_ = "missing-runner".to_string();
        agent_cfg.runner.model = Some("new-model".to_string());
        agent_cfg.runner.provider = Some("new-provider".to_string());
        agent_cfg.runner.max_run_timeout_ms = 555;
        agent_cfg.runner.stall_timeout_ms = 666;
        agent_cfg.runner.max_turns = 7;
        write_agent_yaml(temp.path(), &agent_cfg);
        orchestrator.agent_config_reloader.mark_stale_for_test();

        orchestrator.tick().await;

        assert_eq!(orchestrator.effective_cfg.runner_kind, "fake");
        assert_eq!(
            orchestrator.effective_cfg.model.as_deref(),
            Some("old-model")
        );
        assert_eq!(
            orchestrator.effective_cfg.provider.as_deref(),
            Some("old-provider")
        );
        assert_eq!(orchestrator.effective_cfg.max_run_timeout_ms, 111);
        assert_eq!(orchestrator.effective_cfg.stall_timeout_ms, 222);
        assert_eq!(orchestrator.effective_cfg.max_turns, 3);
        assert_eq!(orchestrator.agent_cfg.runner.use_, "fake");
        // Loop timing stays sourced from WORKFLOW.md across the reload.
        assert_eq!(orchestrator.effective_cfg.poll_interval_ms, 100);
    }

    #[tokio::test]
    async fn boot_only_agent_yaml_fields_are_frozen() {
        let temp = TempDir::new().unwrap();
        write_workflow_md(temp.path(), "Do {{ issue.title }}");
        let mut agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: None,
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let mut orchestrator = Orchestrator::new(
            agent_cfg.clone(),
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        agent_cfg.id = "new-id".to_string();
        agent_cfg.name = "New Name".to_string();
        agent_cfg.foreground = "orchestrator".to_string();
        agent_cfg.dashboard.port = 9999;
        agent_cfg.dashboard.webhook_secret = Some("rotated".to_string());
        write_agent_yaml(temp.path(), &agent_cfg);
        orchestrator.agent_config_reloader.mark_stale_for_test();

        orchestrator.tick().await;

        assert_eq!(orchestrator.agent_cfg.id, "test-agent");
        assert_eq!(orchestrator.agent_cfg.name, "Test Agent");
        assert_eq!(orchestrator.agent_cfg.foreground, "logs");
        // workspace_root comes from WORKFLOW.md frontmatter, unchanged here.
        assert_eq!(
            orchestrator.effective_cfg.workspace_root,
            Path::new("workspaces")
        );
        assert_eq!(orchestrator.effective_cfg.dashboard_port, 7878);
        assert_eq!(orchestrator.effective_cfg.webhook_secret, None);
    }

    /// WORKFLOW.md is the sole source of loop timing: an agent.yaml reload
    /// (here a runner field) leaves the frontmatter-sourced poll interval intact.
    #[tokio::test]
    async fn workflow_frontmatter_polling_survives_agent_yaml_reload() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("WORKFLOW.md"),
            "---\ntracker:\n  kind: files\n  path: issues\n  active_states: [todo]\n  terminal_states: [done]\npolling:\n  interval_ms: 222\nworkspace:\n  root: workspaces\n---\nDo {{ issue.title }}",
        )
        .unwrap();
        let mut agent_cfg = test_agent_config();
        write_agent_yaml(temp.path(), &agent_cfg);

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let tracker = Arc::new(StaticTracker {
            issue: issue("ISSUE-1", None, None),
            parks: None,
            reloads: None,
        });
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let effective_cfg =
            EffectiveLoopConfig::resolve(&agent_cfg, &prompt.snapshot().frontmatter);
        let mut orchestrator = Orchestrator::new(
            agent_cfg.clone(),
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        agent_cfg.runner.max_run_timeout_ms = 999;
        write_agent_yaml(temp.path(), &agent_cfg);
        orchestrator.agent_config_reloader.mark_stale_for_test();

        orchestrator.tick().await;

        assert_eq!(orchestrator.agent_cfg.runner.max_run_timeout_ms, 999);
        assert_eq!(orchestrator.effective_cfg.poll_interval_ms, 222);
    }

    #[tokio::test]
    async fn abnormal_exit_with_needs_human_state_releases_without_retry() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let mut needs_issue = issue("ISSUE-1", None, None);
        needs_issue.state = "needs_human".to_string();
        let tracker = Arc::new(StaticTracker {
            issue: needs_issue.clone(),
            parks: None,
            reloads: None,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.needs_human = Some("needs_human".to_string());

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&needs_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &needs_issue.id,
                issue_identifier: &needs_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        let claim_id = store
            .insert_claim(&NewClaim {
                run_id: &run_id,
                issue_id: &needs_issue.id,
                issue_identifier: &needs_issue.identifier,
                worker_id: "orchestrator",
                claimed_at: started_at,
            })
            .ok();
        orchestrator.slots.push(RunSlot {
            identifier: needs_issue.identifier.clone(),
            issue: needs_issue,
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(42, ExitKind::Abnormal(Some(17)))),
            attempt: 1,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert!(orchestrator.retries.is_empty());
        let history = state.history.snapshot();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].identifier, "ISSUE-1");
        assert_eq!(history[0].status, RunStatus::NeedsHuman);
        assert_eq!(history[0].note, "needs-human after abnormal exit");
        assert_eq!(store.claim_release_count_for_run(&run_id).unwrap(), (1, 1));
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert_eq!(runs[0].outcome.as_deref(), Some("needs_human"));
        assert_eq!(runs[0].exit_code, Some(17));
    }

    #[tokio::test]
    async fn abnormal_exit_without_needs_human_config_and_missing_tracker_state_retries() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MissingTracker);
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.needs_human = None;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(42, ExitKind::Abnormal(None))),
            attempt: 1,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert_eq!(orchestrator.retries.len(), 1);
        assert_eq!(orchestrator.retries[0].identifier, "ISSUE-1");
        assert_eq!(orchestrator.retries[0].attempt, 2);
        assert!(!orchestrator.retries[0].continuation);
        assert!(state.history.snapshot().is_empty());
        let run = store.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.outcome.as_deref(), Some("RetryQueued"));
        assert_eq!(run.exit_code, None);
        assert!(run.finished_at.is_some());
        assert!(!run.process_alive);
    }

    #[tokio::test]
    async fn normal_exit_still_active_records_completed_without_parking() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(StaticTracker {
            issue: active_issue.clone(),
            parks: Some(Arc::clone(&parks)),
            reloads: None,
        });
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue.clone(),
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(42, ExitKind::Normal)),
            attempt: 0,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert_eq!(orchestrator.retries.len(), 1);
        assert!(parks.lock().unwrap().is_empty());
        assert_eq!(
            store
                .consecutive_completed_runs(&active_issue.id, 10)
                .unwrap(),
            1
        );
        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::Succeeded);
    }

    #[tokio::test]
    async fn turn_timeout_records_interrupted_without_retry() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MissingTracker);
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(
                42,
                ExitKind::Interrupted {
                    reason: "turn_timeout",
                },
            )),
            attempt: 1,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert!(orchestrator.retries.is_empty());
        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::Interrupted);
        assert_eq!(history[0].note, "turn_timeout");
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert_eq!(runs[0].outcome.as_deref(), Some("interrupted"));
    }

    #[tokio::test]
    async fn stale_last_event_records_stalled_and_releases_claim() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(StaticTracker {
            issue: active_issue.clone(),
            parks: Some(Arc::clone(&parks)),
            reloads: None,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.stall_timeout_ms = 1;
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let stale_at = started_at - chrono::Duration::seconds(10);
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        let claim_id = store
            .insert_claim(&NewClaim {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                worker_id: "orchestrator",
                claimed_at: started_at,
            })
            .ok();
        orchestrator.claims.insert(active_issue.id.clone());
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(pending_handle_for_test(
                42,
                ExitKind::Interrupted { reason: "stalled" },
            )),
            attempt: 0,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id,
            last_event_at: Arc::new(Mutex::new(stale_at)),
        });

        orchestrator.reconcile().await;

        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::Stalled);
        assert!(orchestrator.claims.is_empty());
        assert_eq!(store.claim_release_count_for_run(&run_id).unwrap(), (1, 1));
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert_eq!(runs[0].outcome.as_deref(), Some("stalled"));
        let parked = parks.lock().unwrap();
        assert_eq!(parked.len(), 1);
        assert!(parked[0].contains("stalled no runner events"));
    }

    #[tokio::test]
    async fn abnormal_exit_with_needs_human_config_and_different_tracker_state_retries() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(StaticTracker {
            issue: active_issue.clone(),
            parks: Some(Arc::clone(&parks)),
            reloads: None,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.needs_human = Some("stuck".to_string());

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(42, ExitKind::Abnormal(None))),
            attempt: 1,
            turns_used: 0,
            run_id,
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert_eq!(orchestrator.retries.len(), 1);
        assert_eq!(orchestrator.retries[0].identifier, "ISSUE-1");
        assert_eq!(orchestrator.retries[0].attempt, 2);
        assert!(!orchestrator.retries[0].continuation);
        assert!(state.history.snapshot().is_empty());
        assert!(parks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn abnormal_exit_at_retry_cap_parks_issue_needs_human() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(StaticTracker {
            issue: active_issue.clone(),
            parks: Some(Arc::clone(&parks)),
            reloads: None,
        });
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );
        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue,
            workspace: "workspace".to_string(),
            handle: Some(finished_handle_for_test(42, ExitKind::Abnormal(Some(1)))),
            attempt: 3,
            turns_used: 0,
            run_id,
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        tokio::task::yield_now().await;

        orchestrator.collect_finished().await;

        assert!(orchestrator.retries.is_empty());
        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::Failed);
        let parked = parks.lock().unwrap();
        assert_eq!(parked.len(), 1);
        assert!(parked[0].contains("worker error; retries exhausted"));
    }

    #[tokio::test]
    async fn dispatch_parks_when_completed_active_run_barrier_reached() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks: Arc::clone(&parks),
            park_ok: true,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.max_active_runs = 2;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        for idx in 0..2 {
            let started_at = Utc::now() + chrono::Duration::milliseconds(idx);
            let run_id = format!("ISSUE-1-completed-{idx}");
            store
                .insert_run(&NewRun {
                    run_id: &run_id,
                    issue_id: &active_issue.id,
                    issue_identifier: &active_issue.identifier,
                    workspace: "workspace",
                    profile_json: None,
                    workflow_path: None,
                    workflow_sha: None,
                    pid: 42,
                    worker_id: None,
                    started_at,
                    runner: None,
                    model: None,
                    provider: None,
                    thinking: None,
                })
                .unwrap();
            store
                .finish_run(
                    &run_id,
                    &RunFinish {
                        outcome: RunStatus::Succeeded,
                        exit_code: Some(0),
                        finished_at: started_at,
                    },
                )
                .unwrap();
            store
                .insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &active_issue.identifier,
                    kind: "lifecycle",
                    payload: ACTIVE_CONTINUATION_EVENT,
                    ts: started_at,
                })
                .unwrap();
        }
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        orchestrator
            .dispatch(std::slice::from_ref(&active_issue))
            .await;

        assert!(orchestrator.slots.is_empty());
        let parked = parks.lock().unwrap();
        assert_eq!(parked.len(), 1);
        assert!(parked[0].contains("too many consecutive completed runs"));
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert!(runs
            .iter()
            .any(|run| run.outcome.as_deref() == Some("park_barrier")));
        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::ParkBarrier);
    }

    #[tokio::test]
    async fn failed_barrier_parking_write_does_not_record_park_barrier() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks: Arc::clone(&parks),
            park_ok: false,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.max_active_runs = 1;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let started_at = Utc::now();
        store
            .insert_run(&NewRun {
                run_id: "ISSUE-1-completed",
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        store
            .finish_run(
                "ISSUE-1-completed",
                &RunFinish {
                    outcome: RunStatus::Succeeded,
                    exit_code: Some(0),
                    finished_at: started_at,
                },
            )
            .unwrap();
        store
            .insert_event(&NewEvent {
                run_id: Some("ISSUE-1-completed"),
                issue_identifier: &active_issue.identifier,
                kind: "lifecycle",
                payload: ACTIVE_CONTINUATION_EVENT,
                ts: started_at,
            })
            .unwrap();
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        orchestrator
            .dispatch(std::slice::from_ref(&active_issue))
            .await;

        assert!(orchestrator.slots.is_empty());
        assert!(parks.lock().unwrap().is_empty());
        assert_eq!(
            store
                .consecutive_completed_runs(&active_issue.id, 10)
                .unwrap(),
            1
        );
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert!(!runs
            .iter()
            .any(|run| run.outcome.as_deref() == Some("park_barrier")));
        assert!(state.history.snapshot().is_empty());
    }

    #[test]
    fn sort_priority_null_last_then_created_then_id() {
        let mut v = vec![
            issue("C", None, Some(100)),
            issue("B", Some(2), Some(50)),
            issue("A", Some(2), Some(10)),
            issue("D", Some(1), None),
        ];
        sort_candidates(&mut v);
        let order: Vec<&str> = v.iter().map(|i| i.identifier.as_str()).collect();
        assert_eq!(order, vec!["D", "A", "B", "C"]);
    }

    #[test]
    fn backoff_grows_then_caps() {
        // formula: min(retry_backoff_ms * 2^attempt, 30min)
        assert_eq!(backoff(30_000, 1), Duration::from_secs(60));
        assert_eq!(backoff(30_000, 2), Duration::from_secs(120));
        assert_eq!(backoff(30_000, 3), Duration::from_secs(240));
        assert_eq!(backoff(30_000, 7), Duration::from_secs(30 * 60));
        assert_eq!(backoff(u64::MAX, 64), BACKOFF_CAP);
    }

    #[tokio::test]
    async fn retained_snapshot_late_subscriber_gets_current_state() {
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

        OrchestratorExtension::default()
            .register(&mut ctx)
            .await
            .unwrap();
        let mut snapshot = orchestrator_api::RunSnapshot::empty();
        snapshot.agent.id = "agent-a".to_string();
        snapshot.version = 7;
        ctx.bus
            .publish(orchestrator_api::RUN_SNAPSHOT_TOPIC, snapshot)
            .unwrap();

        let late = ctx
            .bus
            .subscribe_retained::<orchestrator_api::RunSnapshot>(
                orchestrator_api::RUN_SNAPSHOT_TOPIC,
            )
            .unwrap();
        assert_eq!(late.borrow().agent.id, "agent-a");
        assert_eq!(late.borrow().version, 7);
    }

    fn test_config(command: String) -> AgentConfig {
        AgentConfig {
            id: "test-agent".to_string(),
            name: "Test Agent".to_string(),
            runner: RunnerConfig {
                use_: "fake".to_string(),
                command,
                model: None,
                provider: None,
                thinking: None,
                max_run_timeout_ms: 30_000,
                stall_timeout_ms: 300_000,
                max_turns: 20,
                max_tool_calls: None,
                context_window: None,
            },
            hitl: HitlConfig::default(),
            dashboard: DashboardConfig {
                bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                webhook_secret: None,
            },
            foreground: "logs".to_string(),
            providers: Default::default(),
            extensions: Default::default(),
            system_files: None,
            reflect: None,
            sandboxed: false,
        }
    }

    /// Frontmatter for `test_config`-based dispatch tests: fast retry cadence
    /// (max_retries 1, 10ms backoff) matching the retired agent.yaml trio.
    fn test_config_frontmatter() -> WorkflowFrontmatter {
        parse_workflow_md(
            "---\ntracker:\n  kind: files\n  path: issues\n  active_states: [todo]\n  terminal_states: [done]\npolling:\n  interval_ms: 10\n  max_concurrent: 1\n  max_retries: 1\n  retry_backoff_ms: 10\nworkspace:\n  root: workspaces\n---\n",
        )
        .unwrap()
        .frontmatter
    }

    fn test_state(store: Arc<Store>) -> (AppState, mpsc::UnboundedReceiver<ControlMsg>) {
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: "/tmp/test-agent".to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            store,
            Vec::new(),
        );
        (state, control_rx)
    }

    #[tokio::test]
    async fn control_and_shutdown_lifecycle_events_are_queryable() {
        let dir = tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let cfg = test_config("/usr/bin/true".to_string());
        let root = dir.path().canonicalize().unwrap();
        let paths = AgentPaths::new(root.clone());
        let tracker = Arc::new(FileTracker::new(
            root.join("issues"),
            vec!["todo".to_string()],
            vec!["done".to_string()],
        ));
        std::fs::write(root.join("WORKFLOW.md"), "noop").unwrap();
        let prompt = PromptRenderer::load(&root.join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&cfg, &test_config_frontmatter());
        let mut orch = Orchestrator::new(
            cfg,
            paths,
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        orch.handle_control(ControlMsg::Pause).await;
        orch.handle_control(ControlMsg::Resume).await;
        store
            .insert_event(&NewEvent {
                run_id: None,
                issue_identifier: "-",
                kind: "lifecycle",
                payload: "shutdown signal received, stopping",
                ts: Utc::now(),
            })
            .unwrap();

        let events = store.list_events_since("-", 0, 10).unwrap();
        let payloads: Vec<&str> = events.iter().map(|ev| ev.payload.as_str()).collect();
        assert!(payloads.contains(&"control paused"));
        assert!(payloads.contains(&"control resumed"));
        assert!(payloads.contains(&"shutdown signal received, stopping"));
    }

    #[tokio::test]
    async fn snapshot_carries_non_default_workflow_label() {
        let dir = tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("store.db")).unwrap());
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: "/tmp/test-agent".to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: Some("triage".to_string()),
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let cfg = test_config("/usr/bin/true".to_string());
        let root = dir.path().canonicalize().unwrap();
        let workflow_root = root.join("wf-a");
        std::fs::create_dir_all(&workflow_root).unwrap();
        std::fs::write(workflow_root.join("WORKFLOW.md"), "noop").unwrap();
        let paths = AgentPaths::with_workflow(
            root.clone(),
            workflow_root.clone(),
            root.join("workflows")
                .join(workflow_key(&workflow_root.join("WORKFLOW.md"))),
        );
        let tracker = Arc::new(FileTracker::new(
            workflow_root.join("issues"),
            vec!["todo".to_string()],
            vec!["done".to_string()],
        ));
        let prompt = PromptRenderer::load(&workflow_root.join("WORKFLOW.md")).unwrap();
        let effective_cfg = EffectiveLoopConfig::resolve(&cfg, &test_config_frontmatter());
        let orch = Orchestrator::new(
            cfg,
            paths,
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        let snapshot = orch.snapshot().await;
        assert_eq!(snapshot.agent.workflow.as_deref(), Some("triage"));
    }

    #[tokio::test]
    async fn orchestrator_dispatch_heartbeats_and_releases_claim() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let issues = root.join("issues");
        let workspaces = root.join("workspaces");
        std::fs::create_dir_all(&issues).unwrap();
        std::fs::create_dir_all(&workspaces).unwrap();
        std::fs::write(
            issues.join("ALG-173.md"),
            "---\nid: alg-173\nidentifier: ALG-173\ntitle: SQLite persistence\nstate: todo\npriority: 1\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(root.join("WORKFLOW.md"), "Work on {{ issue.identifier }}").unwrap();

        let runner = root.join("sleep-runner.sh");
        std::fs::write(&runner, "#!/bin/sh\nsleep 5\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&runner).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&runner, perms).unwrap();
        }

        let store = Arc::new(Store::open(&root.join("data/store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let cfg = test_config(runner.display().to_string());
        let tracker = Arc::new(FileTracker::new(
            issues.clone(),
            vec!["todo".to_string()],
            vec!["done".to_string()],
        ));
        let prompt = PromptRenderer::load(&root.join("WORKFLOW.md")).unwrap();
        let paths = AgentPaths::new(root.clone());
        let effective_cfg = EffectiveLoopConfig::resolve(&cfg, &test_config_frontmatter());
        let mut orch = Orchestrator::new(
            cfg,
            paths,
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        orch.tick().await;
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let run_id = runs[0].run_id.clone();
        orch.tick().await;
        assert!(
            store.heartbeat_count_for_run(&run_id).unwrap() >= 1,
            "the next tick should heartbeat the live run before reconciliation"
        );

        std::fs::write(
            issues.join("ALG-173.md"),
            "---\nid: alg-173\nidentifier: ALG-173\ntitle: SQLite persistence\nstate: done\npriority: 1\n---\nbody\n",
        )
        .unwrap();
        orch.tick().await;

        let (claims, released) = store.claim_release_count_for_run(&run_id).unwrap();
        assert_eq!(claims, 1);
        assert_eq!(released, 1);
    }

    // ---------------------------------------------------------------------------
    // poll_candidates called once per tick
    // ---------------------------------------------------------------------------

    struct ScriptedPollTracker {
        polls: Mutex<std::collections::VecDeque<Result<Vec<Issue>>>>,
    }

    impl Tracker for ScriptedPollTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            self.polls
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted poll")
        }

        fn fetch_states(&self, _ids: &[String]) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }

        fn fetch_one(&self, _id: &str) -> Result<Option<Issue>> {
            Ok(Some(issue("AUTH-1", None, None)))
        }
    }

    #[derive(Clone, Default)]
    struct PollLogOutput(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for PollLogOutput {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    async fn run_poll_script(polls: Vec<Result<Vec<Issue>>>) -> Vec<String> {
        let output = PollLogOutput::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let temp = TempDir::new().unwrap();
        // A rendering failure creates a due retry through ordinary dispatch.
        std::fs::write(temp.path().join("WORKFLOW.md"), "{{ issue.missing }}").unwrap();
        let cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&cfg, &test_frontmatter());
        effective_cfg.retry_backoff_ms = 0;
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(store);
        let mut bus = host_api::EventBus::new();
        bus.register_retained(RUN_SNAPSHOT_TOPIC, RunSnapshot::empty())
            .unwrap();
        let bus = Arc::new(bus);
        let mut snapshots = bus
            .subscribe_retained::<RunSnapshot>(RUN_SNAPSHOT_TOPIC)
            .unwrap();
        let tick_count = polls.len();
        let tracker = Arc::new(ScriptedPollTracker {
            polls: Mutex::new(polls.into()),
        });
        let mut orchestrator = Orchestrator::new(
            cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap(),
            effective_cfg,
            state,
            control_rx,
        )
        .with_snapshot_bus(bus);
        for _ in 0..tick_count {
            orchestrator.tick().await;
            assert!(
                snapshots.has_changed().unwrap(),
                "every tick publishes a snapshot"
            );
            snapshots.borrow_and_update();
        }
        let bytes = output.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn run_poll_auth_test_in_subprocess(test_name: &str) -> bool {
        const SENTINEL: &str = "DAR_TEST_POLL_AUTH_SUBPROCESS";
        if std::env::var(SENTINEL).as_deref() == Ok(test_name) {
            return false;
        }
        // Tracing callsite interest is process-global, even with a thread-local subscriber.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env(SENTINEL, test_name)
            .output()
            .unwrap();
        assert!(output.status.success(), "subprocess failed: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"));
        true
    }

    #[tokio::test]
    async fn poll_auth_outages_warn_once_and_recover_without_stopping_ticks() {
        if run_poll_auth_test_in_subprocess(
            "tests::poll_auth_outages_warn_once_and_recover_without_stopping_ticks",
        ) {
            return;
        }
        let logs = run_poll_script(vec![
            Err(anyhow::anyhow!("another service returned HTTP 401")),
            Ok(vec![issue("AUTH-1", None, None)]),
            Err(anyhow::anyhow!("Linear API returned HTTP 401").context("poll failed")),
            Err(anyhow::anyhow!(
                "Linear API returned HTTP 401 after retry: Unauthorized"
            )),
            Err(anyhow::anyhow!("network unavailable")),
            Err(anyhow::anyhow!("Linear API returned HTTP 401")),
            Ok(Vec::new()),
            Ok(Vec::new()),
            Err(anyhow::anyhow!("Linear API returned HTTP 401")),
            Ok(Vec::new()),
        ])
        .await;
        let transitions: Vec<_> = logs
            .iter()
            .filter(|line| {
                line.contains("event=tracker_auth_failed")
                    || line.contains("event=tracker_auth_recovered")
            })
            .map(|line| {
                if line.contains("WARN") {
                    "failed"
                } else {
                    "recovered"
                }
            })
            .collect();
        assert_eq!(transitions, ["failed", "recovered", "failed", "recovered"]);
        assert!(logs
            .iter()
            .filter(|line| line.contains("event=tracker_auth_recovered"))
            .all(|line| line.contains("INFO")));
        let poll_errors: Vec<_> = logs
            .iter()
            .filter(|line| line.contains("event=poll_error"))
            .collect();
        assert_eq!(poll_errors.len(), 6);
        assert!(poll_errors.iter().all(|line| line.contains("INFO")));
        assert!(
            logs.iter().any(
                |line| line.contains("event=dispatch") && line.contains("from retry attempt=1")
            ),
            "due retries still dispatch when polling fails"
        );
    }

    #[tokio::test]
    async fn poll_auth_outage_on_first_tick_warns_once() {
        if run_poll_auth_test_in_subprocess("tests::poll_auth_outage_on_first_tick_warns_once") {
            return;
        }
        let logs = run_poll_script(vec![
            Err(anyhow::anyhow!("Linear API returned HTTP 401")),
            Err(anyhow::anyhow!("Linear API returned HTTP 401")),
        ])
        .await;
        let warnings: Vec<_> = logs
            .iter()
            .filter(|line| line.contains("event=tracker_auth_failed"))
            .collect();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("WARN"));
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains("event=poll_error") && line.contains("INFO"))
                .count(),
            2
        );
        assert!(!logs
            .iter()
            .any(|line| line.contains("event=tracker_auth_recovered")));
    }

    struct CountingTracker {
        poll_count: Arc<std::sync::atomic::AtomicU32>,
    }

    impl Tracker for CountingTracker {
        fn poll_candidates(&self) -> Result<Vec<Issue>> {
            self.poll_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn fetch_states(&self, _ids: &[String]) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }
        fn fetch_terminal(&self) -> Result<Vec<Issue>> {
            Ok(Vec::new())
        }
        fn fetch_one(&self, _id: &str) -> Result<Option<Issue>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn poll_candidates_called_once_per_tick() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let poll_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let tracker = Arc::new(CountingTracker {
            poll_count: Arc::clone(&poll_count),
        });
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );

        orchestrator.tick().await;
        assert_eq!(
            poll_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "poll_candidates must be called exactly once per tick"
        );

        orchestrator.tick().await;
        assert_eq!(
            poll_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "poll_candidates must be called exactly once per tick (second tick)"
        );
    }

    #[tokio::test]
    async fn startup_banner_is_published_retained_after_the_first_tick() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let mut bus = host_api::EventBus::new();
        bus.register_retained::<Option<host_api::LogEvent>>(host_api::STARTUP_BANNER_TOPIC, None)
            .unwrap();
        let bus = Arc::new(bus);
        let mut banner = bus
            .subscribe_retained::<Option<host_api::LogEvent>>(host_api::STARTUP_BANNER_TOPIC)
            .unwrap();

        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            Arc::new(MissingTracker),
            prompt,
            effective_cfg,
            state,
            control_rx,
        )
        .with_snapshot_bus(Arc::clone(&bus))
        .with_startup_banner("dar running; dashboard on http://127.0.0.1:7878/".to_string());

        assert!(banner.borrow().is_none(), "no banner before run started");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(orchestrator.run(shutdown_rx));

        banner.changed().await.unwrap();
        let event = banner.borrow().clone().expect("banner retained");
        assert_eq!(event.level, "INFO");
        assert_eq!(event.target, "issue=- event=startup");
        assert_eq!(
            event.message,
            "dar running; dashboard on http://127.0.0.1:7878/"
        );

        shutdown_tx.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn lifecycle_hook_scrubs_dotenv_loaded_keys() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join(".env"),
            "DAR_TEST_BEFORE_REMOVE_SECRET=file\n",
        )
        .unwrap();
        std::env::remove_var("DAR_TEST_BEFORE_REMOVE_SECRET");
        crate::dotenv::load_agent_env(temp.path()).unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let mut effective_cfg =
            EffectiveLoopConfig::resolve(&test_agent_config(), &test_frontmatter());
        effective_cfg.hooks.before_remove =
            Some("test -z \"${DAR_TEST_BEFORE_REMOVE_SECRET:-}\"".into());
        let (orchestrator, _state, _harness, _store, run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        orchestrator
            .run_lifecycle_hook("before_remove", &active_issue, &workspace, &run_id)
            .await
            .unwrap();

        std::env::remove_var("DAR_TEST_BEFORE_REMOVE_SECRET");
    }

    #[tokio::test]
    async fn lifecycle_hook_times_out() {
        let temp = TempDir::new().unwrap();
        let pid_file = temp.path().join("hook.pid");
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let mut effective_cfg =
            EffectiveLoopConfig::resolve(&test_agent_config(), &test_frontmatter());
        effective_cfg.hooks.before_remove =
            Some(format!("echo $$ > {}; exec sleep 30", pid_file.display()));
        effective_cfg.hooks.timeout_ms = Some(200);
        let (orchestrator, _state, _harness, _store, run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let error = orchestrator
            .run_lifecycle_hook("before_remove", &active_issue, &workspace, &run_id)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "before_remove hook timed out after 200ms");
        let pid = std::fs::read_to_string(pid_file).unwrap();
        assert!(!std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .unwrap()
            .success());
    }

    #[tokio::test]
    async fn lifecycle_hook_reports_nonzero_exit() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let mut effective_cfg =
            EffectiveLoopConfig::resolve(&test_agent_config(), &test_frontmatter());
        effective_cfg.hooks.before_remove = Some("exit 1".into());
        let (orchestrator, _state, _harness, _store, run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let error = orchestrator
            .run_lifecycle_hook("before_remove", &active_issue, &workspace, &run_id)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("before_remove hook exited with exit status:"));
    }

    // ---------------------------------------------------------------------------
    // render failure inserts a runs row
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn render_failure_inserts_runs_row_with_dispatch_failed_outcome() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        // Template with undefined variable — minijinja strict mode will fail.
        std::fs::write(
            temp.path().join("WORKFLOW.md"),
            "Do {{ issue.undefined_field_xyz }}",
        )
        .unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks: Arc::clone(&parks),
            park_ok: true,
        });
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());

        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        orchestrator.try_dispatch(active_issue.clone(), 0).await;

        // A runs row must exist even though the child was never spawned.
        let runs = store.list_runs_paged(0, 10).unwrap();
        assert_eq!(runs.len(), 1, "exactly one runs row must be inserted");
        assert_eq!(
            runs[0].outcome.as_deref(),
            Some("dispatch_failed"),
            "outcome must be dispatch_failed"
        );
        assert!(
            runs[0].finished_at.is_some(),
            "finished_at must be set on the failed row"
        );

        // History ring must also record the failure.
        let history = state.history.snapshot();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, RunStatus::DispatchFailed);

        // A retry must be queued (attempt < max_retries).
        assert_eq!(orchestrator.retries.len(), 1);
        assert_eq!(orchestrator.retries[0].identifier, "ISSUE-1");
    }

    #[tokio::test]
    async fn before_run_timeout_records_hook_failed_without_launching_runner() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        let workflow = format!(
            "{}hooks:\n  timeout_ms: 200\n  before_run: exec sleep 30\n---\nrun",
            TEST_WF_FM.trim_end_matches("---\n")
        );
        std::fs::write(temp.path().join("WORKFLOW.md"), workflow).unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks,
            park_ok: true,
        });
        let agent_cfg = test_agent_config();
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let frontmatter =
            parse_workflow_md(&std::fs::read_to_string(temp.path().join("WORKFLOW.md")).unwrap())
                .unwrap()
                .frontmatter;
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &frontmatter);
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(Arc::clone(&store));
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        orchestrator.try_dispatch(active_issue, 0).await;

        assert!(orchestrator.slots.is_empty());
        assert_eq!(state.history.snapshot()[0].status, RunStatus::HookFailed);
        assert_eq!(
            store.list_runs_paged(0, 10).unwrap()[0].outcome.as_deref(),
            Some("hook_failed")
        );
    }

    #[tokio::test]
    async fn cleanup_before_remove_timeout_preserves_workspace() {
        let temp = TempDir::new().unwrap();
        let workflow = "---\ntracker:\n  kind: files\n  active_states: [todo]\n  terminal_states: [done]\nworkspace:\n  cleanup_on_terminal: true\nhooks:\n  timeout_ms: 200\n  before_remove: exec sleep 30\n---\nrun";
        std::fs::write(temp.path().join("WORKFLOW.md"), workflow).unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks: Arc::new(Mutex::new(Vec::new())),
            park_ok: true,
        });
        let agent_cfg = test_agent_config();
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let frontmatter = parse_workflow_md(workflow).unwrap().frontmatter;
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &frontmatter);
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let (state, control_rx) = test_state(store);
        let orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state,
            control_rx,
        );
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();

        orchestrator
            .cleanup_workspace_if_needed(&active_issue, &workspace, "run-1", RunStatus::Terminal)
            .await;

        assert!(workspace.exists());
    }

    #[tokio::test]
    async fn control_kill_before_remove_timeout_preserves_workspace() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.hooks.before_remove = Some("exec sleep 30".into());
        effective_cfg.hooks.timeout_ms = Some(200);
        let (mut orchestrator, _state, _harness, _store, run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        orchestrator.slots[0].workspace = workspace.display().to_string();

        let reply = orchestrator.control_kill(&run_id).await;

        assert!(!reply.ok);
        assert!(reply
            .message
            .contains("before_remove hook timed out after 200ms"));
        assert!(reply.message.contains("workspace preserved"));
        assert!(workspace.exists());
    }

    #[tokio::test]
    async fn control_kill_before_remove_success_removes_workspace_with_full_env() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let agent_cfg = test_agent_config();
        let output = temp.path().join("hook-output");
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.hooks.before_remove = Some(format!(
            "printf '%s\\n%s\\n%s\\n%s\\n' \"$AGENT_RUN_ID\" \"$AGENT_PROJECT_ID\" \"$AGENT_ISSUE_ID\" \"$PWD\" > {}",
            output.display()
        ));
        let (mut orchestrator, _state, _harness, _store, run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let expected_workspace = std::fs::canonicalize(&workspace).unwrap();
        orchestrator.slots[0].workspace = workspace.display().to_string();

        let reply = orchestrator.control_kill(&run_id).await;

        assert!(reply.ok);
        assert!(!workspace.exists());
        let values: Vec<_> = std::fs::read_to_string(output)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(values[0], run_id);
        assert_eq!(values[1], "test-agent");
        assert_eq!(values[2], active_issue.id);
        assert_eq!(values[3], expected_workspace.display().to_string());
    }

    // ---------------------------------------------------------------------------
    // ALG-234: tracker-driven turn loop
    // ---------------------------------------------------------------------------

    /// Build an orchestrator wired to `tracker` with a single live turn-capable
    /// slot for `active_issue`, plus its persisted run row. Returns the
    /// orchestrator, the shared state, and the turn harness.
    async fn turn_loop_fixture(
        temp: &TempDir,
        tracker: Arc<dyn Tracker>,
        active_issue: &Issue,
        mut effective_cfg: EffectiveLoopConfig,
    ) -> (Orchestrator, AppState, TurnHarness, Arc<Store>, String) {
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();
        // Keep the stall guard out of the way for these tests.
        effective_cfg.stall_timeout_ms = 60_000;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            test_agent_config(),
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        let started_at = Utc::now();
        let run_id = new_run_id(&active_issue.identifier, &started_at);
        store
            .insert_run(&NewRun {
                run_id: &run_id,
                issue_id: &active_issue.id,
                issue_identifier: &active_issue.identifier,
                workspace: "workspace",
                profile_json: None,
                workflow_path: None,
                workflow_sha: None,
                pid: 42,
                worker_id: None,
                started_at,
                runner: None,
                model: None,
                provider: None,
                thinking: None,
            })
            .unwrap();
        let (handle, harness) = turn_handle_for_test(42);
        orchestrator.claims.insert(active_issue.id.clone());
        orchestrator.slots.push(RunSlot {
            identifier: active_issue.identifier.clone(),
            issue: active_issue.clone(),
            workspace: "workspace".to_string(),
            handle: Some(handle),
            attempt: 0,
            turns_used: 0,
            run_id: run_id.clone(),
            started_at,
            claim_id: None,
            last_event_at: Arc::new(Mutex::new(started_at)),
        });
        (orchestrator, state, harness, store, run_id)
    }

    #[tokio::test]
    async fn turn_end_still_active_continues_same_run() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let (mut orch, _state, mut harness, store, _run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;

        // Runner reports a turn boundary; issue is still active.
        harness.ended_tx.send(crate::runner::TurnEnded).unwrap();
        tokio::task::yield_now().await;

        orch.poll_turns();

        // Same run still live, one extra turn, exactly one run row.
        assert_eq!(orch.slots.len(), 1, "run must keep running across the turn");
        assert_eq!(orch.slots[0].turns_used, 1);
        let decision = harness.recv_decision().await;
        assert!(
            matches!(decision, TurnDecision::Continue { .. }),
            "expected Continue, got {decision:?}"
        );
        orch.collect_finished().await;
        assert_eq!(orch.slots.len(), 1, "Continue keeps the run live");
        assert_eq!(store.list_runs_paged(0, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn turn_end_tracker_error_keeps_live_run() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let (mut orch, _state, mut harness, _store, _run_id) =
            turn_loop_fixture(&temp, Arc::new(ErrorTracker), &active_issue, effective_cfg).await;

        harness.ended_tx.send(crate::runner::TurnEnded).unwrap();
        tokio::task::yield_now().await;
        orch.poll_turns();

        assert!(matches!(
            harness.recv_decision().await,
            TurnDecision::Continue { .. }
        ));
        assert_eq!(orch.slots.len(), 1);
        assert_eq!(orch.slots[0].turns_used, 0);
    }

    #[tokio::test]
    async fn normal_exit_tracker_error_queues_continuation_without_success() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let (mut orch, state, _harness, store, run_id) =
            turn_loop_fixture(&temp, Arc::new(ErrorTracker), &active_issue, effective_cfg).await;
        orch.slots[0].handle = Some(finished_handle_for_test(42, ExitKind::Normal));
        tokio::task::yield_now().await;

        orch.collect_finished().await;

        assert!(orch.slots.is_empty());
        assert_eq!(orch.retries.len(), 1);
        assert!(orch.retries[0].continuation);
        assert!(state.history.snapshot().is_empty());
        let run = store.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.outcome.as_deref(), Some("RetryQueued"));
        assert!(!run.process_alive);
    }

    #[tokio::test]
    async fn turn_end_terminal_finishes_run_succeeded() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let agent_cfg = test_agent_config();
        let effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        let (mut orch, state, mut harness, store, _run_id) = turn_loop_fixture(
            &temp,
            Arc::clone(&tracker) as Arc<dyn Tracker>,
            &active_issue,
            effective_cfg,
        )
        .await;

        // Issue moved to terminal before the boundary is processed.
        tracker.set_state("done");
        harness.ended_tx.send(crate::runner::TurnEnded).unwrap();
        tokio::task::yield_now().await;

        // poll_turns sends Finish; the supervisor resolves done with Normal.
        orch.poll_turns();
        let decision = harness.recv_decision().await;
        assert!(
            matches!(decision, TurnDecision::Finish),
            "expected Finish, got {decision:?}"
        );
        // Let the supervisor task observe Finish and resolve.
        for _ in 0..100 {
            if orch.slots[0].handle.as_ref().unwrap().is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        orch.collect_finished().await;

        assert!(orch.slots.is_empty(), "finished run must be collected");
        assert!(orch.retries.is_empty(), "terminal finish does not retry");
        let history = state.history.snapshot();
        assert_eq!(history[0].status, RunStatus::Terminal);
        assert_eq!(store.list_runs_paged(0, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn turn_end_at_max_turns_finishes_and_continuation_path_engages() {
        let temp = TempDir::new().unwrap();
        let active_issue = issue("ISSUE-1", None, None);
        let tracker = Arc::new(MutableTracker::new(active_issue.clone()));
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.max_turns = 1;
        let (mut orch, _state, mut harness, _store, _run_id) =
            turn_loop_fixture(&temp, tracker, &active_issue, effective_cfg).await;

        // First boundary: under max_turns -> Continue (turns_used 0 -> 1).
        harness.ended_tx.send(crate::runner::TurnEnded).unwrap();
        tokio::task::yield_now().await;
        orch.poll_turns();
        assert!(matches!(
            harness.recv_decision().await,
            TurnDecision::Continue { .. }
        ));
        assert_eq!(orch.slots[0].turns_used, 1);

        // Second boundary: turns_used >= max_turns -> Finish (issue still active).
        harness.ended_tx.send(crate::runner::TurnEnded).unwrap();
        tokio::task::yield_now().await;
        orch.poll_turns();
        assert!(matches!(
            harness.recv_decision().await,
            TurnDecision::Finish
        ));
        // Supervisor resolves Normal; issue is still active -> existing
        // continuation-retry path engages (the backstop).
        for _ in 0..100 {
            if orch.slots[0].handle.as_ref().unwrap().is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        orch.collect_finished().await;

        assert!(orch.slots.is_empty());
        assert_eq!(
            orch.retries.len(),
            1,
            "still-active normal exit -> continuation retry"
        );
        assert!(orch.retries[0].continuation);
    }

    /// Park-race regression (ALG-234 part 3): when the retry path parks an
    /// identifier this pass, the fresh-candidate loop must NOT re-dispatch it,
    /// even though the inserted ParkBarrier row breaks the completed streak.
    #[tokio::test]
    async fn same_tick_park_does_not_redispatch_parked_identifier() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join("logs")).unwrap();
        std::fs::write(temp.path().join("WORKFLOW.md"), "Do {{ issue.title }}").unwrap();

        let active_issue = issue("ISSUE-1", None, None);
        let parks = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(CandidateTracker {
            issue: active_issue.clone(),
            parks: Arc::clone(&parks),
            park_ok: true,
        });
        let agent_cfg = test_agent_config();
        let mut effective_cfg = EffectiveLoopConfig::resolve(&agent_cfg, &test_frontmatter());
        effective_cfg.max_active_runs = 2;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let store = Arc::new(Store::open(&temp.path().join("store.db")).unwrap());
        // Two prior completed-but-still-active runs reach the barrier.
        for idx in 0..2 {
            let started_at = Utc::now() + chrono::Duration::milliseconds(idx);
            let run_id = format!("ISSUE-1-completed-{idx}");
            store
                .insert_run(&NewRun {
                    run_id: &run_id,
                    issue_id: &active_issue.id,
                    issue_identifier: &active_issue.identifier,
                    workspace: "workspace",
                    profile_json: None,
                    workflow_path: None,
                    workflow_sha: None,
                    pid: 42,
                    worker_id: None,
                    started_at,
                    runner: None,
                    model: None,
                    provider: None,
                    thinking: None,
                })
                .unwrap();
            store
                .finish_run(
                    &run_id,
                    &RunFinish {
                        outcome: RunStatus::Succeeded,
                        exit_code: Some(0),
                        finished_at: started_at,
                    },
                )
                .unwrap();
            store
                .insert_event(&NewEvent {
                    run_id: Some(&run_id),
                    issue_identifier: &active_issue.identifier,
                    kind: "lifecycle",
                    payload: ACTIVE_CONTINUATION_EVENT,
                    ts: started_at,
                })
                .unwrap();
        }
        let state = AppState::new(
            AgentInfo {
                id: "test-agent".to_string(),
                folder: temp.path().display().to_string(),
                tracker: "files".to_string(),
                runner: "fake".to_string(),
                workflow: None,
            },
            control_tx,
            Arc::clone(&store),
            Vec::new(),
        );
        let prompt = PromptRenderer::load(&temp.path().join("WORKFLOW.md")).unwrap();
        let mut orchestrator = Orchestrator::new(
            agent_cfg,
            AgentPaths::new(temp.path().to_path_buf()),
            tracker,
            prompt,
            effective_cfg,
            state.clone(),
            control_rx,
        );

        // Queue a DUE retry for the same identifier so the retry path parks it,
        // while the same issue is also a fresh candidate this pass.
        orchestrator.retries.push(Retry {
            identifier: active_issue.identifier.clone(),
            attempt: 1,
            due_at: Utc::now() - chrono::Duration::seconds(1),
            last_error: String::new(),
            continuation: true,
        });

        orchestrator
            .dispatch(std::slice::from_ref(&active_issue))
            .await;

        // Parked exactly once, never dispatched into a slot.
        assert!(
            orchestrator.slots.is_empty(),
            "parked identifier must not be re-dispatched in the same pass"
        );
        assert_eq!(parks.lock().unwrap().len(), 1, "issue parked exactly once");
        assert!(orchestrator.claims.is_empty());
    }
}
