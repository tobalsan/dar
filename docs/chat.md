# Chat surfaces

dar has two operator chat surfaces — a terminal UI and a web chat — that share one live session.

An agent with `runner.use: agy` chats through `agy acp` on both surfaces.

## Silent replies (`NO_REPLY`)

An agent whose entire final reply is `NO_REPLY` (whitespace, `*`/`**`,
backticks and a trailing `.` tolerated) delivers nothing on any surface: web
chat, TUI, and channel extensions. The instruction is appended to the agent's
system prompt when it has identity files (`AGENTS.md` / `system_files`). Text
sent before a tool call in the same turn is still delivered. The backend's own
session history and the web transcript keep the raw `NO_REPLY` turn.

## Terminal UI (`foreground: tui`)

Set `foreground: tui` in `agent.yaml` to replace the plain log stream with an
in-terminal UI: a **Chat** tab (interactive operator chat with an AI agent
running inside the agent folder), a **Logs** tab (the same lines `foreground:
logs` would print), and a **Dash** tab (run snapshot + Stop/Pause/Resume —
present only when the orchestrator extension is linked).

```yaml
foreground: tui

extensions:
  tui:
    chat:
      backend: pi       # optional; default: follow runner.use, then pi
      command: pi       # optional binary override
```

**Chat.** Backed by a long-lived `pi --mode rpc` child (cwd = the agent
folder, so it can read issues, workspaces, and logs with its own tools), with
session transcripts kept under `data/chat/sessions/` (shared with the web
chat; old `data/tui/sessions/` transcripts are migrated on boot). The first
message is prepended with a context preamble (run snapshot summary +
`issues/` listing).
Backend resolution at first message: `extensions.tui.chat.backend` if set,
else the configured `runner.use` when it has a registered chat backend, else
`pi` (with a transcript notice when the runner had no chat backend; chat is
disabled with a banner when nothing is registered).

**Keys:** `Tab`/`Shift+Tab` cycle tabs. Chat: `Enter` send, `Esc` abort the
in-flight turn, `PgUp`/`PgDn`/`End` scroll. Logs: arrow/page keys scroll,
`End` re-follows the tail. Dash: `p` pause, `r` resume, `s` stop (run state
only — issue files are never touched).

**Quitting quits the whole agent:** `Ctrl-C` anywhere, or `q` on the
Logs/Dash tabs (on Chat it types a "q"), exits the foreground — which shuts
dar down and kills running children, exactly like Ctrl-C on
`foreground: logs`.

When stdout is not a terminal (piped/CI), the TUI degrades to the exact
`foreground: logs` line stream.

## Web chat (`extensions.chat-web`)

Opt-in browser chat on the agent dashboard. Add an `extensions.chat-web`
section to `agent.yaml` (`{}` is enough) and the dashboard grows a **Chat**
tab plus HTTP routes under `/chat`; without the section the extension mounts
nothing.

```yaml
extensions:
  chat-web:
    enabled: true      # optional runtime kill switch; linking is by section presence
    backend: pi        # optional; default: follow runner.use, then pi
    command: ""        # optional backend binary override ("" = backend default)
    idle_minutes: 5    # optional; close an idle conversation's backend after N minutes (default 5, 0 = never)
    tts:
      url: http://127.0.0.1:7880   # optional; local TTS server, enables the "Voice replies" button
      voice: iris                  # optional; voice name sent to the TTS server (opaque string)
      when_away: hold              # optional; hold (default) | play | pause
```

Voice replies: with `tts.url` set, a speaker button in the composer reads the
last reply of each finished turn aloud in the chat you are viewing (code,
links and tables are skipped). The server must answer `POST <url>/tts` with
`{"text": "...", "voice": "<name>"}` (text max 1000 chars; `voice` is optional
and only present when `tts.voice` is set) as `audio/wav`. The browser calls it
through `POST /chat/tts`, never directly. The proxy always drops any `voice`
the browser sends and adds the configured one. Invalid JSON gets a 400. Off by default, remembered per browser.
Each assistant message also has a play/stop button that reads that one message
aloud, whether the toggle is on or off. Only one message plays at a time.

