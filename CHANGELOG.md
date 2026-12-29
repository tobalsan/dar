# Changelog

All notable changes to Dar are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html) (pre-1.0:
the minor slot carries breaking changes, the patch slot carries compatible ones).

Breaking changes are marked **⚠ BREAKING**.

## [Unreleased]

- Process cleanup after a run now repeats its scan and stop sequence, in at most 3 passes and about 10 seconds. A process that was skipped through a temporary check failure, or a marked child that started late, no longer stays alive. New `process_cleanup_skip` and `process_cleanup_left_over` records give the pid, command name and reason. `skipped` in the `process_cleanup` summary now counts only processes whose final result is a skip, so do not compare it with older events.
- Fixed process cleanup on macOS: a finished run no longer leaves a marked detached process alive when the system fails to read its environment on the first try.
- **⚠ BREAKING** The `opencode` runner and chat backend now need OpenCode 2.x (tested with 2.5.1). OpenCode 1.x no longer works, and `dar doctor` rejects it. DAR now takes your login from `opencode auth export` at each start, so a new `opencode auth login` reaches existing session folders. Host tools are direct `dar_<tool>` tools, and a turn that the provider rejects ends the run as failed. Agent tools do not get the server password, and `opencode serve` stops when `dar` exits. A chat compaction no longer needs a configured model. Channel extensions get no published file from an `opencode` chat.
- `runner.thinking` (alias `effort`) now sets the reasoning effort of `opencode` runner and scheduler runs. An unknown word fails at start and in `dar doctor`. Scheduler jobs now accept the `effort` alias for every runner.
- Added the `agy` chat backend. An agent with `runner.use: agy` now chats through `agy acp` in the TUI and web chat, not through `pi`. It applies `runner.model`, shows replies, thinking and tool calls, gives access to host tools, supports Stop and `/compact`, and resumes the conversation after a restart. A resume of a session that `agy` no longer has fails and asks for `/new`. Web chat shows `artifact_publish` and `web_preview` views. Channel extensions get no published file from an `agy` chat, because `agy` drops resource links.
- Added the `agy` runner (`runner.use: agy`), which runs agents on the Antigravity CLI through `agy acp`. It needs an installed `agy` with its own login, or `GEMINI_API_KEY` in the environment of the `dar` process. It supports `runner.model`, `runner.thinking` (`low`, `medium`, `high`, `xhigh`), host tools, and scheduler jobs. Sandboxed agents do not support it.
- Finished orchestrator runs now stop detached processes that retain their attempt's `DAR_RUN_MARKER` on macOS and Linux. `dar-cap-runner` adds `RunnerHandle::on_exit` for registering an exit hook.

- Fixed Codex runner and chat startup with Codex CLI 0.178.0 by dropping the rejected `sandbox_permissions` override. Thread and turn sandbox policies are unchanged.
- Web chat can speak replies aloud. Set `extensions.chat-web.tts.url` to a local text-to-speech server (`POST <url>/tts` with `{"text": "..."}` returns `audio/wav`) and a "Voice replies" speaker button appears in the composer. When it is on (remembered per browser, off by default), the last reply of each finished turn in the chat you are viewing is read aloud, minus fenced code, tables and markdown symbols (inline code such as file names stays; a link is read as its text and a bare URL as its host name). The first sentence plays alone for a fast start, then each chunk is at most twice as long as the one before. Sending a message, switching chats or turning it off stops playback. The browser reaches the server through `POST /chat/tts`, which returns 404 when `tts.url` is not set. Set `extensions.chat-web.tts.voice` (for example `iris`) to choose the voice for each agent: the proxy adds `"voice"` to the request body and ignores any voice the browser sends. Invalid JSON gets a 400. Each assistant message also gets a play/stop button (shown on hover, with a spinner while audio loads) that reads that one message aloud, with the voice toggle on or off. New `extensions.chat-web.tts.when_away` key (`hold`, `play`, or `pause`, default `hold`): `hold` keeps a reply that ends while the tab is hidden or unfocused and plays it when you come back (speech that already started continues); `play` speaks at once even while you are away; `pause` holds like `hold` and also pauses speech when you leave, then resumes at the same chunk on return. An unknown value fails at startup.
- Web chat activity lines now show a short plain label for each tool call, such as "Read the chat styles", in place of the raw command. The agent writes the label: web chat sessions ask the model to put one `» label` line before each tool call or parallel batch. The request is part of the agent identity prompt, so an agent with no `AGENTS.md` and no `system_files` gets no labels and keeps the plain captions. The host removes that line from the visible text, so the label works with every chat backend and every tool. A step with no label uses a short title from the preceding thinking, then a fixed phrase for read, write, edit, search, find, list, and MCP tools, then the raw summary. Each step still shows the tool name, and opens to the full input and output. Labels survive a page reload and a resumed session. A `»` line with no tool call after it stays as normal text. New `ChatEvent::Activity { label }` in `dar-cap-chat`; `dar-extension-sdk` re-exports `ACTIVITY_INSTRUCTION`.
- Web chat folds each run of tool calls and thinking into one activity line: a spinner with the latest action while it runs, then "Worked for <time> · N tool calls" (plus "· M failed"). Click it to see the steps, and each step opens to its input and output; failures show in red. Agent text between groups and MCP app views stay visible in the thread. Replayed sessions use the same layout.
- Web chat messages are cleaner: no name or time header, your messages are right-aligned bubbles, agent replies are plain text, and the time shows on hover. The composer is one clean field with the context ring (and its usage tooltip) next to Send.
- Fixed the web chat composer covering the end of a long reply while you type a multi-line message; the thread now stays above the composer. Fixed the header title showing "New chat" for a resumed, named session.
- Dashboard: the active tab now joins the page without a border, the bell and theme controls have proper spacing, and the theme switch is a Light / Dark / System toggle. System follows the OS live; the choice is stored in `dar-theme` and applies to every tab.
- Fixed published files from Pi-backed chats not reaching channel extensions such as Slack and Mattermost.
- Added opt-in human-chat (`extensions.human-chat` in `agent.yaml`). Pi chat replies to humans in web chat and the TUI stay short: the host holds each reply (text and thinking), lints it with the human-chat core, and asks for one rewrite on a failure, keeping reply order when turns are queued. Agent senders, scheduled or background runs, slash commands, and turns with no declared human source (`ChatSession::send_human_turn`) are never shaped, and the rewrite exchange is hidden from restored history. Agents can declare long mode with `reply_mode`, and `/topics` lists open topic plans. The web chat `/` menu shows `/topics` when human-chat is on. Optional keys: `log`, `core`, `pi_extension`, `max_sentences`, `sentence_leeway`, `max_sentence_words`, `word_leeway` (reply limits; the prompt shows the configured max).
- Scheduler jobs accept `maxConcurrent` (default 1) to allow bounded overlapping scheduled and manual runs; job status and the Cron dashboard show the active run count.

