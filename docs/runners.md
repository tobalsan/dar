# Runners

The runner backend spawns the child process that does the actual work for an issue; `runner.use` in `agent.yaml` picks which one.

| `use` value | Binary | Protocol |
|---|---|---|
| `pi` (default) | `pi` | JSON-RPC turn request over stdin |
| `codex` | `codex` | `codex app-server` + JSON-RPC turn request |
| `opencode` | `opencode` | `opencode serve` (local HTTP API + SSE event stream) |
| `agy` | `agy` | `agy acp` (ACP JSON-RPC over stdio) |
| `cli` | `sh` (configurable) | No stdin; reads from `AGENT_*` env vars |
| `fake` | `sh` | Echoes `$AGENT_PROMPT`; test shim only |
| `builtin` | none (in-process) | OpenAI-compatible streaming chat completions over HTTP |

All runners spawn in their own process group so SIGTERM reaches the whole
subprocess tree. `pi` persists per-issue session dirs under
`pi-sessions/ISSUE-N/`; `opencode` under `opencode-sessions/ISSUE-N/` (isolated
XDG dirs + config).

## OpenCode runner

`runner.use: opencode` needs OpenCode 2.x. The tested version is 2.5.1. OpenCode
1.x does not work, and `dar doctor` rejects it.

- **Login.** Log in on the host with `opencode auth login`. At each start, DAR
  runs `opencode auth export` and puts those credentials into the server of the
  issue or chat session, in place of the ones it has. A new login thus reaches
  existing session folders. If the export fails or is empty, DAR logs one line
  and keeps the credentials of the session folder.
- **Server.** DAR starts `opencode serve` on a local port with a random password
  for each start. The tools of the agent do not get this password. The server
  stops when `dar` exits.
- **Host tools.** They are direct tools named `dar_<tool>`.
- **Permissions.** DAR allows all of them, so a headless run does not stop.
- **Failures.** A turn that the provider rejects ends the run as failed.

## Process cleanup

When an orchestrator run attempt ends on macOS or Linux, Dar also checks for
surviving processes owned by the same OS user, including detached descendants.
Dar signals only processes carrying the attempt's exact `DAR_RUN_MARKER`.
It rechecks their start time and marker before each signal. This runs in the
background alongside the existing process-group shutdown.

Dar repeats the scan and stop sequence in at most 3 passes. One pass sends
SIGTERM, waits, then sends SIGKILL to the survivors. The first pass waits up to
five seconds, and each later pass waits up to two seconds. The whole cleanup
takes about 10 seconds at most. A later pass checks a skipped process again, and
finds marked children that started after an earlier scan. A pass that leaves no
work ends the cleanup.

Cleanup events record counts for the attempt, one count for each process. They
also write these records to the log and to the run history:

- `process_cleanup_skip`: a check did not permit a signal. It has `pass`,
  `phase` (`TERM`, `wait` or `KILL`), `pid`, `name` and `reason`. Dar writes it
  also when a later pass stops the process.
- `process_cleanup_left_over`: the process is still there, or Dar cannot read
  it, after the last pass. It has `pid`, `name` and `reason`. Stop it by hand.

The records contain no environment values and no command lines.

- Processes with unreadable environments or a missing marker are skipped. This
  includes processes whose environment was stripped by `env -i`, tools that
  rebuild their environment, Codex's `inherit = "none"`, and apps started
  through macOS LaunchServices (including `open`). macOS can also hide the
  environment of protected system binaries.
- Abrupt Dar exit, such as SIGKILL, a crash, or power loss, bypasses the cleanup.
  On startup, Dar only stops the recorded runner process groups.
- Cleanup on graceful Dar shutdown is best effort. Dar can exit before the
  grace period ends.
- Scheduler jobs and chat sessions have no marker-based cleanup. The builtin
  runner's bash tool does not add a marker, and lifecycle hooks do not add one.
  A nested Dar overwrites the marker for its own runner's descendants.

## Builtin runner

`runner.use: builtin` runs the agent loop in-process — no `pi`/`codex`/`opencode`
helper binary on the host. It streams OpenAI-compatible chat completions
directly from a configured provider endpoint and executes tool calls through
the host tool bridge (MCP), capped at 8 tool-call iterations per run.

Configuration:

```yaml
runner:
  use: builtin
  provider: requesty            # required: key into the providers map
  # model: openai/gpt-4o-mini   # provider model id (this is the default)

providers:
  requesty:
    api_url: https://router.requesty.ai/v1
    api_key: $env:REQUESTY_API_KEY   # literal value or $env:VAR indirection
```

`runner.provider` is required and must name a `providers` entry with both
`api_url` and `api_key`; config load / `dar doctor` fails otherwise.

The extension also registers native Pi-compatible coding tools (`read`,
`write`, `edit`, `bash`, root-contained) into the host tool registry, and a
`builtin` chat backend, so a `runner.use: builtin` agent gets TUI/web chat
against the same provider.

Availability: the stock `dar` binary in `dist/` does **not** link
`runner-builtin`; its globally registered tools would collide with pi's. Agent
binaries composed by `dar build` link it only when `agent.yaml` says
`runner.use: builtin`.

## Thinking / reasoning level

A single canonical reasoning-level knob, `runner.thinking` in `agent.yaml`
(overridable per run via WORKFLOW.md `agent.thinking`). `effort` is accepted as
an alias in both places. The value is a level word on the canonical scale:

```
none | minimal | low | medium | high | xhigh
```

The level is validated against the resolved runner's supported subset at
config-load / `doctor` time. An unsupported or unknown level fails with a clean
error naming the runner and its allowed values (it is never clamped or passed
through), and no dispatch is attempted. Absent → no flag is emitted and the
runner default applies.

| Runner | Mechanism | Supported levels |
|---|---|---|
| `pi` | `--thinking <level>` | `none` (mapped to pi's `off`), `minimal`, `low`, `medium`, `high`, `xhigh` |
| `codex` | `-c model_reasoning_effort=<level>` | `minimal`, `low`, `medium`, `high`, `xhigh` |
| `agy` | `session/set_config_option` `thought_level` | `low`, `medium`, `high`, `xhigh` |
| `opencode` | `variant` of the session model | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, as far as the model has them |
| `cli` / `fake` / `builtin` | ignored | — |

> **Breaking change:** the previous WORKFLOW.md `agent.thinking` semantics — a
> pi token-budget string like `"8000"` — have been removed. Only level words are
> accepted; a numeric value is a validation error.

With `opencode`, the levels that work depend on the model. DAR checks the level
against the canonical scale only. OpenCode rejects a level that the model does
not have, and the run fails with its message, for example
`Variant unavailable for <model>: xhigh`. A level also needs `runner.model` in
the `provider/model` form. The level applies to runner and scheduler runs, not
to chat.
