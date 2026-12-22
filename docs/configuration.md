# Configuration (agent.yaml)

This covers `agent.yaml` identity/host config, system files, exported child environment variables, and the HITL notifier.

`agent.yaml` is agent **identity and host config only**: `id`, `name`,
`description`, `avatar`, `runner`, `hitl`, `dashboard`, `foreground`, `providers`, `extensions`,
`system_files`, `reflect`, `sandboxed`. The issue-loop config — tracker, polling, workspace — lives
entirely in `WORKFLOW.md` frontmatter (see [WORKFLOW.md](workflows.md) below);
`agent.yaml` has no tracker/orchestrator/workspace keys of its own. Old
`agent.yaml` files that still carry those keys keep parsing: they're unknown
fields now, silently ignored.

```yaml
id: my-agent
name: "My Agent"
# description: "Triages support tickets"  # shown under the name in web chat
# avatar: assets/avatar.png  # web chat avatar and favicon: emoji ("🦉"), https URL, or image path in the agent folder

runner:
  use: pi                     # pi | codex | opencode | agy | cli | fake | builtin
  command: pi                 # executable; defaults to runner kind's canonical command
  # model: gpt-5             # passed to runners that accept --model
  # provider: anthropic       # passed to runners that accept a provider flag
  # thinking: high            # reasoning level (alias: effort); see [Thinking / reasoning level](runners.md#thinking--reasoning-level)
  max_run_timeout_ms: 3600000 # 1 h hard cap per attempt (alias: turn_timeout_ms)
  stall_timeout_ms: 300000    # 5 min silence → stall kill
  # max_tool_calls: 100      # builtin runner/chat only: max tool calls per turn (default 100, must be > 0)
  # context_window: 128000  # builtin chat only: model context window in tokens, shown with context usage (must be > 0)

# Provider endpoints for `runner.use: builtin` (and its chat backend).
# providers:
#   requesty:
#     api_url: https://router.requesty.ai/v1
#     api_key: $env:REQUESTY_API_KEY   # literal or $env:VAR

# Optional identity files for agent prompts. Root AGENTS.md loads first when present.
system_files:
  - docs/style.md             # optional path, relative to agent folder
  - path: docs/policy.md
    required: true            # missing file fails `dar doctor`

dashboard:
  bind: 127.0.0.1
  port: 7878
  # webhook_secret: ...       # HMAC-SHA256 secret for Linear webhook verification

hitl:
  notifier:
    use: stdout               # none | stdout | webhook | cli
    window_secs: 60           # burst-dedup window
    max_items: 5              # max unique notifications per window
    # webhook_url: https://...  # required when use: webhook
    # command: [notify-send]    # required when use: cli
```

## System files

`AGENTS.md` in agent folder loads automatically, first. `system_files` adds
agent-folder-relative files in listed order. Entries are optional unless
`required: true`; missing optional files warn and skip. Paths cannot escape
agent folder. Do not list `AGENTS.md` again.

System context resolves once when the host boots; these files are not watched.
A successful live self-rebuild restarts the host and reloads the current
`agent.yaml`, `AGENTS.md`, declared `system_files`, and workspace skills. An
offline `dar self rebuild --dir ...` only swaps the binary, so a running host
keeps its existing context until manually restarted.

## Symlinked skills (`symlink_skills`)

```yaml
symlink_skills: true
```

Off by default. Dar lists each `skills/<name>/SKILL.md` in the system context.
By default, Dar skips a skill when a symlink points outside the agent folder.
When on, Dar lists these skills the same as real folders. The `skills/`
folder itself must stay inside the agent folder. In a sandbox, mount the
symlink target too, or the agent cannot read the skill.

## Self-improvement (`reflect`)

```yaml
reflect: true            # or: reflect: { enabled: true }
```

Off by default. When on, Dar adds a fixed "Self-improvement" section to the
system context. It tells the agent to save lessons from corrections and
finished work into `skills/<name>/SKILL.md`, or into `memory.md` for facts that
apply to every session. The section reaches every surface that reads system
context: issue runs, chat (including TUI and web chat), and scheduler jobs.
`reflect: { enabled: false }` turns it off. An empty `reflect: {}` turns it on.
Like other system context, it loads once at boot.

## Agent loop guard (`agent_loop`)

```yaml
agent_loop:
  max_agent_turns: 8   # consecutive agent-authored turns per chat session
  max_hops: 5          # largest accepted AgentSender.hops
```

Guards agent-to-agent chat (e.g. Discord bots talking to each other). Each chat
session counts consecutive turns sent by another agent; a human turn resets the
count. A turn over either limit is dropped without calling the model, logged,
and finishes silently (see `NO_REPLY` in [chat.md](chat.md)). Both default as
shown when omitted. Read when a chat session opens.

## Short chat replies (`extensions.human-chat`)