- Web chat now shows `/compact` as a command with progress, inline errors, Stop support, and saved summary cards; overlapping submissions are refused and Pi context usage updates immediately.
- Fixed `self_update` from chat sessions and web chats losing backend context after a host restart; known web session bindings now persist in `data/chat/slots.json`.
- The web chat header now shows an info icon after the agent name. Hover, focus, or tap it to see the runner, provider, model, and thinking level from `agent.yaml`.
- Agent sessions and runs now receive their interface, host, and effective OS user alongside their identity, so replies can describe the actual environment.
- The web chat context ring now shows for resumed chats after a page reload or agent restart.
- Added an opt-in `reflect` option in `agent.yaml` (`reflect: true`). It adds a self-improvement section to the system context, so the agent saves lessons to skills and `memory.md`. It reaches issue runs, chat, TUI, and scheduler jobs.

- Dashboard MCP tab: a public HTTP MCP server now shows as "public" and has no Connect button. The tab no longer offers an OAuth login that fails for these servers.
- Web chat now searches titles and messages with a keyboard-accessible search palette, shows the open chat title in the header, and displays context usage in a ring beside the composer.
- Web chat can show local dev servers and HTTPS pages with `web_preview`, including live side panels, reload, same-URL updates, and link cards when headers refuse framing or the agent cannot reach the page.
- Pi chats, workers, and scheduler jobs now load upstream MCP tools on demand through `tool_search`, keeping Dar host tools direct and reducing fixed context. The bridge summarizes available upstream servers for all backends.
- Web chat artifact views now render PDFs and Markdown Mermaid diagrams, open supported files in a sandbox browser tab, and automatically expand live publishes on wide screens, with type/size headers and transcript cards. Artifact views can no longer post messages or update model context.
- Web chat displays published artifacts as isolated, downloadable views across all four backends, with HTML, Markdown, images, text, filename-based updates that move the view to the latest publish, and replay; no MCP configuration is needed. The MCP server name `dar` is now reserved.
- Web chat scrolls from anywhere in the main panel, including beside the message column. The MCP App expand control is now an icon button. An expanded app view now gets its true panel size again after a window resize.
- MCP Apps accept `sandbox_origins.<server>: loopback`, which lets local tldraw work with chat on either `localhost` or `127.0.0.1`. `docs/mcp.md` now explains the host rules for each setup.
- MCP Apps now load real HTTP documents on separate per-server hostnames, with `sandbox_origins` overrides for local tldraw and mapped ports; Dar rejects overlapping chat and app cookie domains and restores the selected conversation after reload.
- MCP Apps with declared CSP can load blob scripts and images while workers remain blocked; apps that omit display modes can expand alongside chat, while explicit mode lists remain enforced.
- MCP Apps now negotiate Dar's supported protocol version when an app requests a different version.
- Pi chat now opens MCP Apps from Dar bridge tool results, including tools with hyphens in their names.
- Web chat hosts MCP Apps in isolated inline views, with a resizable fullscreen panel beside chat, replay, and app tool/context actions across all runners; Docker sandboxes publish a second origin.
- Self-updates and rollback now preserve `.env` reloads and secret scrubbing for child processes while keeping shell-set values; Linear poll authentication outages warn once and log recovery.
- Chat web: typing `/` in the message box shows a menu of the commands `/new`, `/compact`, and `/stop`. Use the arrow keys, Tab, or Enter to pick one.
- Chat: `/compact` now compacts the context with the pi, codex, opencode, and builtin backends. Before, most of them sent `/compact` to the model as text. The codex backend ignores instructions. You can add instructions, for example `/compact keep the plan`.
- Chat web: an optional top-level `notification_sound` in `agent.yaml` names an audio file in the agent folder. That agent then plays this sound instead of the default one.
- Host: an agent now refuses to start when another process already listens on its HTTP port. Before, on macOS, an agent on `127.0.0.1:P` could start next to a process on `*:P`, and the two processes split the traffic.
- Chat web: a conversation shows a dot when a turn finishes there while you look elsewhere. The dot persists across reloads.
- Chat web: a turn that finishes while no dashboard tab is open now shows the unread dot when you open the dashboard or the connection returns. No sound plays for these turns.
- Chat web: each sidebar row now shows one line, the title. The status and last-message time moved to a popover that shows when you rest the mouse on a row or focus it with the keyboard.
- Chat web: a short sound plays when a turn finishes in any conversation, on any dashboard tab, including a background browser tab. Only one browser tab plays it. A bell button mutes it. The choice persists and syncs across tabs.
- `dar dash` now uses an app icon from the folder where you start it as the favicon and apple touch icon. It picks `icon.*` or `favicon.*`, otherwise the first image whose name contains `icon` (png, svg, ico, webp, jpg, jpeg). See [docs/dashboard.md](docs/dashboard.md).
- chat-web: the agent `avatar` (emoji, image URL, or image file in the agent folder) is now also the browser favicon and the apple touch icon.
- Added `linear_upload_artifact` to attach verified host artifacts to Linear issue Resources, with retry deduplication and host-held upload credentials.
- `artifact_publish` now shows the absolute export folder in its tool description so workers can locate it from any workspace.

- chat-web: sidebar search now finds saved message content and renamed titles across all conversations, with matching text snippets.

- Cron jobs now open live transcripts with Logs and Metadata, with persistent scheduler-owned run history, crash recovery, and configurable `extensions.scheduler.historyRetention` (default 100 per job); successful quiet polls remain hidden.