`tts.when_away` sets what happens when the tab is hidden or unfocused. An
unknown value stops the agent at startup.

- `hold` (default): a reply that ends while you are away waits and plays when
  you come back. Speech that has started continues when you leave.
- `play`: the reply plays at once, even while you are away. Nothing is held.
- `pause`: like `hold`, and speech also pauses when you leave. It resumes at
  the same chunk when you come back.

Stop, turning voice off, sending a message, and switching chats always stop
speech and drop the held reply. Only one browser tab speaks a given reply.

Idle conversations: after `idle_minutes` with no running turn, chat-web closes
that conversation's backend process. Transcript and backend identity are kept;
the next message transparently resumes the same saved conversation, including
after a host restart. Conversations whose backend never reported a session
identity (e.g. codex) are never closed by idle cleanup and start fresh after a
host restart.

Backend resolution matches the TUI: `backend` if set, else `runner.use` when
that id has a registered chat backend, else `pi`. An open web chat resumes its
backend session on the first message after a host restart: slot-to-backend
bindings are saved in `data/chat/slots.json`. Slots without a known backend id,
or whose backend session file was deleted, start fresh. The shared `main` slot
still starts fresh at each process boot; the TUI resumes the newest backend
session by mtime. Web replay lives at `data/chat/sessions/<slot>.jsonl`; backend
sessions stay under `data/chat/sessions/`, with titles/archive state in
`data/chat/sessions-meta.json`.
Turns stream into every open browser tab, and reconnects replay missed events
(SSE with `Last-Event-ID`). Attachments are uploaded via
multipart `POST /chat/{session}/upload` (max 8 files, 8 MiB body) and stored
under `data/chat/uploads/`; the agent turn receives their local paths.
Assistant turns are labeled with the agent's `name` from `agent.yaml` (falls
back to `Agent`). An optional top-level `avatar` in `agent.yaml` shows next to
the name in the chat header and above the new-chat invite: an emoji
(`avatar: "🦉"`), an `http(s)` image URL, or an image path relative to the
agent folder (`avatar: assets/avatar.png`; png/jpg/gif/webp/svg), served at
`GET /chat/avatar`. Paths outside the agent folder are ignored. The avatar
also becomes the browser favicon and the apple touch icon; without an avatar
the page keeps its default icon.

**Notification sound.** A short sound plays when a turn finishes. The bell
button in the dashboard tab bar turns it on or off for all chats. To give an
agent its own sound, put an audio file in the agent folder and name it with a
top-level `notification_sound` in `agent.yaml`
(`notification_sound: sounds/ping.mp3`). Use mp3, wav, ogg, or m4a. Chat web
serves the file at `GET /chat/notify.mp3` and reads it again for each request.
A change needs no restart. If the file is missing or outside the agent folder,
chat web plays the default sound.

**New chat.** An empty chat shows a short invite with the composer centered
below it; the composer glides down to its dock once the first message is
sent. The header's **New chat** button (or `/new`) starts a fresh chat; the
previous one stays in the sidebar.

**Composer.** Attach (paperclip), send, and a stop button that appears only
while a turn is running. Files can also be pasted or dropped anywhere on the
chat; pending images show as thumbnails. Messages sent while a turn is
running are queued by the backend. Slash commands: `/stop` aborts the running
turn, `/compact [instructions]` compacts the session context natively on every
backend (codex ignores the instructions), `/new` starts a fresh chat.
The header shows the open conversation's title, or **New chat** until it has
one. A context ring beside the composer shows backend-reported usage: hover,
focus, or tap it for token counts and the percentage. It turns amber at 70%
and red at 90%; from 70% a hint suggests `/compact`. Backends without a known
context window show an empty ring with the token count only.

