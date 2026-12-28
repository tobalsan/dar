//! `dar doctor` preflight.
//!
//! Validates the three things the run loop relies on, printing findings to
//! stderr and returning a process exit code (0 = all good, 1 = at least one
//! check failed). Sets up no file logging; this is a one-shot check.
//!
//! Checks:
//!   1. `agent.yaml` parses and passes `AgentConfig::validate`.
//!   2. `WORKFLOW.md` exists and loads as a prompt template.
//!   3. The configured tracker builds and its issues dir can be polled.

use std::path::Path;
use std::process::Command;

use anyhow::Context;
use host_api::ServiceRegistry;
use orchestrator::config;
use orchestrator::dotenv::LoadReport;
use orchestrator::paths::{workflow_key, AgentPaths};
use orchestrator::prompt::PromptRenderer;
use orchestrator::tracker;
use orchestrator::workflow_config::EffectiveLoopConfig;

/// Run all preflight checks against `root`, validating the workflow resolved at
/// `workflow_root` (equals `root` for the default workflow; a `--workflow
/// <path>` dir otherwise). Returns the process exit code. Path derivation
/// mirrors the orchestrator's `start()` so doctor validates exactly what a
/// subsequent `dar run --workflow …` would run.
pub async fn run(
    root: &Path,
    workflow_root: &Path,
    dotenv: &LoadReport,
    services: ServiceRegistry,
) -> anyhow::Result<i32> {
    let paths = if workflow_root == root {
        AgentPaths::new(root.to_path_buf())
    } else {
        let key = workflow_key(&workflow_root.join("WORKFLOW.md"));
        let state_dir = root.join("workflows").join(key);
        AgentPaths::with_workflow(root.to_path_buf(), workflow_root.to_path_buf(), state_dir)
    };
    let mut ok = true;

    match mcp::doctor_statuses(root).await {
        Ok(statuses) => {
            for (name, status) in statuses {
                match status {
                    mcp::DoctorStatus::Ok(count) => {
                        pass(&format!("MCP {name}: ok ({count} tools)"))
                    }
                    mcp::DoctorStatus::NeedsLogin => eprintln!(
                        "doctor: warning: MCP {name}: needs login (run: dar mcp login {name})"
                    ),
                    mcp::DoctorStatus::Unreachable(error) => {
                        eprintln!("doctor: warning: MCP {name}: unreachable: {error}")
                    }
                }
            }
        }
        Err(error) => {
            fail(&format!("MCP invalid config: {error:#}"));
            ok = false;
        }
    }

    if dotenv.found {
        pass(&format!(
            ".env loaded from {} ({} loaded, {} already set)",
            dotenv.path.display(),
            dotenv.loaded.len(),
            dotenv.skipped_existing.len()
        ));
    } else {
        pass(&format!(".env not found at {}", dotenv.path.display()));
    }

    match check_toolchain(&paths.root) {
        Ok(msg) => pass(&msg),
        Err(e) => {
            fail(&format!("Rust toolchain unavailable: {e:#}"));
            ok = false;
        }
    }

    // 1. Config.
    let cfg = match config::load(&paths.root) {
        Ok(cfg) => {
            match cfg.validate() {
                Ok(()) => pass(&format!("agent.yaml valid (id={})", cfg.id)),
                Err(e) => {
                    fail(&format!("agent.yaml invalid: {e:#}"));
                    ok = false;
                }
            }
            Some(cfg)
        }
        Err(e) => {
            fail(&format!("agent.yaml: {e:#}"));
            ok = false;
            None
        }
    };

    // 1b. System files: required entries present + containment.
    if let Some(cfg) = cfg.as_ref() {
        if let Some(web) = cfg.extensions.get("chat-web") {
            let origins = web["apps"]["sandbox_origin"].as_str().into_iter().chain(
                web["apps"]["sandbox_origins"]
                    .as_mapping()
                    .into_iter()
                    .flat_map(|origins| origins.values().filter_map(serde_yaml::Value::as_str)),
            );
            for origin in origins.filter_map(|origin| reqwest::Url::parse(origin).ok()) {
                if web["enabled"].as_bool() != Some(false)
                    && origin.host_str().is_some_and(|host| {
                        host.trim_matches(['[', ']'])
                            .parse::<std::net::IpAddr>()
                            .ok()
                            == Some(cfg.dashboard.bind)
                    })
                {
                    if origin.scheme() == "http"
                        && origin.port_or_known_default() == Some(cfg.dashboard.port)
                    {
                        eprintln!("doctor: warning: MCP Apps sandbox origin matches the dashboard; views require different origins (set extensions.chat-web.apps.sandbox_origin to a separate origin)");
                    } else {
                        eprintln!("doctor: warning: MCP Apps sandbox hostname matches the dashboard; views require separate hostnames because cookies cross ports");
                    }
                }
            }
        }
        match system_context::resolve(&paths.root, cfg.system_files.as_deref()) {
            Ok(ctx) => pass(&format!(
                "system files resolve ({} file(s))",
                ctx.files.len()
            )),
            Err(e) => {
                fail(&format!("system files: {e}"));
                ok = false;
            }
        }
    }

    // Passive agent: no WORKFLOW.md at the resolved workflow root. The loop
    // checks (WORKFLOW.md, tracker) do not apply. The runner check still runs
    // below.
    let passive = !paths.workflow_md().exists();

    // 2. WORKFLOW.md prompt template + loop config — only when the loop is
    // configured.
    let prompt = if passive {
        pass("WORKFLOW.md: n/a — passive agent (no orchestrator loop)");
        None
    } else {
        match PromptRenderer::load(&paths.workflow_md()) {
            Ok(prompt) => {
                pass("WORKFLOW.md loads");
                match prompt.snapshot().frontmatter.validate_loop() {
                    Ok(()) => pass("WORKFLOW.md loop config valid (tracker.kind + states)"),
                    Err(e) => {
                        fail(&format!("WORKFLOW.md loop config incomplete: {e:#}"));
                        ok = false;
                    }
                }
                Some(prompt)
            }
            Err(e) => {
                fail(&format!("WORKFLOW.md: {e:#}"));
                ok = false;
                None
            }
        }
    };

    // 3. Runner + loop checks (only if config parsed).
    if let Some(cfg) = cfg {
        for warning in scheduler::delivery_sink_warnings(&paths.root, &services) {
            eprintln!("doctor: warning: {warning}");
        }
        // effective_cfg falls back to inline defaults when there is no
        // WORKFLOW.md (passive agents have none); the runner fields are taken
        // from agent.yaml `runner` regardless.
        let effective_cfg = match &prompt {
            Some(prompt) => EffectiveLoopConfig::resolve(&cfg, &prompt.snapshot().frontmatter),
            None => EffectiveLoopConfig::resolve(&cfg, &Default::default()),
        };

        // 3a. Tracker — n/a for a passive agent.
        if passive {
            pass("tracker: n/a — passive agent (no orchestrator loop)");
            pass("orchestrator: n/a — passive agent (no orchestrator loop)");
        } else {
            match tracker::build_configured(&services, &effective_cfg, paths.workflow_root.clone())
            {
                Ok(t) => match t.poll_candidates() {
                    Ok(issues) => pass(&format!(
                        "tracker '{}' reachable ({} active issue(s))",
                        effective_cfg.tracker_kind,
                        issues.len()
                    )),
                    Err(e) => {
                        fail(&format!("tracker poll failed: {e:#}"));
                        ok = false;
                    }
                },
                Err(e) => {
                    fail(&format!("tracker build failed: {e:#}"));
                    ok = false;
                }
            }
        }

        let runner_id = if effective_cfg.runner_kind.trim().is_empty() {
            "pi"
        } else {
            &effective_cfg.runner_kind
        };
        match services.get_named::<dyn cap_runner::Runner>(runner_id) {
            Ok(_) => pass(&format!("runner '{runner_id}' registered")),
            Err(e) => {
                fail(&format!("runner resolution failed: {e:#}"));
                ok = false;
            }
        }

        match orchestrator::thinking::validate_thinking_for_runner(
            runner_id,
            effective_cfg.thinking.as_deref(),
        ) {
            Ok(()) => match effective_cfg.thinking.as_deref() {
                Some(level) if !level.trim().is_empty() => {
                    if matches!(runner_id, "cli" | "fake") {
                        pass(&format!(
                            "thinking level '{level}' ignored by runner '{runner_id}'"
                        ))
                    } else {
                        pass(&format!(
                            "thinking level '{level}' valid for runner '{runner_id}'"
                        ))
                    }
                }
                _ => pass("thinking level not set (runner default applies)"),
            },
            Err(e) => {
                fail(&format!("{e:#}"));
                ok = false;
            }
        }

        if runner_id == "opencode" {
            match check_opencode(&cfg.runner.command) {
                Ok(msg) => pass(&msg),
                Err(e) => {
                    fail(&format!("opencode setup unusable: {e:#}"));
                    ok = false;
                }
            }
        }
    }

    if ok {
        eprintln!("doctor: all checks passed");
        Ok(0)
    } else {
        eprintln!("doctor: one or more checks failed");
        Ok(1)
    }
}