- chat-web: the sidebar now highlights only the conversation you are viewing; other conversations with an open backend show "Connected" (previously "Open") without being highlighted. "Connected" now reflects a live backend, so it clears after idle cleanup while the conversation stays selectable. "Running" is unchanged.
- chat-web: a conversation's backend process is now closed after 5 idle minutes (configurable via `extensions.chat-web.idle_minutes`, `0` disables) and never while a turn is running; the next message reopens the same saved conversation. Conversations whose backend reports no session identity are not closed. This revives `idle_minutes`, previously ignored. Idle cleanup no longer races a just-started autonomous turn.
- chat-opencode: resuming an explicit OpenCode session now fails (and stops the spawned server) when the session lookup errors or the session is missing, instead of silently starting a fresh conversation.
- chat-web: reopening a pi chat session from the sidebar now shows tool calls and results as tool blocks again, instead of dropping the calls and dumping tool output into the assistant's reply text.
- chat-web: switching chat sessions (or starting a new chat) in the browser no longer interrupts a running agent. Each conversation keeps its own backend, so several sessions run concurrently; the sidebar marks open sessions and shows "Running" for ones mid-turn. Chat backends can now report their archive id with the new `ChatEvent::SessionIdentity` SDK event (emitted by the pi, opencode and builtin chat backends) so concurrent sessions never mix up their saved conversations.
- The orchestrator dashboard now shows the configured thinking level next to the model (`model:thinking`, e.g. `gpt-6.1-sol:high`) in the Runs header and the run details pane. Runs record their thinking level; existing run history shows none.
- The builtin chat backend now reports `artifact_publish` results through `ChatSessionParams::artifact_ready`, like the pi, codex and opencode chat backends, so channel extensions (Slack, WhatsApp Web) can deliver files published by `runner.use: builtin` agents.
- `dar sandbox` images (builtin and pi) now include `pandoc` and `weasyprint` so agents can produce DOCX and PDF (`pandoc in.md --pdf-engine=weasyprint -o out.pdf`) without hand-written generators. About +100 MB compressed per image. Existing sandboxes keep their Dockerfile; delete it and rerun `dar sandbox` to pick this up. See [docs/sandbox.md](docs/sandbox.md).
- The builtin chat backend now persists sessions as transcripts in the chat session dir (`backend: builtin`) and resumes them (channels and chat-web reopen the newest session with history). `abort` now cancels the in-flight turn, usage is reported as context usage, and a bare `/compact` summarizes and replaces the history instead of being sent to the model. New optional `runner.context_window` (tokens, must be > 0) sets the window shown with context usage. See [docs/configuration.md](docs/configuration.md).
- Added `runner.max_tool_calls` (default 100) for the builtin runner and chat: the maximum number of tool calls per turn, replacing the hard-coded 8-round limit. Other runners ignore it. See [docs/configuration.md](docs/configuration.md).
- New `dar sandbox [PATH]` and `dar create --sandbox`: scaffold a Docker sandbox (Dockerfile, hardened docker-compose.yml with granular mounts and no docker socket, .env.example, SANDBOX.md) for `builtin`/`pi` agents and set `sandboxed: true` in `agent.yaml`. `dar build` on a sandboxed agent also builds a static musl `bin/dar-sandbox` inside Docker. `chat-web` agents get a fixed `dashboard.port` published on host loopback. See [docs/sandbox.md](docs/sandbox.md).

- pi runner/chat now target pi ≥ 1.0 native MCP: host tools are wired via `<cwd>/.pi/mcp.json` (merged, user servers kept) + `--approve`, fixing `Unknown option: --mcp-config` crashes. pi-mcp-adapter no longer needed.
- Builtin runner/chat now send `x-opencode-session` (and `x-opencode-client: dar`) to providers named `opencode` / `opencode-go`, fixing OpenCode Go `MissingSessionID` 400s.

- Web chat shows an agent avatar in the header and new-chat hero when `agent.yaml` sets `avatar:` (emoji, image URL, or image file in the agent folder). See [docs/chat.md](docs/chat.md).
- `agent.yaml` accepts an optional root `description`. `dar dash` lists agents by `name` (not `id`) with the description underneath, and the web chat header shows it below the agent name.
- Web chat redesign: modern look, centered composer with an invite line on empty chats, **New chat** button, Markdown tables and rich formatting, message timestamps, tool-call summaries, an **Interrupted** marker, `/stop`, and a high-context-usage hint. See [docs/chat.md](docs/chat.md).
- Web chat sessions: dar starts a fresh chat on boot; any saved session can be resumed from a searchable sidebar, renamed, archived, or deleted, and new sessions are titled automatically after the first reply.
- `extensions.chat-web.idle_minutes` is deprecated: still accepted, but ignored (boot always starts a fresh chat).
- Dashboard now supports persisted light and dark themes, defaulting to the system color scheme.

## [0.6.0] — 2026-09-28

- Agents can stay silent: a reply of exactly `NO_REPLY` delivers nothing in web chat, the TUI, or channel extensions (raw turn kept in history). Chat surfaces receive a new `ChatEvent::Silent` just before `TurnFinished`. See [docs/chat.md](docs/chat.md).
- Added an agent-to-agent loop guard: `ChatSession::send_turn_from` takes an optional `AgentSender { agent_id, hops }`; new `agent_loop: { max_agent_turns: 8, max_hops: 5 }` in `agent.yaml` caps consecutive agent turns per chat session and hop TTL. Blocked turns skip the model and finish silently. See [docs/configuration.md](docs/configuration.md).
- All workspace crates now share version 0.6.0 (previously 0.4.x, with the SDK and cap-chat on their own track); external extensions must depend on `dar-extension-sdk`/`dar-host-api` `"0.6"`.
- **⚠ BREAKING SDK 0.6.0:** `dar-cap-chat` and `dar-extension-sdk` add `ChatEvent::Silent`; exhaustive chat-event matches must handle it.
- Added MCP server support: drop an `mcp.json` (standard `mcpServers` shape) in an agent folder and its stdio or streamable-HTTP servers' tools reach every runner as `<server>__<tool>` through the host MCP bridge. See [docs/mcp.md](docs/mcp.md).
- Added `dar mcp login <server>`: zero-config OAuth (discovery, dynamic client registration, PKCE) for remote MCP servers such as `https://mcp.linear.app/mcp`; tokens are stored in `data/mcp-auth/` and refreshed automatically.
- `dar doctor` now reports each MCP server as ok (with tool count), needs login, unreachable, or invalid config.
- Interactive `dar run` now offers OAuth login for MCP servers before boot; configured servers can also be connected, reconnected, and disconnected from a new MCP dashboard tab.