**Transcript.** Assistant replies render as GitHub-flavored Markdown (tables,
code blocks, lists, blockquotes; raw HTML is escaped and output sanitized,
links open in a new tab). Tool calls and thinking are collapsible, tool rows
showing a one-line argument summary. Messages carry timestamps; a stopped turn
is marked **Interrupted**.

**Sidebar.** Lists saved sessions grouped by recency (Today, Yesterday,
Earlier this week/month, then by month) with relative times. The search icon
beside the sidebar toggle, or **Cmd+K** (**Ctrl+K** on Windows and Linux),
opens a search palette while the Chat tab is visible. Search finds all your
words in any order across titles and user or assistant messages, including
archived conversations. Up to 50 results show title matches first, then
content matches with snippets, newest first in each group. Use the arrow
keys and Enter, or click a result, to open it; Escape or a click outside closes
the palette without changing your draft.
Clicking a session resumes it live: its history is replayed and the next
message continues that backend session. Hover a row to rename, archive, or
delete it (delete is permanent and removes the backend session file).
Archived sessions move to a collapsible **Archived** section. After the first
reply, a session is titled automatically (3–6 words) by a one-off call to the
same backend and model, in the background; it never blocks the chat or
appears as a session itself. The sidebar collapses to a rail (remembered per
browser) and becomes a slide-in drawer on narrow screens.

Session routes (all under `/chat`): `GET /sessions` lists sessions,
`POST /main/resume` `{"id": ...}` resumes one, `PATCH /sessions/{id}`
`{"title"?, "archived"?}` renames/archives (empty title clears it), and
`DELETE /sessions/{id}` deletes.

### MCP App views

`artifact_publish` shows published files directly under the tool call with all
five backends: pi, codex, opencode, agy, and builtin. No `mcp.json` is needed.
Publish a report instead of running `open`; an optional `title` labels its
frame, otherwise the filename is used. HTML renders with styles and scripts,
Markdown as sanitized formatted text with Mermaid diagrams, PDFs as pages,
images (including SVG) as images, and text/code as preformatted text. Other
formats show a file card. The artifact header shows its title, type, and size.

The frame's **Download** button saves the exact original vault bytes. Publishing
the same filename in the same conversation updates its existing view; a different
filename gets a separate view. The view moves to the latest tool call and reloads there. Each older call shows a quiet "newer version below" line. Click it to scroll to the view, or to highlight the view in the side panel.
Reload and saved-session replay restore views while their result records exist
(30 days). A missing or unreadable file leaves the text fallback and a short error.

On screens wider than 760 px, every live publish opens its view in the side panel,
replacing the previously expanded view, including when the same file is published
again. A compact "Open in side panel" card remains in the transcript; click it to
find the panel. Closing the panel restores the inline view. Reload, reconnect,
and session replay keep artifacts inline; narrow screens do not auto-open.

**PDFs.** PDF.js renders pages at the view width, with a page count and accessible
page labels. The first 50 pages are shown; download the file for all pages of a
longer document. Pages are drawn at high resolution for expansion, but are not
redrawn on resize. Inline PDFs have no text selection, search, zoom controls,
forms, or annotations; **Open in browser** provides the browser's PDF tools.
PDF.js loads from jsDelivr. Offline, after a 10-second import timeout, or when a
PDF is invalid, damaged, password-protected, or fails rendering, the file card
remains available. Fonts not embedded in the file may use a system font or fail
to display. Some CJK documents need unavailable CMaps. Images requiring Wasm
decoders (including some JPEG 2000 and JBIG2 images) may be absent even when a
page renders.

**Markdown.** Mermaid code blocks render with Pele from jsDelivr. A failed load
or invalid diagram leaves the source as code. Plain Markdown loads no CDN script
and works offline; raw HTML remains sanitized. Links and internal anchors work
as in HTML reports.