```yaml
extensions:
  human-chat: {}          # or a bare `human-chat:` key
  # human-chat:
  #   enabled: false                         # turns it off
  #   log: data/human-chat/long-mode.jsonl   # default, relative to the agent folder
  #   core: ~/code/agentropy/human-chat      # default path of the built core
  #   pi_extension: <core>/pi/extension.ts   # default
  #   max_sentences: 5         # shown in the prompt
  #   sentence_leeway: 0       # lint allows max_sentences + leeway
  #   max_sentence_words: 25
  #   word_leeway: 5
```

The four limit keys are optional. A missing or invalid value uses the core default.

Off by default. When on, chat replies to a human follow the
human-chat rules: one topic, 1-5
sentences, at most one question. The agent can declare long mode with the
`reply_mode` tool and a reason type.

For each human turn sent through `send_human_turn` (web chat and the TUI), Dar:

1. Adds the rules to the system prompt and a one-line nudge to the prompt, through the Pi extension.
2. Holds all text and thinking deltas until the turn ends. Live streaming stops for these turns.
3. Lints the full reply with `node <core>/dist/cli.js lint --json`.
4. On a failure, sends one hidden `[human-chat]` rewrite turn and delivers the rewrite, even if it fails again.

Dar does not shape agent senders, autonomous runs, or the web chat title
session. It does not shape Telegram and Discord yet, because those channel
extensions call `send_turn` without a human source. A user message that is exactly
`/topics` lists the open topic plans in `<agent folder>/topics/`, with no
model call. Long-mode replies and failed rewrites go to the `log` file. If the
lint command fails, Dar delivers the reply unchanged. Only `runner.use: pi`
chat is supported. Read when a chat session opens.

## Environment variables exported to children

On startup, `dar run` and `dar doctor` load `<agent-folder>/.env`
when it exists. Values from the real process environment take precedence over
the file. `.env` entries are for the daemon's own config/secrets lookup and are
not exported wholesale to runner, hook, or HITL CLI child processes; those
children receive their inherited environment with file-loaded keys removed plus
the documented `AGENT_*` variables below. `dar init-workflow` ensures
`.env` is listed in the agent folder's `.gitignore`.

While `dar run` is active, the orchestrator checks the parsed `.env` content at
each poll interval. A complete valid replacement updates file-owned values and
removes file-owned values no longer present; real process environment values
remain authoritative. Reload consumers opt in (the configured tracker does), so
this is not universal cache invalidation or immediate credential revocation.
Already-running children and sibling MCP bridge processes retain their own
environment until they exit. The `reload_secrets` MCP tool refreshes only its
bridge-local process; the live host converges on its next poll.

External runners receive the following variables. Hook scripts receive
`AGENT_PROJECT_ID`, `AGENT_ISSUE_ID`, `AGENT_ISSUE_IDENTIFIER`,
`AGENT_WORKSPACE`, and `AGENT_RUN_ID`.

| Variable | Value |
|---|---|
| `AGENT_ISSUE_IDENTIFIER` | Issue identifier, e.g. `PROJ-42` |
| `AGENT_ISSUE_ID` | Same as above (alias) |
| `AGENT_RUN_ID` | Unique run attempt ID |
| `DAR_RUN_MARKER` | Non-secret ownership marker equal to the run attempt ID |
| `AGENT_PROJECT_ID` | Agent/project ID |
| `AGENT_WORKSPACE` | Absolute path to the per-issue workspace dir |
| `AGENT_WORKSPACE_ROOT` | Absolute path to the shared workspaces root |
| `AGENT_PROMPT` | Rendered prompt text |
| `AGENT_WORKER_PROMPT` | Same as `AGENT_PROMPT` (alias) |
| `AGENT_MODEL` | Model name (only when configured) |
| `AGENT_WORKER_MODEL` | Same as `AGENT_MODEL` (alias, only when configured) |
| `AGENT_SESSION_DIR` | Per-issue session directory (Pi runner only) |

`workspace.root` in WORKFLOW.md supports `$AGENT_HOME` (expands to the agent
identity folder) and `~` (expands to `$HOME`) in addition to relative paths
(resolved against the WORKFLOW.md folder) and absolute paths.

## HITL notifier

Fires on stall, safety park, and startup errors. Backends:

- `stdout` (default) — log line only.
- `webhook` — HTTP POST to `webhook_url` with a JSON batch.
- `cli` — pipe JSON batch to `command`.
- `none` — silent.

Burst-dedup: notifications are batched per `window_secs`; duplicate events
within the window are collapsed. Max `max_items` unique items per batch.
</content>
</invoke>

## Sandbox

`sandboxed: true` (written by `dar sandbox` / `dar create --sandbox`) makes
`dar build` also produce the static Linux binary `bin/dar-sandbox` for the
Docker container. Default `false`. See [sandbox.md](sandbox.md).