## [0.4.1] — 2026-09-27

- Fixed web chat getting stuck as "running" (Stop does nothing) with newer Pi versions that inject a system preamble message before the user prompt.

- `dar create` now asks (default yes) whether to add `memory.md` to `system_files`, use the TUI foreground, and enable the scheduler and chat-web extensions. Non-interactive equivalents: `--system-files <path>` (repeatable), `--tui`, `--scheduler`, `--chat-web`. Listed system files are created empty if missing.

- **⚠ BREAKING SDK 0.5.0:** `dar-cap-chat` and `dar-extension-sdk` add attributed turn starts; exhaustive chat-event matches must handle `TurnStarted`. Other workspace crates retain their existing versions.
- Local agent builds now validate each SDK/contract dependency against that crate's version, allowing SDK releases independent of the CLI version.

- Pi chat now distinguishes background continuations from submitted messages, preserving queued input and response order when autonomous work starts or fails.
- The chat SDK exposes turn origin so messaging extensions can deliver proactive replies without consuming a pending message's acknowledgement.

- Web chat now accepts attachments by dragging files onto the chat pane or pasting them from the clipboard, alongside the existing upload button; a hint reports files skipped past the eight-attachment cap.
- Web chat now shows previous sessions in a persistent left sidebar, keeping history browsing separate from the live conversation pane.
- The `dar dash` fleet view is now usable on phones: below 760px the agent sidebar collapses into a drawer opened by a hamburger button (closed by picking an agent, tapping outside, or pressing Escape) so the agent dashboard gets the full viewport width.
- A failing or timing-out `before_remove` hook now preserves the workspace for operator kills; hooks now consistently run in the workspace with the full hook environment, including `AGENT_RUN_ID`.
- Web chat now provides a read-only session history browser for earlier shared TUI/web conversations.
- Lifecycle hooks now run asynchronously with a default two-minute timeout; configure `hooks.timeout_ms` in `WORKFLOW.md` to change it.
- Scheduler jobs can now deliver completed results to registered communication sinks using explicit `deliver` targets; delivery failures are recorded as warnings without changing the job result.

### Added

- Scheduler jobs can run contained scripts directly, including script-only and wake-gated agent jobs, so deterministic scheduled work records process exit failures mechanically.
- Multi-select `question` prompts are now answerable: web chat toggles options and submits with an explicit Answer button, the TUI accepts comma-separated numbers for a multi-select question, and a question offering no options is answerable as free text in both surfaces.

### Added

- The opencode `question` tool is now supported end to end in operator chat: web chat renders each question as an interactive block (click an option or type a custom answer) and the TUI renders numbered options answerable from the input line; answers are delivered back to opencode and the block settles to answered/dismissed, including across page reloads and turn aborts.

### Fixed