**Open in browser** opens HTML, rendered Markdown, PDF, images, and text/code in
a new tab on the sandbox origin. HTML keeps its styles, scripts, and allowed CDN
assets; PDFs use the browser's viewer, and text/code opens as plain text. Other
binary types (such as zip and docx) offer Download only. Each click obtains a
fresh URL, even after the embedded view has been open for hours. A blocked popup
or failed request shows a short error in the view header.

HTML, Markdown, and PDF reports run in an additional opaque-origin frame.
Only embedded Dar code and vendored Markdown/sanitization libraries run in the
viewer; PDF.js, Pele, and report scripts run in the opaque report frame.
Scripts, styles, and fonts
can load from jsDelivr, cdnjs, unpkg, and Google Fonts; fetch, XHR, and WebSocket
connections are blocked, including to those CDNs. This is not a complete guarantee
against data leaks. Reports can follow internal anchors and open HTTP(S) links
in a new tab. They cannot use the viewer's tool bridge. Only single files are
supported: relative assets, editing, and version selection are not included.
HTML, Markdown, and SVG tabs also have opaque origins; browser tabs do not grant
reports fetch, XHR, or WebSocket access. Artifact views cannot post chat messages
or update model context. Open requests and refused calls are audited.
Slack and WhatsApp still upload files; other surfaces keep text. With agy, they
get no file, because agy drops resource links. An `opencode` chat has the same
limit: OpenCode turns the resource link into text.

**Web previews.** `web_preview {url, title?}` shows a live web page inline and in
the side panel with pi, codex, opencode, agy, and builtin. No `mcp.json` is needed.
Use it for a local dev server or a public HTTPS page. The header shows the title
or host, **Open in browser**, and **Expand**. Above the page, the URL, **Reload**,
and **Open** remain available even if the browser blocks the frame. Forms and
links work inside the page; popups and `target="_blank"` links are blocked.
The page keeps its own origin, storage, cookies, and HMR WebSocket connection.

The agent host makes a GET request with a five-second timeout before publishing.
Any `X-Frame-Options` header or enforced CSP `frame-ancestors` directive other
than `*` produces a link card explaining that the site refuses framing.
Report-only CSP is ignored. A connection error or timeout produces a card saying
the page did not answer from the agent host. HTTP error pages can still render.
The model's text reports this header check, not proof that the browser displayed
the page. Browser policy, changing headers, or local network access rules can
still block it; use either Open action in that case.

An actual tailnet HTTPS chat check on 2026-10-23 with Chromium 151.0.7922.34
and an HTTP `dar.localhost` sandbox did not display the localhost preview.
Local-network permission was initially `prompt`; explicitly granting it did
not change the result. The outer sandbox received no referrer and stopped at
its existing referrer check before creating the content frame. This does not
establish whether the page itself would load with an HTTPS sandbox. The header's
**Open in browser** action remains available when the embedded view cannot load.

Dar does not proxy the page. `localhost` means the browser's machine when the
browser loads it, and the agent's machine during the header check. For a remote
agent, provide a browser-reachable URL such as a tailnet HTTPS address.
Only HTTP and HTTPS URLs without usernames or passwords are accepted. Plain
HTTP is limited to `localhost`, `127.0.0.1`, and `[::1]`. Up to five redirects
are followed with the same URL rules, and the view shows the final URL.
Chat, dashboard, and sandbox listener URLs are refused by the view host.

Publishing the same final URL without its fragment updates the existing view
and its framing policy; different URLs keep separate views. Live frameable
previews auto-open the side panel above 760 px. Link cards do not auto-open.
Reload, reconnect, and replay restore previews inline while result records
exist. Older calls link to the newer version. Other chat surfaces retain the
short text result and URL.

Each preview view can frame only its approved page origin and cannot read
artifacts, call tools, post chat messages, or update model context. View calls
are audited. The framed page cannot read the chat DOM or send Dar view messages.
Local dev servers on the chat hostname can share its cookies because cookies
do not separate ports; this accepted local exception does not grant DOM or
view-message access. Third-party sites may lose logged-in sessions when browsers
block cross-site cookies.