fn check_opencode(command: &str) -> anyhow::Result<String> {
    let command = if command.trim().is_empty() {
        "opencode"
    } else {
        command
    };
    let output = Command::new(command)
        .arg("--version")
        .output()
        .map_err(|e| anyhow::anyhow!("cannot run `{command} --version`: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("`{command} --version` exited with {}", output.status);
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if opencode_major(&version).is_some_and(|major| major < 2) {
        anyhow::bail!("`{command}` is {version}, but DAR needs OpenCode 2.x; upgrade OpenCode");
    }
    Ok(if version.is_empty() {
        format!("opencode CLI available ({command})")
    } else {
        format!("opencode CLI available ({command} {version})")
    })
}

/// Major version of `opencode v2.5.1` or `2.5.1`; `None` when unreadable.
fn opencode_major(version: &str) -> Option<u32> {
    let number = version.split_whitespace().last()?;
    let number = number.strip_prefix('v').unwrap_or(number);
    number.split_once('.')?.0.parse().ok()
}

fn check_toolchain(root: &Path) -> anyhow::Result<String> {
    let pinned = pinned_toolchain(root)?;
    let cargo_version = command_version("cargo")?;
    let rustc_version = command_version("rustc")?;
    if !tool_version_satisfies_channel(&cargo_version, &pinned) {
        anyhow::bail!(
            "cargo is `{cargo_version}`, but `.dar/rust-toolchain.toml` requires Rust `{pinned}` or newer; install/switch Rust via rustup"
        );
    }
    if !tool_version_satisfies_channel(&rustc_version, &pinned) {
        anyhow::bail!(
            "rustc is `{rustc_version}`, but `.dar/rust-toolchain.toml` requires Rust `{pinned}` or newer; install/switch Rust via rustup"
        );
    }
    Ok(format!(
        "Rust toolchain available (cargo {cargo_version}, rustc {rustc_version})"
    ))
}

pub fn check_static_build_prereqs(target: &str) -> anyhow::Result<String> {
    let targets = installed_rust_targets()?;
    check_static_build_prereqs_with(target, Some(&targets), &present_musl_linkers())
}

fn check_static_build_prereqs_with(
    target: &str,
    installed_targets: Option<&str>,
    present_linkers: &[&str],
) -> anyhow::Result<String> {
    if !target.ends_with("-unknown-linux-musl") {
        anyhow::bail!("static builds require a Linux musl target, got `{target}`");
    }
    let installed_targets = installed_targets.context("checking installed Rust targets")?;
    if !installed_targets.lines().any(|line| line.trim() == target) {
        anyhow::bail!("rust target `{target}` is not installed; run `rustup target add {target}`");
    }
    if !target_musl_linker_present(target, present_linkers) {
        anyhow::bail!(
            "musl linker for `{target}` not found; install musl-tools/musl-gcc or build with cross/container"
        );
    }
    Ok(format!("static build prerequisites available for {target}"))
}

fn installed_rust_targets() -> anyhow::Result<String> {
    let output = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .map_err(|e| anyhow::anyhow!("rustup not found - install Rust via rustup: {e}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "`rustup target list --installed` exited with {}",
            output.status
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn present_musl_linkers() -> Vec<&'static str> {
    [
        "musl-gcc",
        "x86_64-linux-musl-gcc",
        "aarch64-linux-musl-gcc",
    ]
    .into_iter()
    .filter(|command| command_exists(command))
    .collect()
}

fn target_musl_linker_present(target: &str, present_linkers: &[&str]) -> bool {
    let target_linker = match target {
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl-gcc",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl-gcc",
        _ => return false,
    };
    present_linkers.contains(&target_linker)
        || (target_arch_matches(target) && present_linkers.contains(&"musl-gcc"))
}

fn target_arch_matches(target: &str) -> bool {
    target
        .strip_suffix("-unknown-linux-musl")
        .is_some_and(|arch| arch == std::env::consts::ARCH)
}

fn command_exists(command: &str) -> bool {
    Command::new(command)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn pinned_toolchain(root: &Path) -> anyhow::Result<String> {
    let path = root.join(".dar/rust-toolchain.toml");
    let content =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let value = content
        .parse::<toml::Value>()
        .with_context(|| format!("parsing {}", path.display()))?;
    value
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .context("missing [toolchain].channel")
}

fn command_version(command: &str) -> anyhow::Result<String> {
    let output = Command::new(command)
        .arg("--version")
        .output()
        .map_err(|e| anyhow::anyhow!("{command} not found - install Rust via rustup: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("`{command} --version` exited with {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn tool_version_satisfies_channel(version_output: &str, channel: &str) -> bool {
    match (
        first_version_tuple(version_output),
        first_version_tuple(channel),
    ) {
        (Some(actual), Some(required)) => actual >= required,
        _ => version_output.contains(channel),
    }
}

fn first_version_tuple(text: &str) -> Option<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
        .find_map(parse_version_tuple)
}

fn parse_version_tuple(token: &str) -> Option<(u64, u64, u64)> {
    let mut parts = token.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()
        .and_then(|part| part.split('-').next())
        .filter(|part| !part.is_empty())
        .map(str::parse)
        .transpose()
        .ok()?
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn pass(msg: &str) {
    eprintln!("  ok   {msg}");
}

fn fail(msg: &str) {
    eprintln!("  FAIL {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn opencode_check_reports_missing_command() {
        let err = check_opencode("__missing_opencode_for_dar_test__").unwrap_err();
        assert!(err.to_string().contains("cannot run"));
    }

    #[test]
    fn opencode_check_reports_version_from_configured_command() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        std::fs::write(&script, "#!/bin/sh\necho 9.9.9\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let msg = check_opencode(script.to_str().unwrap()).unwrap();
        assert!(msg.contains("9.9.9"), "{msg}");
    }

    #[test]
    fn opencode_check_needs_major_version_2() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("opencode");
        for (printed, accepted) in [
            ("opencode v2.5.1", true),
            ("2.5.1", true),
            ("opencode v1.18.3", false),
            ("1.18.3", false),
            ("development build", true),
        ] {
            std::fs::write(&script, format!("#!/bin/sh\necho {printed}\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let result = check_opencode(script.to_str().unwrap());
            assert_eq!(result.is_ok(), accepted, "{printed}: {result:?}");
        }
    }

    #[test]
    fn toolchain_version_accepts_equal_or_newer_numeric_channel() {
        assert!(tool_version_satisfies_channel("rustc 1.83.0", "1.83"));
        assert!(tool_version_satisfies_channel("cargo 1.96.0", "1.83"));
        assert!(tool_version_satisfies_channel("rustc 1.83.1", "1.83.0"));
    }

    #[test]
    fn toolchain_version_rejects_older_numeric_channel() {
        assert!(!tool_version_satisfies_channel("rustc 1.82.9", "1.83"));
        assert!(!tool_version_satisfies_channel("cargo 1.83.0", "1.83.1"));
    }

    #[test]
    fn toolchain_version_falls_back_to_exact_channel_match() {
        assert!(tool_version_satisfies_channel("rustc stable", "stable"));
        assert!(!tool_version_satisfies_channel("rustc beta", "stable"));
    }

    #[test]
    fn toolchain_check_reports_too_old_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".dar")).unwrap();
        std::fs::write(
            dir.path().join(".dar/rust-toolchain.toml"),
            "[toolchain]\nchannel = \"999.0\"\n",
        )
        .unwrap();
        let err = check_toolchain(dir.path()).unwrap_err();
        assert!(err.to_string().contains("requires Rust `999.0` or newer"));
    }

    #[test]
    fn static_preflight_requires_installed_rust_target() {
        let err = check_static_build_prereqs_with(
            "x86_64-unknown-linux-musl",
            Some("x86_64-apple-darwin\n"),
            &["x86_64-linux-musl-gcc"],
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("rust target `x86_64-unknown-linux-musl` is not installed"),
            "{err:#}"
        );
    }

    #[test]
    fn static_preflight_requires_musl_linker() {
        let err = check_static_build_prereqs_with(
            "x86_64-unknown-linux-musl",
            Some("x86_64-unknown-linux-musl\n"),
            &[],
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("musl linker for `x86_64-unknown-linux-musl` not found"),
            "{err:#}"
        );
    }

    #[test]
    fn static_preflight_requires_linker_for_requested_target() {
        let err = check_static_build_prereqs_with(
            "aarch64-unknown-linux-musl",
            Some("aarch64-unknown-linux-musl\n"),
            &["x86_64-linux-musl-gcc"],
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("musl linker for `aarch64-unknown-linux-musl` not found"),
            "{err:#}"
        );
    }
}