- Opencode chat/runner sessions no longer fail to start when the local port reserved for the opencode server is claimed by another process in the brief window before the server binds it: the server spawn now retries with a freshly reserved port instead of surfacing "opencode server exited before becoming healthy".
- `dar create` / `dar init-build` now include `/cron/output/` in the generated agent `.gitignore`, so scheduled job output is not versioned.
- Cron jobs run by the opencode runner no longer show up as `error` in the Cron dashboard tab when they actually succeeded: `opencode serve` doesn't exit on `/instance/dispose`, so the runner's finish path force-kills it, and that forced shutdown is now classified as a normal exit instead of an abnormal one.
- Ctrl-C now stops `dar run` promptly even while a browser tab holds the web chat stream open: SSE responses end on host shutdown (with a 2 s backstop before the HTTP server is aborted) instead of graceful shutdown waiting for the tab to disconnect.
- Opencode chat sessions now survive dar restarts: the opencode backend resumes the same underlying opencode session (verified against its persisted store, falling back to a fresh session when gone) instead of silently starting a new one, while `/new` still forks fresh and pi/opencode backend switches never cross-resume each other's sessions.
- The opencode chat backend no longer echoes the user's own prompt back as an assistant message: opencode's SSE stream emits `message.part.updated` events for the user's prompt parts too, and these were previously mapped to assistant deltas like any other text part.
- The `dar __mcp-bridge` child spawned by opencode chat/runner agents no longer fails to start: the host now resolves its artifact vault once at boot and exports it as `DAR_ARTIFACT_ROOT` so descendants agree on the same path even when opencode sandboxes their `XDG_DATA_HOME` inside the agent root; previously the bridge exited immediately with "artifact root must be outside agent root" and opencode agents never saw any dar host tools.
- `WORKFLOW.md` `polling:` now accepts `poll_interval_ms` as an alias for `interval_ms` (matching agent.yaml's `orchestrator.poll_interval_ms`), and unrecognized `polling:` keys are logged as warnings instead of being silently dropped — a misnamed interval key previously fell back to the 1 s default and could exhaust tracker API rate limits.
- An older overlapping dashboard process can no longer remove a newer same-agent/workflow fleet presence entry during shutdown.
- Extension `data_dir` lookup now works for fresh agent folders by preparing the contained shared `data/` parent, so SDK callers no longer need to create it first.
- Scheduler jobs now consistently reject `timeoutMs: 0` from `cron/jobs.json`, HTTP mutations, and agent tools instead of accepting runs that time out immediately.
- Boot and `dar doctor` now reject zero-valued workflow polling, concurrency, timeout, and turn limits instead of accepting configurations that spin, disable dispatch, or terminate runs immediately.
- Chat transcript write failures now return or stream a recoverable error and settle active turns instead of panicking request or backend-forwarding tasks.
- Concurrent scheduler job changes from HTTP and agent tools no longer overwrite one another; memory and `cron/jobs.json` now retain every accepted mutation.
- Scheduler runs now report an error when their required output artifact cannot be written, keeping run-now responses and Cron status consistent with persisted output.
- Web chat now reports rejected sends and restores the message and pending attachments instead of silently discarding the draft or leaving the composer in a stale busy state.
- Rejected web and TUI chat turns no longer create phantom transcript messages or leave turns marked active; accepted turns still publish the user message before backend output.
- Orchestrator tracker read errors at turn boundaries and after normal worker exits now preserve work for a later retry instead of finishing it as non-active.
- Workspace skill discovery now ignores skill directories and files whose symlinks resolve outside the agent folder, preventing external files from entering system context.
- Abnormally exited orchestrator attempts are now closed in persisted run history before a retry is queued, so dashboards and restart cleanup no longer treat exited workers as live.
- Web chat dashboard no longer froze the page for seconds on load when a session had a long transcript; repaint is now coalesced per animation frame instead of per replayed event.
- Self-rebuild now deploys the binary via temp file + rename instead of overwriting `bin/dar`/`bin/dar.new` in place; in-place overwrite of an already-executed binary poisons macOS's per-inode code-signature cache, making every later launch (e.g. the MCP bridge) die with SIGKILL.
- Expanded thinking/tool blocks in web chat no longer collapse when new stream updates arrive.
- Ctrl-C no longer leaves an `opencode serve` child process running: extensions are now stopped on host shutdown (reverse registration order, best-effort under a short timeout) and web chat closes its live chat sessions there, so the opencode server is disposed and signalled instead of surviving the agent; the shutdown sequence also runs when a foreground exits with an error.
- An opencode `question` event whose payload cannot be read now surfaces as a chat error instead of being silently dropped, so a turn no longer stalls on a question the UI never showed.
- The TUI archive no longer lists opencode resume-marker files as selectable empty sessions.
- Docs corrected: tracker host tools (`linear_graphql`, `plane_api`) are available to passive agents via agent.yaml `tracker.use` alone, with no `WORKFLOW.md` required; the stale `--expose-graphql-tool` / `AGENT_LINEAR_GRAPHQL_TOOL` references have been fixed.

### Changed

- Linear HTTP responses now emit structured process, operation, status, attempt, and rate-limit telemetry without logging request contents or credentials.
- `dar-artifacts` is now published to crates.io alongside the other public
  crates — it became part of the SDK surface (`dar-cap-chat` and
  `dar-extension-sdk` depend on it), so registry-only extension builds resolve.

## [0.4.0] — 2026-07-19

### Fixed

- `dar self rebuild` now bootstraps through the freshly built binary: after
  building, it re-invokes the new binary's own `dar compose` (a new,
  lockfile-untouched subcommand) to detect composition drift, resolving the
  dar source checkout itself and passing it down via `DAR_SRC` so this works
  for agent folders outside the checkout. Only when composition actually
  changed does it refresh the lockfile and rebuild once more. One pass now
  picks up newly selected stock extensions (e.g. `chat-web`), self rebuild no
  longer fails with a stale `--locked` lockfile after a newer composer ran
  against the still-running old binary, and unaffected rebuilds no longer pay
  for an unconditional `cargo update` (and its network round trip) on every
  run. Live-rebuild restart confirmation now waits up to 300s (was 60s), since
  a composition-changed live rebuild can now run two full release builds.
- `dar dash`: agents are now reverse-proxied at `/agent/<port>/...` instead of
  being iframed over plain HTTP, enabling HTTPS fronts. HTML attributes, htmx
  verbs, and heuristic inline-JS URLs are rewritten while SSE/chat streams
  through unchanged. Proxied agents share the aggregator origin, so cookies
  and credentials are shared across agents. All dashboards on the host must be
  trusted: this prefix is a presentation convenience, not an isolation or
  security boundary.
- `dar dash` proxy now sends `X-Forwarded-Prefix` header and skips HTML rewriting for prefix-aware first-party pages (dashboard, cron tab, chat), enabling them to work behind the fleet proxy with SSE reconnect and attachments; regex rewriting retained as a compatibility fallback for third-party pages.
- `dar dash` proxy now forwards all request headers to agents except `Authorization` and `Accept-Encoding`, fixing SSE `Last-Event-ID` reconnect and HTTP `Range` requests through the proxy.
- `dar dash` agent liveness is now cached (~1s) instead of re-scanning the registry per request.
- `dar dash` proxy errors now log the target agent port and cause.
- Web chat send no longer crashes on non-HTTPS, non-localhost origins (e.g. tailnet hostnames) where `crypto.randomUUID` is unavailable.
- Web chat now follows `runner.use` and its model/provider for passive agents without an orchestration snapshot, instead of silently falling back to Pi.

### Added

- `dar self rebuild` with no arguments now rebuilds the live agent whose
  dashboard presence folder is the current directory, matching `dar build`'s
  default.
- Web chat accepts image and document attachments through multipart uploads, renders them inline, and supplies their local paths to the agent turn.
- Web chat now has a responsive phone layout with touch-friendly controls and contained tool, thinking, and code blocks.
- Web chat can compact the active conversation and shows backend-reported context usage.
- Chat tabs and the TUI now join one live agent-wide chat session, with shared
  transcript storage and browser stream fan-out.
- Shared chat now resumes the newest backend session, expires idle sessions
  lazily, and migrates legacy TUI sessions into an empty shared store.
- TUI Logs tab and `foreground: logs` output now prefix each line with the local date and time.
- Web chat transcripts persist per session and reconnecting clients replay missed events.
- Opt-in web chat dashboard tab with streaming replies and turn abort.
- Web chat now renders streamed thinking, tool calls and updating tool output,
  markdown, and errors in the transcript.
- Web chat honors `extensions.chat-web.enabled: false` as a runtime kill switch
  (the extension still links and loads but mounts nothing), matching the
  scheduler extension.
- Dashboard tabs can now declare themselves self-refreshing (the shell's 2s
  poll leaves them alone while active) and mark themselves as the default tab
  for passive agents; the web chat tab uses both, so agents without an
  orchestration loop open on Chat.
- Web chat UI redesign: full-height conversation layout with role labels,
  collapsible thinking and tool drawers, attachment chips, Enter-to-send
  composer with Shift+Enter newline, and inline code rendering.