Tools from servers in `mcp.json` that declare an MCP App appear as a framed
view under their tool call, labeled with the server name. The view receives
the tool arguments before the full result, once its initialization finishes.
Inline height follows the view's size reports, within a host cap.
**Expand** displays the app in a resizable panel alongside the chat; the
composer remains usable. Close the panel to return inline. App-requested
fullscreen is available unless the app explicitly lists display modes without
fullscreen; omitting the list permits both inline and fullscreen views.

A second call to the same server and resource updates the open view. The new
tool row links to that view. Reload and saved-session replay restore the last
input and result for each reused view; user edits inside the app are not
persisted. Missing result records, a stopped server, or a missing HTML
resource retain the tool's text fallback.

```yaml
extensions:
  chat-web:
    apps:
      # Defaults to dashboard.bind.
      sandbox_bind: 0.0.0.0
      # Defaults to dashboard.port + 1; ephemeral when dashboard.port is 0.
      sandbox_port: 7879
      # Optional shared browser-visible origin, without a path.
      # sandbox_origin: https://agent-apps.example.net
      # Keys are mcp.json server IDs, or dar for built-in artifact/preview views.
      sandbox_origins:
        tldraw: loopback
      # Servers whose apps require a fresh view for every call:
      no_reuse: [tldraw]
```

The tested tldraw app did not reliably execute a second result in the same
view; use a fresh view per execution. Other servers reuse views by default.
Both lists accept server IDs from `mcp.json` and `dar` for artifact/preview views;
Dar has no built-in vendor exceptions.

The second HTTP listener serves the sandbox proxy and app documents, never
the chat. Dar assigns each server a browser-visible origin and checks that
assignment on both routes. With an ephemeral sandbox port, it publishes the
actual bound port. By default, local apps use
`http://<server>.localhost:<sandbox_port>`; views from one server share
origin and storage, while different servers use different hostnames.

The example sets `loopback` for the MCP server named `tldraw`. Dar then
uses `127.0.0.1` for its view when chat is on `localhost`, and `localhost`
when chat is on `127.0.0.1`. See [MCP](mcp.md) for the reasons. Ports do not isolate cookies, and sibling remote
hostnames can share cookies. Dar uses the Public Suffix List to reject
overlapping cookie domains between chat and apps, and between servers in
isolated mode. This also rejects parent-child hostname assignments. The
local `localhost`/`<server>.localhost` arrangement is verified in Chromium;
other browsers need separate validation. Invalid assignments show an error
and retain text fallback.

For TLS termination or remote access, proxy separate app cookie domains to the
sandbox listener and configure their browser-visible URLs in
`sandbox_origins`. An explicit global `sandbox_origin` is a shared-origin
exception: servers without per-server overrides share its storage and
cookies. App and chat cookie scopes must always remain separate, for example
`https://agent-apps.example.net` beside `https://agent.example.com`.
Local tldraw rendering does not guarantee rendering on a remote domain.
When Docker's host `SANDBOX_PORT` differs from the container port, use
browser-visible ports in these overrides; see [Docker sandbox](sandbox.md).

An app can post a user message, update selection context for the next turn,
call app-visible tools on its own server, read its server's resources, and
open HTTP(S) links in a new tab. Context is added at the common submission
point for pi, codex, opencode, and builtin, and cleared after the backend
accepts that message. A failed submission keeps the context for retry.
See [MCP servers](mcp.md#mcp-apps-in-web-chat) for visibility, audit, OAuth,
and compatibility limits.

When the agent is passive (no orchestration loop configured), the dashboard
opens on the Chat tab by default; the composer sends with Enter (Shift+Enter
inserts a newline), and while the chat tab is active the dashboard's periodic
content refresh is suspended so the conversation and draft are never torn
down.