- Web chat slash commands: `/compact` compacts the session context; `/new`
  starts a fresh session, clearing the transcript with a "Context cleared,
  started a new session." notice. `/compact` is likewise supported in the TUI
  chat, passed through verbatim to the backend CLI.
- Web chat busy indicator now appears in the transcript as a pending-reply
  placeholder under your message, with a randomly drawn whimsical status word
  (Pondering, Conjuring, Brewing, ...) and pulsing dots per turn.

- Added: live `dar self rebuild <agent>` triggers a trusted dashboard-host
  rebuild and confirms the restarted boot identity.
- Fixed: worker `self_update` relays target the live host's actual ephemeral
  dashboard port.
- Fixed: live rebuilds without `--workflow` now target the default process,
  and passive-agent presence no longer reports a nonexistent `WORKFLOW.md`.
- Fixed: `dar self rebuild` now reports rebuild progress and confirms success.
- Fixed: Codex and OpenCode TUI chats now receive the configured agent system
  files instead of silently dropping their identity context.
- Fixed: the web chat tab no longer breaks under the dashboard's periodic
  refresh — the transcript, stream, and composer draft now survive tab
  switches, and sending with Enter or Send no longer reloads the page.

- External workflows now expand `$AGENT_HOME` in `workspace.root` to the agent identity folder while relative roots and `{{ workflow.dir }}` resolve to the canonical WORKFLOW.md folder.
- Fleet dashboard: same-named workers using different workflow paths now get distinct, stable labels.
- Secrets: Plane and Linear requests now read agent-root credentials through a shared provider, so running host and MCP bridge processes observe valid `.env` rotations without `reload_secrets` while preserving process-env precedence, last-known-good fallback, child scrubbing, and redaction.

### Added
- Dashboard Cron tab: full-width redesign with humanized schedules ("daily at
  08:00", "every 15 min") and a relative next/last run summary, inline
  "Run now" / "Disable"/"Enable" controls per job, and a uniform-height row
  layout (each row shows only its 3 most recent outputs). Clicking a job's
  name, or its "all N outputs" line, opens a job-detail drawer with the full
  prompt and complete output history; clicking any output opens its full
  content in the same drawer.
- WORKFLOW.md prompt templates can now reference `{{ workflow.dir }}`
  (directory containing the resolved WORKFLOW.md) and `{{ workflow.file }}`
  (the WORKFLOW.md path itself), alongside the existing `{{ issue.* }}` and
  `{{ attempt }}` variables.
- Artifacts: `artifact.publish` now copies exports into host-private immutable storage under OS data home, instead of agent-writable `data/`. Publishing is limited to 25 MiB for cross-surface compatibility (including Slack). Delivery APIs validate canonical vault metadata and atomically claim each surface/origin destination before upload.
- Secrets: `reload_secrets` host tool refreshes only the invoking MCP bridge's
  local `.env` state. The live host independently applies valid `.env` changes
  on its next poll, refreshing opted-in caches such as the tracker without a
  restart. Secret values stay scrubbed from logs and child env.
- tracker-plane: new Plane issue tracker extension (`tracker.kind: plane` in
  `WORKFLOW.md`), scoped to a workspace + project(s) via `tracker.workspace` /
  `tracker.projects` (or the `extensions.tracker-plane` fallback:
  `workspace`, `projects`, optional `api_url`/`app_url`). Polls work items,
  skips issues blocked by non-terminal `blocked_by` relations, parks stalled
  issues to a needs-human state with a comment, and honours Plane's
  rate-limit headers. Auth via `PLANE_BOT_TOKEN` / `PLANE_OAUTH_TOKEN`
  (Bearer, preferred) or `PLANE_API_KEY` (`X-API-Key`). Exposes a `plane_api`
  host tool (host-held auth, structured errors, token redaction) so agents can
  call the Plane REST API, supports `tracker.mention` to target work items whose
  descriptions mention a Plane bot user, and `init-workflow.plane` /
  `export.plane` commands that scaffold a Plane `WORKFLOW.md` and snapshot the
  project's work items.
- CLI: `dar create` — front-door command that scaffolds an agent workspace
  (`agent.yaml` + `.gitignore`, plus `WORKFLOW.md` when the orchestrator loop is
  enabled), usable interactively or via flags. Fills the gap where nothing
  scaffolded `agent.yaml`.
- runner-builtin: zero-install builtin runner porting OpenAI-compatible
  streaming and tool calls into dar, kept optional behind stock extension
  feature gates.
- runner-builtin: builtin coding tools — Pi-like file and shell tools for
  zero-install agents, carrying image outputs through tool results for read
  parity.

### Fixed
- Web chat attachment paths given to the agent were missing the session
  directory, so the agent hit ENOENT reading any uploaded file.
- CLI: `dar build` agent-local binaries now link the opt-in web chat extension
  (and its chat backends) when `extensions.chat-web` is present; previously
  the section was silently ignored.
- CLI: standalone `dar self rebuild` now swaps the rebuilt binary and exits
  instead of re-executing itself indefinitely.
- Secrets: `dar run` now detects valid agent `.env` content changes on its poll
  tick, including removals and file deletion, and refreshes opted-in consumers
  without disrupting active work. MCP bridge `reload_secrets` now accurately
  reports its bridge-local scope.
- CLI: agent builds now link only the tracker selected by `tracker.use`, keeping
  unused stock trackers out of generated agent binaries.
- tracker-plane: treat Plane's `X-RateLimit-Reset` as a Unix epoch timestamp
  (like Linear) rather than a duration, so an exhausted rate-limit bucket sleeps
  until the real reset instead of hanging the tracker for decades.
- tracker-plane: a single work item's relations fetch failing (e.g. a 404 for a
  deleted item) no longer aborts candidate discovery for the whole project — that
  item is logged and treated as unblocked while the rest of the tick proceeds.
- tracker-plane: parking an issue to needs-human now succeeds even when the
  explanatory comment POST fails (the state move is what matters); the comment
  failure is logged instead of masking the successful park.
- tracker-plane: guard cursor pagination against a page that reports more results
  but returns no advancing cursor, which previously looped forever.
- tracker-plane: truncate HTTP error bodies on a UTF-8 char boundary so a
  multibyte Plane error message can no longer panic the tracker.
- tracker-plane: keep reconcile lookups from applying `tracker.mention`, avoiding false "issue file missing" cancellations when Plane's mention index omits an active work item.
- Scheduler: pass configured runner settings so cron jobs use the selected
  provider, model, and thinking level, and surface builtin runner errors instead
  of a generic exit code.
- Scheduler: pass the agent's system context (`AGENTS.md`, `system_files`, and
  workspace skills) into scheduled runs. Runners with a system-prompt channel
  receive it there; other runners get it prepended to the job prompt.
- Composer: omit `runner-builtin` unless `runner.use: builtin`, preventing its
  globally registered tools from colliding with pi MCP direct tools.
- Scheduler: capture streamed responses so successful scheduled runs no longer
  record an empty response, falling back to text deltas when a runner omits the
  final assistant event.
- Scheduler: populate the new `ToolOutcome` content field for error results to
  keep scheduler tools building.
- Scheduler: drive the turn-decision channel for turn-capable runners
  (pi/codex/opencode). A scheduled job's single-shot run now sends
  `TurnDecision::Finish` at the first turn boundary so the long-lived child
  exits cleanly instead of parking until `job_timeout` and being reported as a
  false `TimedOut`. Turn-opt-out runners (`cli`/`fake`) are unaffected (ALG-348).
- Web chat: a session reset is now persisted to the chat transcript, so
  connected browsers see the reset immediately and the notice survives page
  reloads (previously the reset event never reached SSE clients).

### Changed
- Web chat transcript labels agent turns with the agent's `name` from
  `agent.yaml` (falls back to `Agent`).
- Web chat composer redesigned around icon buttons: attach (paperclip) left of
  the input, send (arrow) right of it, and a stop button that appears only
  while a turn is running; the Compact button is replaced by the `/compact`
  chat command.
- CLI: `dar init-workflow` / `dar export` now route to the tracker-specific
  command for the resolved `WORKFLOW.md`'s `tracker.kind` (e.g.
  `init-workflow.plane`, `export.plane`), falling back to the
  tracker-agnostic command when no tracker-specific one is registered.
  Files/Linear behavior is unchanged.
- **⚠ BREAKING — config home**: the issue-loop config (tracker, polling, workspace) is no
  longer readable from `agent.yaml` — it lives entirely in `WORKFLOW.md`
  frontmatter now. `agent.yaml`'s `tracker`, `orchestrator`, and `workspace`
  top-level keys are removed from the schema and silently ignored if present
  (unknown keys); `agent.yaml` retains `id`, `name`, `runner`, `hitl`,
  `dashboard`, `foreground`, `providers`, `extensions`, `system_files`. The
  orchestrator loop now runs whenever the resolved `WORKFLOW.md` exists and
  its frontmatter validates (`tracker.kind` plus non-empty `active_states`/
  `terminal_states`); no `agent.yaml` gate. `dar create --orchestrator` and
  `dar init-workflow` no longer write the retired trio into `agent.yaml`.
- **`dar run`/`doctor`/`export --workflow <path>`**: one agent identity
  (`agent.yaml`, `.env`, system files) can now drive more than one
  `WORKFLOW.md` — "one agent, many hats." `--workflow` accepts a directory
  (its `WORKFLOW.md` is used) or an explicit `…/WORKFLOW.md` path; workflow
  identity is the canonical resolved path, so re-running the same value
  resumes its state. The default workflow (`<agent>/WORKFLOW.md`) keeps the
  legacy `<agent>/data/store.db` + `<agent>/logs/agent.log` layout
  byte-identical; a non-default workflow's run-history db + logs live under
  `<agent>/workflows/<key>/{data/store.db,logs/agent.log}` so concurrent
  workflows never share state, while identity paths always stay on the agent
  root. `workspace.root` now resolves relative to the WORKFLOW.md's own
  directory rather than always the agent root. A non-default `--workflow`
  process skips agent-singleton extensions (the scheduler) so one agent
  identity connects to that external surface at most once; chat backends work
  normally in `--workflow` processes. `dar dash` presence now tracks one live
  entry per agent + workflow, and a workflow's own dashboard header shows
  `id · folder · workflow`.
- **⚠ BREAKING — tracker project scope unified**: Linear's `tracker.project_slug` and
  Plane's `tracker.project` are replaced by one tracker-agnostic
  `tracker.projects` key in `WORKFLOW.md` frontmatter, accepting a scalar or a
  list. Linear matches project(s) with an OR-of-equality GraphQL clause
  (never an unverified `in`); Plane fetches and merges per configured
  project, with an empty/absent list still fetching the whole workspace as
  before. Multiple Linear/Plane projects can now be polled by one tracker.
  `dar export` requires exactly one configured project and bails clearly on 0
  or more than 1.
- Runners: spawn agent children with non-interactive git env (`GIT_EDITOR=true`,
  `GIT_SEQUENCE_EDITOR=true`, `GIT_TERMINAL_PROMPT=0`, `GIT_PAGER=cat`/`PAGER=cat`)
  so editor/pager/credential prompts auto-resolve instead of hanging the run until
  the stall guard parks it (ALG-291).
- Worker prompt: added Git Usage guidance steering workers away from
  interactive/TTY-blocking git commands (ALG-291).

### Removed
- Web chat no longer accepts the obsolete `extensions.chat-web.sessions_dir` config key (ignored since sessions became shared with the TUI); remove it from `agent.yaml` if present.

## [0.3.1] — 2026-06-29

Patch release: additive SDK/chat surface plus TUI session recall. No breaking
public-API changes.

### Added
- TUI: daily-driver Chat tab — multi-line editor, mouse scroll, status line (#71).
- TUI: session recall — resume newest session across restart (ALG-302), `/new`
  starts a fresh session (ALG-303), `session_list` (ALG-304), and
  `session_search` + `session_read` (ALG-305) tools.
- TUI: hydrate the Chat tab from the resumed session on launch (ALG-313).
- TUI: configurable chat turn timeout, default 60m (#84).
- SDK: shared agent-chat session params across all chat surfaces (ALG-315).
- system-context: extract agent identity into a substrate extension (ALG-312).
- init/build: auto-generate the agent `.gitignore` (ALG-306).

### Fixed
- SDK: preserve explicit chat-backend errors instead of masking them.
- composer: unify the SDK source in local builds; preserve agent identity.
- TUI: clear hydrated transcript on `/new`; bound `read_recent` hydration to a
  streaming ring buffer (ALG-313); drop coding framing from the passive chat
  preamble (ALG-311); fix chat system-prompt identity (#78).
- chat-pi: resume sessions via `--session`, not interactive `--resume` (ALG-309).
- tool-registry: stop redacting UUIDs as secrets.
- Fix pi subagent liveness tailing (#72).

### Documentation
- Refresh `AGENTS.md` for the v0.3.0 architecture.

## [0.3.0] — 2026-06-25

Project renamed **agentropy → dar**, the public extension SDK lands, and the
ecosystem grows: a scheduler, a host tool registry + MCP bridge, system-context
identity, a dashboard-tab contract, and portable agent builds.

### Added
- **SDK**: new `dar-extension-sdk` crate — the single dependency third-party
  extensions name; compose resolves stock crates by path.
- **Tooling**: host extension tool registry + MCP bridge wired to the codex, pi,
  opencode, and TUI-chat runners (ALG-260, ALG-261, ALG-263); a runner-agnostic
  shim transport with a C1–C7 conformance harness; tool-call observability with
  read/write metadata (ALG-263); validated JSON-backed mutation tools (ALG-262).
- **Scheduler extension**: cron jobs fire a runner and write output markdown
  (ALG-219); HTTP job CRUD with atomic persistence (ALG-222); hot-reload of
  `cron/jobs.json` (ALG-223); run-now and tail endpoints (ALG-224); read-only
  Cron dashboard tab (ALG-225); overlap-skip, timeout, and kill-switch guards
  (ALG-221); management tools (#69).
- **System context**: `system-files` resolver + config + retained topic + boot
  publish (ALG-270); orchestrator prepends system context to runner prompts
  (ALG-271); TUI chat consumes it (ALG-272); workspace `skills/` exposed to all
  runners; passive (tracker-less) agents supported.
- **Dashboard**: extension dashboard-tab contract (ALG-220); fleet aggregator
  via the presence registry (ALG-247); paginated run history (ALG-248);
  per-run dispatched runner + model shown (ALG-265).
- **Linear**: OAuth app tokens via `LINEAR_OAUTH_TOKEN` (ALG-268); delegate
  tracker targeting (#70); combinable issue filters (#36).
- **Builds**: portable / self-contained agent builds; agents compose their own
  binaries; subset stock extensions by config; bundle all runners per-agent
  build; hot-reload live agent config.

### Changed
- **⚠ BREAKING**: rename `agentropy` → `dar` across crates and registry deps.
- Remove the Claude Code runner (ALG-246).
- Guard self-rebuild swaps and roll back crash-looping self-updates.
- Mark internal crates non-publishable so only the public SDK closure ships.
- Refactors: split `runner-core` and hoist builders; share `cap-runner` default
  consts; decompose scheduler internals; dedup dashboard handlers.

### Fixed
- cli: load `.env` on the run path.
- TUI: wrap long log lines; show newest runs first in dash history.
- orchestrator: show the passive-agent dashboard URL.
- dashboard: log the real bind address; keep the paginated page across
  self-poll; order fleet agents by first-seen.

### Documentation
- Add the `dar-extension-sdk` plan; document self-contained agent builds; split
  the README into two build models.

## [0.2.0] — 2026-06-13

The runtime becomes extension-based: the shipped binary is assembled from an
explicit `dist` plugin list, capabilities move into contract crates, and a TUI
foreground with native chat backends arrives.

### Added
- **Architecture**: per-extension config and foreground selection via
  `agent.yaml`; host API two-phase boot; typed service-registry dispatch
  (ALG-211); foreground log frontend (ALG-214); extract runner/tracker contract
  crates; extract orchestrator + dashboard into extensions; move trackers into
  extensions.
- **TUI**: chat / logs / dash terminal foreground; chat reuses the runner model
  and provider.
- **Runners & chat**: opencode runner; live pi RPC turn loop; tracker-driven
  turn loop; runner turn contract (ALG-234); native codex chat backend (#27);
  native OpenCode chat backend (ALG-231); mid-turn steering (#26); canonical
  thinking/effort reasoning-level config (ALG-232, ALG-233).
- **Dashboard**: restore the run-detail drawer; render codex logs as a
  transcript; extension example + scaffold generator (#23).

### Changed
- **⚠ BREAKING**: assemble the binary from the `dist` plugin list.
- host: surface startup errors via a hook.

### Fixed
- host-api: merge root HTTP mounts instead of nesting.
- Numerous dashboard and runner log/UX fixes (drawer stickiness, history
  streaming, codex/opencode log structuring).

### Documentation
- Extension authoring guide; TUI foreground + chat config; align docs with the
  `dist` extension layout.

## [0.1.0] — 2026-06-11

First tagged release: the folder-scoped agent runtime and core orchestration
loop.

### Added
- Core orchestration loop (#6) with retry and stall semantics (#10).
- SQLite persistence for runs, events, claims, and heartbeats (#1).
- Runner abstraction — pi / claude / codex / cli / fake — with structured event
  capture (ALG-174).
- `LinearTracker`: GraphQL polling, project-slug scoping, rate limits (ALG-175).
- `WORKFLOW.md` frontmatter as orchestrator-loop config (ALG-172) and the
  default workflow prompt scaffold (ALG-176).
- Orchestrator HTTP API + websocket (#9); Linear webhook tick endpoint (#12);
  pluggable HITL notifier (#11); workspace lifecycle hooks (#7); Linear safety
  parking (#8).
- Dashboard run-detail UI (#14); workflow init Linear export tools (#13).

### Changed
- **⚠ BREAKING**: unify child env vars under `AGENT_*`.

### Fixed
- Align dispatch backoff exponent with the PRD; wait for stale workers to die at
  startup; record runs for failed dispatch attempts; honor Linear complexity
  rate limits.

[0.6.0]: https://github.com/tobalsan/dar/compare/v0.4.1...v0.6.0
[0.4.0]: https://github.com/tobalsan/dar/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/tobalsan/dar/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/tobalsan/dar/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/tobalsan/dar/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/tobalsan/dar/releases/tag/v0.1.0
