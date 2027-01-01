# gertie, design document

gertie is a fast, lightweight, performant AI coding-agent harness with a native GPU-rendered UI,
written in Rust. It competes with opencode and is deliberately different in three ways: a
headless core that is a *library* (embeddable in CLI, server, CI, editors), GPU-native UI via
GPUI instead of a TUI, and safety/context/subagent design treated as product features rather
than afterthoughts.

Status: design settled 2026-10-24 through a full design review. Decisions below are final
unless amended in this document.

## Identity

| Decision | Value |
|---|---|
| Name | **gertie** (crate prefix `gertie-*`) |
| License | MIT |
| Primary audience | eventually broad; v1 optimized for the developer who runs local + API models |
| Platforms | Linux first (Wayland/X11 via gpui), macOS second, **no Windows in v1** (documented, not half-supported) |
| Telemetry | **Zero.** No analytics, no phoning home, ever. Opt-in anonymous crash reporting may be considered later; privacy is a marketing axis, not a concession. |
| Voice | **No em dashes** in anything gertie writes (prose, lists, commit messages). Exceptions: punctuation inside quotations, code, and ranges. Backed by the instruction layer (see Subagents). |

## Architecture

Four crates, one workspace:

```
gertie-core/       agent loop, sessions, permissions, checkpoints, subagent machinery, the `agent` tool
gertie-providers/  the Provider trait + implementations (OpenAI-compatible first)
gertie-tools/      built-in tools + MCP client
gertie/            gpui-kit frontend binary
```

Rules:

- **`gertie-core` has zero UI dependencies** and is embeddable from a plain CLI. This is what
  makes the "better than opencode by construction" claim real: one core, many shells, and
  `gertie run [PROMPT]` is the proof, a headless shell over the identical bootstrap.
- The **Provider trait is the most important API in the project.** It is designed around a
  typed *event stream* (token, tool-call delta, usage, done, error), not around any vendor's
  JSON shape. OpenAI's wire format is an adapter, never the foundation.
- Tool calls are normalized inside the provider layer. Neither the loop nor the UI ever sees
  raw vendor deltas.
- The `agent` (subagent) tool lives in `gertie-core`; the tool trait supports "a tool that
  runs a harness" (async, cancellable, streams events) from day one.

## UI framework

**gpui-kit** (Longbridge's `gpui-pre` namespace + gpui-component widgets), version line 0.11.x,
the distribution proven in `~/Documents/riddim`. Chosen over vendoring zed main (the
`~/Documents/kumaui` approach: 95 MB vendor, hand-mirrored `[patch.crates-io]`, toolchain
lockstep) because a text-heavy workbench is exactly what gpui-component ships widgets for.
All imports go through the `gpui_kit` re-export boundary so a distribution swap touches only
the `gertie` crate. Track Zed's toolchain per the gpui-pre requirement.

## Roadmap

Shipped (M0–M5), in order:

- **M0, skeleton**: workspace + GPUI window with input and streamed message list.
- **M1, streaming chat**: Provider trait, OpenAI-compatible implementation (covers ppq.ai,
  OpenRouter, Groq, Together, Ollama, LM Studio, vLLM…), TOML config with named endpoints,
  SQLite session sidebar, resumable sessions.
- **M2, agent loop**: tool calling over the event stream, core tools + approve/deny with
  inline diffs, workspace checkpoints.
- **M3, harness depth**: permission broker, token accounting in the status line, compaction
  (80% trigger, in-memory summary view), MCP client (stdio, tools capability).
- **M4, work, not chrome**: system-prompt framing, runtime skills (SKILL.md + `load_skill`),
  the permission broker (leader *and* subagent asks through one queue), TOML agent types
  (`[[agents]]` → `agent_{name}` tools, depth-1 structural, brief-file dispatch).
- **M5, reach**: `web_fetch` / `web_search` (graceful disable) / `search_history` (FTS5),
  opt-in Landlock sandbox for bash children, UX/security/performance hardening passes.
- **Post-M5, the deferred row**: built-in agent registry (8 types, config replaces by name),
  `gertie run` headless mode (piped-safe approvals, `--config`/`--yes`/`--help`), session
  rename + delete in the sidebar, and subagent runs persisted as child sessions (`parent_id` +
  `kind` columns, brief + report as rows).
- **M6, memory + instructions** (shipped 2026-10-31; `docs/memory.md` is the user guide):
  markdown memory tiers (project + global) with a derived SQLite/FTS5 sidecar, the `memory`
  tool (`memory_20250818` surface, both wires), frozen-index injection after the static system
  prompt, `search_memory`, compaction/settle-hooked extraction as review-inbox delta ops, and
  the thin dreaming pass on the startup sweep (no-model, changelog-per-dream). Ledger gains
  cached-token columns; the metric is cached-input share. Defaults amended in flight:
  extraction and dreaming ship **on** (7-day cadence, empty-store cost is zero, discovery
  beats caution); proposals only apply through the review inbox, which is what makes
  default-on safe.
- **M7, the UI pass** (shipped 2026-10-31): posture-ring safety (de-escalation-only chip, the
  palette + confirm card as full access's only path), the memory surface (footer word,
  panel, ▲/▼ voting as the counters' only writer), the first-run state, composer
  @-mentions, attention marks (● ⏸ ✓ on tabs then, on sidebar rows now), Ctrl+F in-transcript find + copy on assistant
  turns, the footer's compaction line, the `[turn]` budget dial (defaults 60 + 10,
  panel-editable), and the polish items (popup arrow-key navigation, vote feedback in the
  panel rows, find's row highlight). Full record in the Deferred row below.
- **M8, the settings dialog and the release review** (shipped 2026-11-27): settings
  rebuilt as a modal over the whole window (four sections in a left nav, Chat first,
  saves as you touch a control through `toml_edit`, Escape or the corner ✕ closes), the
  release review it caught (MCP saves no longer strip `args`/`env`; the Search section
  actually writes `[search]` now), the memory defaults made true (extraction and dreaming
  on when `[memory]` is absent, the DESIGN.md amendment the getters had missed), a
  reread of a cited file re-verifies the consulted entry (failed reads don't), the
  workspace-following check/memory/root (follows the chat's workspace), Enter queues
  follow-ups and steers can't vanish, images survive reloads and mid-turn sends, a
  screenshot tool whose captures stay in the cache (30-day sweep) and out of the
  workspace, the folded sidebar and icon rail, boot-stage tracing (`GERTIE_BOOT_TRACE`),
  and home-rooted launches resume the newest unsettled conversation wherever it lives.


The original "Deferred" row, every item shipped or decided:

- Worktree tabs shipped (now a worktree chat, the "New worktree chat" sidebar row;
  the tab bar is gone): a chat rooted at its own git worktree
  (`<repo>/.gertie/worktrees/tab-N`, branched from HEAD, excluded via the local exclude,
  never the user's .gitignore). Built-ins and agent tools re-root per tab; web/history/MCP/
  skills carry over by name instead of duplicating connections. Worktrees persist across
  runs (agent work is never deleted behind your back); reopen reuses by name.
  The tab's branch is named from the session's first message, the temporary
  `gertie/tab-N` renamed to the message's slug (`gertie/fix-the-flaky-widget`) under the
  prefix the repo's overlay sets (`[worktree] branch_prefix`, default `gertie/`; anything
  git-hostile falls back). Only gertie's own temporary branches are renamed: a checked-out
  branch is the user's, the main checkout is never touched, and any failure (a taken slug,
  a message with nothing sluggable, a git refusal) leaves the temporary name standing,
  the naming is a courtesy, never a gate. Cleanup is policy plus report:
  `[worktree] cleanup_idle_days` in the *user's* config (the repo never sets deletion
  policy) lets `gertie doctor --clean-worktrees` remove idle gertie-made worktrees,
  and only clean, fully-merged ones; plain `gertie doctor` prints the same ledger
  report-only, every entry removed or kept and why.
- **What a new worktree starts with (#22).** Git leaves out what it ignores, so a fresh checkout has no `.env` and no `node_modules`. Three settings per repo fix that, once, when Gertie makes the worktree: files to copy, folders to link to the main checkout's, and a command to run after. The repo's overlay may name the first two (`[worktree] copy`, `link`), and yours are added to them (`[worktree.workspaces."/path"]`, or New worktrees in Settings). The command is only ever yours: one in the overlay is ignored, and the window and `gertie doctor` say so. Paths are literal and git must ignore them; anything that leads out of the repo, by `..` or through a link, is refused and named in a notice, and a missing one is skipped. Nothing already in the worktree is replaced. The command runs in the background without your API keys and outside the bash sandbox, for up to half an hour, and its last lines land in the chat; a failure is said and the chat works on. With the sandbox on, a command in that worktree may also write the linked folders, since a build there has to.
- *Settings UI*: shipped as a settings panel, the live config visible in-app (endpoints,
  sandbox, search, MCP, skills, agents, config path), with the theme as the one writable
  setting (persisted outside config.toml). The config file remains the single source of
  truth; in-place TOML editing stays out on purpose (comment/unknown-key round-trip risk
  for zero capability the file doesn't already provide better).
  *Superseded:* TOML editing is in, the panel edits endpoints (with keys), the default
  endpoint, sandbox, MCP servers, and agent types, written through `toml_edit` so comments and
  unknown keys survive the round trip (`ConfigEdits`). *Superseded again:* every
  setting applies live. A save reloads the bootstrap, rebuilds each open chat's tools for its
  folder (sandbox, agents, search, memory tools) and hands it the new budgets, check, guidance
  and default mode; a running turn rereads them at its next round through a shared
  `LiveSettings`. Changed MCP servers reconnect off the UI thread and every chat takes their
  tools when they are up. The permission mode is live too: each chat owns its `ModeScope`, the
  loop rereads it before every call, workers inherit it call by call, and a looser mode settles
  the approvals waiting now that it covers (`mode_allows`, the loop's own rule). Questions,
  memory proposals and posts still wait for you.
  Changes save as they are made (no Save button): switches on click, the endpoint,
  server, and agent forms on their own Save or Add, removals at once, the turn budgets
  on Enter or leaving the field. Where a value comes from (your config or the project
  overlay) is a note under its switch, not part of the label.
- *Token ledger*: sessions persist input/output token totals (one UPDATE per Usage
  event). A resumed chat's header shows its whole spend, not just since reopen; the
  settings panel shows the all-sessions total (chats + worker runs). Prices-per-model
  stay out on purpose, they rot; tokens don't.
- *Native Anthropic wire*: shipped, `wire = "anthropic"` per endpoint selects the
  Messages API adapter (the Provider trait's second wire): system text top-level,
  `max_tokens` required, tool results as user-message blocks, `x-api-key` headers,
  content-block SSE normalized to whole tool calls.
- *Plugin surface*: declared, not built, gertie's extension points are MCP servers
  (external tools, stdio transport), TOML `[[agents]]` (custom subagents with pinned
  models *or endpoints*), and SKILL.md skills (runtime behavior). A second plugin mechanism would
  duplicate MCP for no capability MCP doesn't already provide.
- *Google/Gemini*: no native adapter, Gemini exposes an OpenAI-compatible endpoint
  (`generativelanguage.googleapis.com/v1beta/openai/`); gertie speaks it today with
  `wire = "openai"`. Anthropic's native wire shipped because its protocol genuinely
  differs; Google's compat layer makes an adapter dead weight.
- *The UI pass (M7, shipped 2026-10-31)*: seven PRs amending earlier decisions on purpose. The posture ring is
  de-escalation-only: clicking the chip can never reach full access (auto wraps home),
  the palette command plus a confirm card is the only path, and the tooltip names each
  mode's meaning. Rule: escalation costs a keystroke of intent, de-escalation is
  frictionless. Memory has a surface: the footer's `memory N` word opens a panel with
  ▲/▼ voting, the helpful/harmful counters' only writer and the input to dreaming's
  retirement. First-run: the empty transcript names the blocking fact (no endpoint
  offers "Add an endpoint") or gives the one-line tour, never a wizard. The composer
  gains @-mentions (workspace file picker; arrows walk it, Enter takes the walked row,
  the walk resets only when the query changes). Tabs carry attention marks (● running,
  ⏸ limited, ✓ done-unseen, cleared on activation); with the tab bar gone they are
  sidebar dots (green running, blue done-unseen, the pause icon for limited). Ctrl+F finds in the transcript with
  a live count and wrapping walk; assistant turns carry copy beside quote. The footer
  names the coming compaction's tail (imported from `KEEP_TAIL`, so footer and loop
  cannot disagree). Turn budgets are config (`[turn] max_tool_rounds`, default 60 then, none for a chat since #179 (below),
  `grace_rounds` 10, shown and editable in the panel, empty field = the default) after
  long sessions kept tripping the old 25-round stop; the pause valve stays. Polish:
  popup arrow-key navigation shared by slash and mentions, votes speak through the
  panel rows instead of notices, the find bar marks the current match's row.

## Providers

- v1 standard: any **OpenAI-compatible** endpoint (daily driver: glm-5.3-flash via ppq.ai).
- One `Provider` trait; streaming everywhere; cancellation mid-stream.
- **Retry policy**: auto-retry with exponential backoff + jitter on 5xx/connection errors (3 attempts). A 429 gets 4 attempts with waits of 2s, 8s and 20s (a quarter either way), never shorter than the server's `retry-after-ms` or `retry-after`; an ask over a minute is a quota, and the turn ends limited at once. The wait shows in the status line (`Event::Waiting`). **Never** auto-retry 401/403, surface immediately.
- **Reasoning effort** per endpoint (`reasoning_effort`: low to max), sent as `reasoning_effort` on the OpenAI-compatible wire and `output_config.effort` on the Anthropic wire. Unset sends nothing, so a server that rejects the field never sees it. Mid-stream failure: resume if the provider supports it, else retry the request and show the user exactly what was lost. Every retry visible in the UI, never silent.
- Per-request model routing and cost/token accounting per session are first-class.

### Endpoints and models

An `[[endpoints]]` entry today fuses the connection (`name`, `base_url`, `wire`, the key)
with one model (`model`, `context_window`, `vision`, `reasoning_effort`). That is right for
a host serving one model and wrong for an aggregator, where one connection and one key serve
many. Repeating the URL and the key per model invites drift: change one copy of `api_key_env`
and the others quietly rot.

Split them. The endpoint is the connection. The models are a list inside it, each carrying
the model-scoped fields.

```toml
[[endpoints]]
name = "ppq"
base_url = "https://api.ppq.ai/v1"
api_key_env = "PPQ_API_KEY"
model = "glm-5.3-flash"          # the connection's default model

[[endpoints.models]]
model = "flux-1.1-pro"
output = "image"

[[endpoints.models]]
model = "gemini-2.5-flash-image"
output = "image"
```

A reference to an endpoint stays a bare name and means its default model, so every existing
config keeps working untouched: `default_endpoint`, `scout_endpoint`, `extract_endpoint` and
an agent's `endpoint` are bare names today and keep their meaning. A qualified
`"ppq/flux-1.1-pro"` names one model inside the connection, the same `name/model` the
provider already prints in its label.

The connection keeps `name`, `base_url`, `wire`, `api_key`, `api_key_env`. The model keeps
`model`, `context_window`, `vision`, `reasoning_effort`, `stall_timeout_secs`, `memory_writes`,
`tool_guidance`, `workspace_state`, and the new `output`.

The model-scoped fields keep their per-entry meaning. On a model inside a connection they
describe that model and override nothing. `discover` already keys the context window on
`(base_url, model)`, the same seam this makes explicit.

**Fallback stays per connection.** `resolved_endpoints()` walks the list as a fallback chain,
and a dead connection falls through to the next connection, never to a different model on the
same connection and never across `output`. A chat turn that loses its endpoint must not be
answered by an image model. Models are addressed by name, not queued for fallback. The chain
also dedups and compares by `name`, so a model entry must never join it under a bare name.
`fallback = false` on an endpoint keeps it out of the chain (`chat_chain()`), for a model you only want on purpose; it still answers as the default or where an agent names it.

**Retry with another model.** Under the latest reply, "Retry with {name}" (the endpoint's name in the config) asks one other chat endpoint (`retry_endpoint()`: the first with `fallback = false`, else the next one listed) the same message. The reply it replaces leaves the chat and the history, files stay as they are. That request runs supervised whatever the chat's mode, unless you pick a mode by hand, and the model button and mode chip say so while it runs. The next message goes back to the chat's own model. It is a click, never automatic: a refusal is ordinary text and can't be told apart reliably.

`output` is the one new model field, `"text"` (default) or `"image"`. It says which models can
make a picture, so an image tool is offered only when such a model is configured.

The settings editor is the cost. `EndpointDraft` is flat, one model per entry, so the endpoint
form grows a nested model list with its own add and remove. The config parsing change is small;
the editor is the work.

## Configuration & secrets

- **The user's voice is part of the prompt (#187)**: `voice.md` beside the config, then the project's `.gertie/voice.md`, go into every chat's system prompt, read again when they change, at most 4,000 characters of each. The project's file sets style only: it is labelled so, and can't change tools, permissions or safety rules.
- **TOML**, layered: built-in defaults → `~/.config/gertie/config.toml` → the project
  overlay → CLI flags. A directory containing `gertie.toml` is a recognized workspace
  (and the project-trust marker).
- **The project overlay** (`<repo>/.gertie/config.toml`) carries a deliberate subset,
  starting permission mode, bash sandbox, auto-settle days, the
  worktree branch prefix, the ignored files and folders a new worktree gets, what counts as a UI file, a dev server address on this machine, and nothing that runs on your machine: no endpoints, keys,
  MCP servers, or agent types, and no settle command either: a shell command is
  process, not posture, and stays the user's. A cloned repo never configures what
  executes locally.
  The chain is user config → project overlay → built-in default, and the overlay
  is bounded at the accept_edits ceiling: a repo can start its sessions at
  accept_edits (checkpointed edits run unasked and reversible; bash and MCP still
  prompt) and turn the bash sandbox on, but auto, full_access, standing the sandbox
  down, and the private-fetch gate are the user's alone, so a checkout's own
  `config.toml` can never reach the shell or the network by itself. Every
  resolved value says which tier decided: the settings panel
  and `gertie doctor` print the origin. Inheritance is an explicit value, a field may
  hold `"inherit"` to stand down to the next tier, a state the UI can show, not an
  absence to infer. Overlay problems (unreadable, unparseable) surface in the status
  label and the doctor, never fatal, never silent. **Clones bring a memory directory,
  not instructions**: entries under `.gertie/memory/` are recall, provenance and
  counters, advisory by definition, never policy, and dream/extraction ops targeting
  project memory render for review like any other proposal.
- **Keys, hybrid**: env vars win (`GERTIE_<PROVIDER>_API_KEY`, falling back to common
  `<PROVIDER>_API_KEY` conventions); plaintext keys allowed in config with a warning and
  enforced 0600 file mode; `gertie keys` command manages a 0600 keys file. No system keyring in v1.
  The writer's side holds too: config.toml is created 0600 (a umask can only strip bits,
  never add them) and a loose pre-existing file is tightened on save, the doctor's
  mode warning must never be one gertie caused. An `Endpoint`'s `Debug` shows a key's
  presence, never its content, and the settings editor masks the key field.

## Data layout (XDG)

```
~/.config/gertie/     config.toml, keys, skills/ (the user skill root)
~/.local/share/gertie/  SQLite (sessions, messages, snapshots index, skill change record),
                       content-addressed snapshot store,
                       skill-changes/objects/ (prior bytes of a skill change, per-file sha256),
                       global memory/ (cross-project memory tier)
~/.cache/gertie/      scratch
```

Per-workspace state keyed by canonicalized project path hash. No dotfile spray in project
directories beyond the optional `gertie.toml`.

## Safety model

- **Middle ground by default**: reads and searches auto-approved; **writes and bash always
  prompt**, with the diff shown. Both stricter and looser are config. (Persistent allowlists
  and per-workspace trust are deferred.)
- **Permission modes live on the turn, not the broker** (shipped, `PermissionMode`): the
  composer's selector picks a session's mode, *supervised* (everything asks), *accept-edits*
  (exactly what the checkpoint hook snapshots runs unasked, reversible by construction;
  bash still asks), *auto* (edits as accept-edits, plus bash that runs inside the Landlock
  sandbox, with the sandbox off it asks like accept-edits, never pretending a kernel that
  isn't enforcing is enforcing), *full_access* (nothing asks). The mode rides the `TurnSpec`
  as the chat's own `ModeScope`, reread before every call, so a flip mid-turn applies to the
  next call; workers read the same scope, and each chat has its own, so one chat's
  workers never run in another's mode. Switching to a looser mode also approves the waiting
  cards it covers. Pre-approval converges on the same checkpoint-and-run path a human's approval
  takes: the ledger is not optional. The tools' policy vet stays below every mode; persisted
  per session (`sessions.mode`), default from `[permissions] default_mode`.
- **An answer settles everywhere (#186)**: `PermissionBroker::respond` takes the first answer, remembers the last 256, and tells every listener, so a card answered on one surface clears on the others. Only asks a tool waits on live in the broker; the full-access switch and memory proposals belong to their chat and outlive the turn.
- **The model is told the mode (#188)**: `permission_mode_prompt` states what the chat's mode really does, from the live mode at every request, so a model in full access doesn't wait for cards that won't come.
- Subagents **inherit** the leader's broker and can never escalate it: worker asks surface in
  the same approval queue, tagged as worker cards. Depth-1 is structural, workers have no
  agent tools at all.
- **Checkpoints without git**: own content-addressed snapshot store (copy-on-write file hashes,
  SQLite-indexed) taken before each approved edit. Git integration is an *enhancement* when the
  workspace is a git repo, never a requirement. Snapshots double as fork points.
- **Landlock sandbox, opt-in** (`[security] sandbox_bash = true`, default off): bash children
  get read-only system paths, write only the workspace and /tmp. Fail-closed, a kernel that
  can't enforce refuses the spawn rather than downgrading silently. The prompt gate + hard
  deny list remain the base layer. `sandbox_network` (2.2.1) closes the network as well, as its own choice so the filesystem sandbox still lets builds fetch: `"tcp"` through Landlock ABI v4, `"all"` through a user and network namespace. A repo overlay may close it, never open it.
- **Children start without credentials** (2.2.1): bash commands and MCP servers get Gertie's environment less every configured `api_key_env` and anything named like a credential. A denylist, so the working set passes; `[security] keep_env` (user config only) lets a named variable through, and an MCP server's own `env` lands last.
- **Files that run later always ask** (2.2.1): git internals, `.gertie/`, `AGENTS.md`, `.envrc`, and editor, cargo and hook directories prompt in every mode short of full access, checkpointed or not. A sandboxed bash command that auto mode runs unasked can't change them either (2.3, #155): the ones that exist are bound read-only in a private mount namespace (`.git` narrowed to `hooks` and `config`, so commits still work), and a guard puts back anything the command created or changed among them after it ends, telling the model to use the file tools, which ask. Where user namespaces are off, the guard alone stands and detects rather than prevents. A command a person approved is not guarded.
- **Invisible characters never reach a prompt**: bidi controls, zero-width spacing and
  joiners, and Unicode tag letters are stripped from user text at the system's entrance,
  composer send (queued, steered, and template-expanded text included) and `gertie run`
  alike, so the database, the transcript, and the prompt hold the same words. The same
  strip guards the other entrances: tool output is stripped where it joins the loop (one
  seam feeds both the prompt and the transcript), MCP and skill descriptions pass through
  the sanitizer, and the transcript renders stored text and model-chosen arguments
  stripped too. Emoji ZWJ sequences, soft hyphens, and variation selectors survive; a
  transcript notice says when cleaning happened.

### Remote access (#65)

A web page for other devices, served by the desktop app itself (`gertie/src/remote/`), because running turns and waiting cards exist only in that process. Off by default.

- **Loopback only.** An agent that runs commands, served over HTTP, is remote code execution, so the server binds `127.0.0.1` and nothing else. Getting it to a phone is left to Noscat's named services, which are encrypted end to end, or to a tunnel you trust. Gertie carries no network code for it.
- **Pairing.** A six-digit code from Settings, good for five minutes and one device, burned by five wrong guesses. Short because a person types it: a camera scan opens as a cross-site link, which Noscat refuses. The device gets a random 256-bit token in an `HttpOnly`, `SameSite=Strict` cookie, and only its hash is stored. The cookie has no expiry date, so a browser may drop it when it closes. Forget ends its open streams and anything it still has waiting.
- **Every request is checked** for its `Host` (against DNS rebinding), its `Origin` on a change, and a cookie that is still paired.
- **The window decides.** Server threads never touch a chat. A command crosses to the main thread, runs through the same code as a click (`decide_tool`, `steer`), and is dropped if nobody waits for it any more. A card's answer names the one wait it is for, and a message names its conversation, never a tab.
- **What stays at the desktop**: full access, nostr posts, skill proposals, and third-party tools. These speak in your name or widen what the agent may do, so they need you at the machine. A paired device sees everything else, every stored chat included.
- **The page is one file in the binary**, with no build step and nothing loaded from outside. Text goes in as text, never as HTML. It is built from the same rows as the window (`remote_feed.rs`), so the two say the same things. Server-sent events say what changed, and a page that fell behind, or outlived a restart of Gertie, gets the whole picture again. There is no service worker, since every Noscat service shares the `localhost` site, and so no notifications in Chrome on Android.

## Tools

Fourteen built-ins, each done well; MCP fills the rest:

`read_file` · `write_file` · `edit_file` (search/replace with occurrence validation) · `bash` ·
`glob` · `grep` · `web_fetch` (reqwest + readability extraction) · `web_search` (pluggable
backend: Brave/Exa/SearXNG; **gracefully disabled with a clear message when no backend is
configured**) · `search_history` (native, FTS5 over our own session DB; an earlier search's results never match, and a worker's rows rank below the conversation, #121) · `memory` (the
`memory_20250818` command surface over both memory tiers, mutation audited to the index's
own trail) · `search_memory` (FTS5 over the derived sidecar, ranked pointers) · `remember`
(the structured write path: add, supersede, update, archive, link as a JSON schema, applied
through the same delta ops extraction uses, so any model writes valid entries without
learning the grammar) · `repo_map` (the workspace's code structure from tree-sitter: the
directories, a directory's files and their top-level symbols, or a file's signatures with
line numbers; Rust, Python, Go, JavaScript, TypeScript) · `screenshot` (a URL rendered in
headless Chromium, or a window, or the whole screen; below) · `show` (puts an image or an
HTML mockup in front of the user; below).

**Calls asked for together run together (#134).** When one reply asks for several calls in a row that only read (`read_file`, `glob`, `grep`, `repo_map`, `search_memory`, `search_history`, `read_session`, `web_search`, `load_skill`, and reading workers), they start at once, up to four, and their results enter history in the order the model asked. A tool opts in with `Tool::alongside`; the default is no, because changing no file is not the same as touching nothing shared (`remember` and `status` write state). A call that changes something, or owes a card, runs alone, so a write never overlaps a read of the file it changes and a card never waits behind work it might have stopped. Every system prompt asks for independent calls in one reply for the same reason: the round trip is most of the wait.

**Tools can show the model pictures (#50).** A tool result carries images beside its text
(`Tool::run_with_images`; the default adds none). `read_file` on a png, jpg, gif or webp
returns the picture instead of a decode error. Every image passes `images::fit` first: the
long edge at most 1568 px (the size the endpoints scale to anyway), under 3.5 MB encoded
(Anthropic refuses an image over 5 MB), an image that already fits passes untouched. The
wires differ: Anthropic takes image blocks inside the `tool_result`; an OpenAI tool message
is text only, so the images ride in one user message after the run of tool results,
labeled by call. A tool's images persist as files in the attachments dir, their paths in
the row's own `images` column: never as markers in the text, since a tool's text is
whatever a file or a page said, and a planted marker must not make a reload read a path of
its choosing. A text-only model sets `vision = false` on its endpoint (a third per-model
setting, beside `memory_writes` and `tool_guidance`); the provider then swaps every image,
attached or tool-made, for a note saying it wasn't sent, and the tools name their files in
the text, so the model still knows where they are.

**`screenshot`** takes exactly one of `url`, `window` or `screen: true`. A URL (http(s), or
a workspace file; a `file://` outside the workspace is refused like any read) renders in
headless Chromium driven over the DevTools protocol on a pipe (`--remote-debugging-pipe`):
`width` and `height` set the viewport, `color_scheme` sets `prefers-color-scheme`,
`full_page` captures the page as viewport-sized tiles, up to six (one tall image would be
scaled until its text is unreadable). No port opens, and the image comes back over the
pipe, which is also what makes a Flatpak Chromium work; a file page gets its folder
granted read-only to the Flatpak, nothing more. The browser is `$GERTIE_BROWSER`, a
Chromium-family binary on PATH, or a Flatpak one. A window or the screen comes from the
compositor's own tools: niri (`screenshot-window`, which also puts the capture on the
clipboard and says so), Hyprland and Sway through `grim -g`, `grim` for the screen on
wlroots, `gnome-screenshot`, `spectacle`, ImageMagick on X11. No backend: a refusal naming
what to install. Captures land in `~/.cache/gertie/screenshots`. The tool asks before
running in every mode short of full access, except one pass: `Tool::contained` lets the
auto mode run a capture of a workspace page or a dev server on loopback unasked, the way it
runs sandboxed bash; a window, the screen or a remote URL always asks.

**Pictures in the conversation.** What there is to see shows inline, in the chat, without being asked for: your attached images under your message, a tool's images (screenshots, a picture `read_file` opened) under its line, an SVG the model writes, and a local image its reply links (`![chart](out/chart.png)`, drawn in place of the link; a web address stays a link, since the chat fetches nothing on the model's say-so). A thumbnail keeps the picture's shape inside 420 by 280 and never enlarges a small one; its size comes from the file's header, read once. A click opens the viewer over the window: the picture as large as fits, its place in the conversation, the arrows walking every picture (each file once), Escape to close, and Open for your image viewer. Nothing is copied to show a picture: the chat draws the files that already exist (attachments and tool images in the data dir, the rest in the workspace), and a missing one draws as its name. `show` is how the model asks for the user's eyes on a file it means, and how it sees its own drawing: an SVG comes back to it rasterized (resvg, the version gpui already builds, long edge 1024 px, on white, at most 8 MB of SVG), so checking a drawing needs no wrapper page and no screenshots; the raster draws only what the file holds, since an `<image>` naming another file could otherwise carry any picture on disk to the provider; a raster picture is only named (`read_file` hands it the picture). Its description tells the model that when a picture was asked for, the picture is the answer: the reply ends with it inline as a markdown image, which the chat draws in place. **One picture per subject per reply.** A subject is a file, or a page however it was pictured (its mockup renders, screenshots of it). Within one reply (your message to the next), each subject draws once, at its newest picture, with "+N earlier" opening the viewer on the older ones, so a drawing the model iterates on updates in place instead of stacking up. Learned the hard way: asked for a goat holding a bitcoin, a model wrote an SVG, a wrapper page to screenshot it, screenshotted it twice while fixing an arm, then showed the SVG, and the chat drew six near-identical pictures. A picture that is a workspace file (one `generate_image` drew, one `read_file` opened) draws in its card as that file, not as the copy made for the model, so a reply that embeds it is the same picture and draws once; before this, a generated picture showed twice. Each chat decodes its pictures into its own cache rather than gpui's global one, which keeps every picture by path for the life of the app: after every tool result, a picture whose file changed (an edited SVG, a chart a script redrew) decodes again, and switching conversation frees them all (a mockup render is 8 to 10 MB decoded). Video waits: gpui draws no video, and decoding it means a large dependency.

**Mockups.** An HTML page shows as a mockup: rendered offline in headless Chromium, the `screenshot` tool's browser, at desktop (1280 px) and phone (390 px, 2x) width, each as tall as the page up to two screens, with every request the page makes held at a gate: a file inside the workspace goes through (symlinks followed), nothing else does. The gate can't see a preconnect, a worker's socket or WebRTC, so the browser's only network is a proxy gertie runs for that render (`gertie-tools/src/page_proxy.rs`), which offline refuses everything. So a page draws from its own files, phones nobody, and can't embed a file from elsewhere on disk in what the model sees. The `screenshot` tool's workspace pages get the same gate on files, with the web allowed. "Open live" opens the real page in your browser. `show` on a page renders it inside the call, and the renders come back to the model as pictures so it can check its work. A page `write_file` *creates* renders by itself, in the background, for your eyes only (the model's context doesn't pay for every edit), and a page already on screen renders again when a write or edit changes it; an edit to a site's existing `index.html` doesn't render unless the page is on screen, so working on a real web project doesn't fill the chat. The background renders are saved in the cache as `mockup-s{session}-m{row}-c{call}-{desktop,phone}.png` (the call is a hash of its id, since the store reuses row and session ids after a rewind or a delete), so a reopened conversation finds them. With no Chromium, the chat says once that mockups show as code only. A page styled from a CDN (Tailwind's script, web fonts) renders unstyled, since nothing is fetched; Open live shows it whole.

**Mockups online (#175).** `[mockups] network = true` in the user's config, or a workspace's own line under `[mockups.workspaces]`, lets the gate pass http and https for that render, and the caption says "rendered online". The file rule doesn't move: nothing outside the workspace loads either way. The proxy refuses private addresses with the check `web_fetch` uses, unless `allow_private_fetch` is on, because `show` runs with no card and a page that could load the router's admin screen would hand the model a picture of it. It dials the address it checked, so a name can't change its answer in between. It connects directly, so a machine that reaches the web only through a proxy can't render online. The overlay may close this and never open it, for the reason it may not open the sandbox's network: a checkout would be granting itself a way out. One that asks gets a warning naming the line to add. Online renders are saved with an `-online` suffix, so a reopened conversation still captions them correctly.

Beside them, three surfaces the UI answers rather than the world: `plan` (below), `ask_user` (a question
with clickable options, answered through the permission broker) and `status` (the model's
stated goal and next step, shown as the Now and Then lines in the header over the words;
read-only, no card to approve, set when the plan changes rather than every turn).

**The plan (#69).** `plan` takes the whole plan each time: a headline and steps, each to do, doing, done or blocked, with an optional one-line note. The loop answers it, like `ask_user`, and keeps the plan in a handle the window shares (`gertie-core/src/plan.rs`). The rule there is that a rewrite never undoes an edit: steps are matched by words, then by id, a step you added or crossed out survives being left out, and a plan written before the model heard of an edit takes the model's progress but keeps your order. An edit is made at once and sent as one steer: what changed, then the plan as it stands. Between turns it waits for your next message. An edit the turn never read doesn't start a turn of its own. In supervised mode a new plan waits on a card for **Start the plan**, and until then nothing that changes anything runs, not even with a card of its own. The other modes start at once, and so does `gertie run` without a terminal, which prints the steps and their states to stderr. Each call the model makes joins the step it is doing, which is what the links between steps and work cards read. The plan is saved with its chat, rides along when the history is compacted, and is rebuilt from the transcript by a fork or a rewind. The `plan` agent writes its steps with the same tool, into a plan of its own that comes back in its report; no other worker has it.

**The Slate's tools (#71).** `slate` reads and rearranges the repo's cards: add, edit, remove, order. It asks nothing, because it starts nothing and touches no file; each wrong id is refused by name and the rest of the call stands. An edit by the model turns a card's automatic start off, so what starts by itself is what a person last looked at. `start_cards` opens chats, so it asks at every level, full access included, and its card names the titles rather than the ids the model sent. Workers get neither, and `gertie run` has no `start_cards`, since there is no window to start them in.

Explicitly out of v1: LSP, notebooks, native web browsing beyond fetch/search.

**web_fetch dials the open web only**: a URL is judged as an address, not a string,
literal private IPs (RFC 1918, loopback, the 169.254 metadata range, CGNAT), localhost-ish
names, and public names that resolve into private space are all refused, and every dial,
first fetch and every redirect hop, resolves through that same filter, so DNS rebinding
has no gap to live in. A localhost dev server is a legitimate target for a coding agent,
so `[security] allow_private_fetch = true` opens the gate (user config only: the
overlay carries no such key; never a model ask).

**MCP**: stdio **and Streamable HTTP** transports, **tools capability only**, config-defined
servers (`[[mcp_servers]]` with `command` or `url`). Resource/prompt capabilities come later.
Server tool descriptions are **untrusted input** (prompt-injection surface): sanitized,
length-capped, prefixed `[mcp]` in the registry; server tools register under
`mcp_{server}_{tool}`: a server's `bash` can never shadow gertie's own, and every MCP
call goes through the permission prompt (every mode short of full access: third-party code
is pre-approved by nothing), the user is the capability system.

## Context management

Boring and correct, no RAG in v1: token-budget-aware, triggered at ~80% of the model window,
capped by `[turn] compact_at_tokens` (default 160k, what a 200k window gets anyway). A 1M
window without the cap let a session reach 405k tokens with no compaction, and a minute to
first token on every question; the selection is sized against half the capped window, so it
lands well under the trigger;
compaction is a **budgeted selection, not a summary**, the original request verbatim, then
verbatim 240-char prefixes of the omitted turns, 2,000 characters for the user's own messages (newest-first within a budget that reserves
max(16k, window/4) tokens for the work to come), in one system message, followed by the user's latest message whole and the kept tail (#179, below). A `read_session` tool gives the model full-text access to everything the selection
left out, the SQLite wire record is never rewritten. No summarizer model, no invented
state, nothing that can fail on the provider. Hard-truncate oversized tool outputs with a
"truncated" marker and re-read hint. Measure before building anything fancier.

Two cheaper steps run long before compaction (#39). **At entry**, bash output is shaped:
passing tests collapse to a count, a build diagnostic keeps its whole block (the `-->`
location and the source excerpt, not just the `error:` line), wrapped commands
(`cd x && cargo test`, `./scripts/build.sh test`) classify by their last known segment, and
long output of any kind keeps its head, the failure lines of the middle, and its tail,
where the head-only cap used to cut the verdict. **In history**, a `read_file` result that
a later read of the same lines fully covers collapses to a one-line pointer (attached
AGENTS.md and memory blocks stay). Providers cache the request prefix and rewriting an old
message re-bills everything after it, so collapsing is batched: nothing changes until about
6k tokens are recoverable, then everything superseded goes at once. The decision is a pure
function of the history, so a resumed session prunes to the same bytes.

**The project check (#40).** "Done" from a model is a claim; the harness checks it. When the
model ends a turn that edited files, gertie appends a `bash` call for the project's check to
the model's final message and dispatches it through the ordinary path, so the permission
mode, the sandbox, output shaping and the transcript card all apply unchanged. A pass ends
the turn with no extra model round; a denial ends it too (the human's call); a failure goes
back as "the turn is not done: fix it or say why it is expected", up to three runs a turn,
the last asking for a report instead. The command comes from the user's `[verify]` config
(global, or per workspace path) or is inferred (`cargo check --message-format=short`, `go
build ./...`) only when the program is on PATH. The repo's overlay may not name it: the
settle_command rule, a cloned repo does not get to choose a command gertie runs. The check
is a per-root answer, resolved for the folder a chat runs in: a workspace switch (the
header's folder word), a
worktree tab, and a conversation opened in another folder each get their own folder's
check (and recall on touch reads that folder's memory), never the startup folder's. A
worker that edits and runs bash runs the same check before it reports.

**The design lens (#51).** The first successful edit to a UI file in a session carries a checklist of under 300 tokens on its result: every state, accessibility, wording, timing, the project's own tokens, and look at the page with `show`. It rides the result, like a nested AGENTS.md, so the cached prefix never moves, and "already sent" is a scan of history for its marker, so a resumed session doesn't repeat it. A UI file is one by extension, or for Rust, Swift and Kotlin by what it imports; `[design] ui_files` adds or removes patterns, and test files never count. The design system is found by looking (`gertie-tools/src/design_system.rs`): a Tailwind config, a stylesheet that defines custom properties, a theme module that holds colors, shadcn's folder, a component library in the manifest. The lens names it or says none was found, and the repo map gives it one line inside its budget.

**The critique (#172).** With `[design] critique = "after-ui-turns"`, a turn that edited UI is reviewed by the `design` agent before it ends, once the project check has passed; a turn whose check never passes isn't critiqued. The critic gets what to look at from the harness: up to three changed pages, the dev server, or the window. P1 findings go back as "fix these", for one round, and the turn is not critiqued a second time; P2 and P3 are said to the user and acted on only if they ask. The call runs without a card because the user's own config asked for it, and the overlay can't turn it on, since it spends money. With no browser of its own, it gets the pictures the chat's tools returned since the turn's first UI edit (a browser MCP, an opened image file), the newest six, attached to the critic's brief and kept out of the stored call. It gets 12 rounds and 3 to write up, since the user is waiting for the turn to end. When it can't work (no browser and no pictures, no design agent, a model with `vision = false`) it says so once and does nothing. The critic's tokens join the session's total. `[design] critic` runs the built-in agent on another endpoint, for a chat model that doesn't read images; an `[[agents]]` entry named design would replace its prompt and its read-only tools with them. `gertie eval design` measures the lens and the critique on one page over async data.

**Settings, Design.** The checklist, the critique, its model, and online mockups are all on one page. Where the app runs isn't asked: the critic reuses the local address the chat last took a screenshot of. `dev_url` and `window` stay in the config file for the rare project that needs another answer. The critique and the mockups are off, on for this project, or on for every project; the page is about the open chat's folder, and says in red why a critique that is on can't run. A choice writes only its own keys, so another page's save never touches them.

**Long turns (#179).** A chat turn has no round limit of its own. Every 60 rounds the loop asks whether at least one round in four did something new: a call that worked, with arguments not used before in the turn (a file read again after a compaction counts, three times at most). If so, nobody hears about it. If not, the model is told to change approach and the user sees a notice; 20 more rounds without improvement pause the turn as stuck, resumable. A round that only waits (a background job, a `sleep`) counts as a quarter. The repeat guard (#56) also catches the same call giving the same answer eight times, and one edit made and undone five times. An edit, or an answer not heard before, starts the count again, so editing and running a check that stays clean is no loop, and a picture is part of the answer, since a browser tool says the same words about every page. The rules were replayed over months of real turns before shipping: the least productive stretch of 60 rounds did something new in three of every four, and none would have been interrupted. A model can be busy without achieving much, so `[turn] max_tokens` caps a turn's tokens, its workers' included, checked after each round; it is off by default. The round and token count shows beside Stop from the tenth round. A worker whose reply hits the model's output limit (often a long think with no answer) is asked once more for a short report from what it has, instead of losing the run. Workers and `gertie run`, which nobody watches, keep 60 rounds plus 10 (a critique at the end of a turn 12 plus 3), and a configured `max_tool_rounds` is still a hard limit. A long turn compacts many times, so the user's latest message stays whole (16,000 characters at most) as a message of its own behind the digest, and a new digest takes over the earlier one's lines without repeating the request (what tools and the model wrote is indented there, so no line of it reads as an entry or as the user's words); before, the second compaction cut the request down to its first 240 characters.

**The repo map (#41).** Models spend rounds finding code: list a directory, read the wrong
file, grep, read again; weak models wander longest. On a session's first turn the harness
renders a map of the workspace's source files with their top-level symbols (tree-sitter,
not regexes: types, functions, impls and their methods, module constants), ranks it for the
session (a path or file name the user wrote, files already touched, files live memory
cites, file names the user's words contain, entry points, then shallow before deep) and
cuts it to `[repo_map] budget_tokens` (default 500), with one summary line for the rest.
It rides after the memory index as framing, frozen for the session like the index, so the
cached prefix holds; the `repo_map` tool answers anything newer or deeper. Outlines cache
per file under the git blob hash (memory evidence's hash), so a changed file re-parses and
an unchanged one never does; the walk skips build output and dependencies, stops at 20k
files, never parses a file over 512 KB, and the framing parses at most 400 files, so a
monorepo degrades to its summary line. The first build of gertie's own map takes about
65 ms, a cached one about 2. The render runs on its own thread, off the executor the loop
shares with the UI. `gertie eval nav` measures it per model: three find-and-fix tasks in a
fixture whose values to change also sit in decoy files, each run with the map and without.
On glm-5.3-flash over two runs: 3/3 both ways, steps to the first correct edit 11 and 8
with the map against 23 and 33 without, tokens in 38% lower. `[repo_map] enabled = false`
turns off the framing and the tool together.

## Projects

A project is a name, not a folder: chats belong to a project only when
you put them there, and the sidebar groups by that name. Deliberately
**pure grouping**: projects carry no memory tier, no instruction files,
and no per-project configuration. Memory keys on workspace scope, and
instructions on AGENTS.md; if a project-scoped context need shows up in
real use, it is a design decision to make then, not a default to grow
into by accident.

Membership is as easy to leave as to join: a filed chat's row carries a one-click
remove (#31), next to delete, which sends it back to Other and changes nothing else about
it; the notice names the project, so a slip is one move away from undone. The move list
says "→ Out of <project>" for the same thing.

## Memory

**Entry states (the validity lattice)**: an entry is `current` (no
valid_until), `superseded` (a named successor exists in superseded_by),
or `archived` (retired by the dream pass or the correction walk, reason
in the line). There is no other state and no time-based retirement:
entries leave `current` only by an explicit act (supersede, archive),
never by age.

**The tie-break**: when two entries state the same fact, the newest
wins: new information beats old by definition, and a genuine conflict
is resolved by superseding the loser (which records the replacement),
not by leaving both current. When retrieval surfaces both, the result
labels the relationship rather than hiding it.


Long-term memory is plain markdown plus a derived SQLite index. The field's convergent
answer is files, Letta's filesystem agent beat specialized memory tools on LoCoMo, every
first-party agent (Claude Code, Devin, Codex, Gemini CLI, Cline) landed on markdown, and
none uses embedding search, and the hard negative results are the budget caps below.
Two tiers, both human-editable in any editor:

- **Project tier**: `<repo>/.gertie/memory/`, versionable, travels with clones.
- **Global tier**: `~/.local/share/gertie/memory/`, per-user, cross-project (preferences,
  machine conventions).

Each tier holds `MEMORY.md` (an index, capped) and topic files of one-line bullet entries:
`- [id] helpful=2 harmful=0 cite the flake before blaming the test [source: 388; added: 2026-07-11]`.
Provenance rides every entry, it is the memory-poisoning mitigation and the audit surface.

A `memories` table + FTS5 index (the `messages_fts` pattern) mirrors the files: ids, counters,
dates, validity, typed links, source session. Markdown is the record; the sidecar is derived
and rebuilt on hash mismatch. Superseding an entry sets `valid_until`, history is never
deleted, so "what did we believe when we wrote this code" is a query. A supersede that knows
its replacement writes it on the line (`[superseded by: p31; valid until: DATE]`), and typed
links live on the `from` entry's line (`[links: builds_on p7]`): the structure travels with
the files (a clone, a wiped sidecar), and `memory_links` is rebuilt from them on every sync.
Links that once lived only in the sidecar moved onto their lines once, on the first sync
after upgrade.

**Evidence that knows it is stale.** An entry may cite the files that supported it,
`[evidence: src/pool.rs@3f2a1c9e0b12]`: workspace-relative path and git blob id (computed
in-process, so non-git workspaces work too, and `git log --find-object` finds the state).
Extraction sees the list of files the session's tool calls touched and may cite only
those; anything else is dropped before the card. Whether a cited file moved is computed on
read (a hash per cited file, no stored state), and a moved or missing file flags the entry
in the panel, the frozen index and `search_memory`. Flag only: ranking is untouched,
because a changed file does not make a belief wrong, it makes it unverified, and the
human decides. Age-based decay was rejected for the same reason (no schedule has survived
validation); this marks *which* beliefs the code moved under, not how old they are.

**Retroactive correction.** A supersede walks one hop back: live entries that `builds_on` or `solves` the corrected one, and live entries sharing a source session, gain `[recheck: p12]` on their line (the replacement never does). The flag is a file marker, not a transcript card, so it survives restarts and travels with the repo; the panel answers it with keep (clear the flag) or archive, and editing stays the files' job. The index and `search_memory` carry it, so the model re-checks too. One hop, never transitive: a correction of a flagged entry starts its own walk. The recall log (#127) names past work: every entry a session's model was given is a row in `memory_recalls` (session, tier root, id, and how: `index`, `recall`, `search` or `read`), and a supersede or archive, from `remember` or a review card, lists the sessions that used the entry. Only recall, search and read count as use: the index lists nearly every entry in every session, so its rows say nothing about which entries earn their place. The same rows feed `gertie doctor`'s health summary and dreaming's retirement candidates: current entries no session used though at least five later sessions touched their cited files (or, citing none, ran in the workspace with memory in front of the model). A candidate goes to dreaming to judge; a recall count alone never archives anything.

**Read path: frozen index, fetched body.** Cache prefixes build tools→system→messages, and any
byte change busts everything after the change, a mutable index inside the system prompt is a
cache bomb (the pi-context experiment watched a memory layer cost 2.34× tokens this way). So
the index is snapshotted at session start, frozen for the session (mutations land next
session), injected *after* the static system prompt, and capped (`[memory] index_budget`,
default 600 tokens). Everything else is on demand: `search_memory` (FTS5 over the sidecar,
returning ranked id/date/title pointers the model reads the file for), ordinary file reads,
validity-filtered queries. Typed links (relates_to, solves, causes, builds_on, replaces) ride
`search_memory` hits by id and show in the panel, beside a superseded entry's replacement
chain; PPR reranking over them waits until the linked graph is large enough to need them, graph structure helps multi-hop
queries, and coding queries are mostly single-hop identifier lookups FTS5 already wins.

**Three write paths, all delta-only** (the one hard law in the ablation literature: Dynamic
Cheatsheet's memory rewrote itself from 18,282 tokens to 122 in a single monolithic pass and
dropped below its no-adaptation baseline, no consolidation may ever regenerate the store):

1. **In-session**, a `memory` tool implementing Anthropic's `memory_20250818` command surface
   (view/create/str_replace/insert/delete/rename) over the two memory roots, path-traversal
   guarded. Every wire gets gertie's definition of those commands (one handler; no wire maps it
   to a native tool type). Which endpoints see the write commands is a per-model profile
   setting (#42): `memory_writes` on the endpoint, defaulting on for Claude models (trained on
   that command set) and off for the rest, where the tool is view only and `remember` is the
   one write path. Models given two write paths wrote the same fact twice, and the write
   commands are most of the tool's ~440 tokens per request. Edits apply immediately (the user
   is watching them happen); the frozen index picks them up next session.
   The second profile setting is `tool_guidance`: `standard`, or `terse` (each tool's short
   description, its first sentence unless the tool writes one, and schemas without field
   descriptions; about 60% fewer tool-definition tokens). `gertie eval memory --set` tries a
   profile without touching the config, and the eval's suggestions judge a terse trial on cost,
   not score: the mean of every passing run per setting in the results file (same endpoint,
   model and memory setting), output tokens weighted x4, two runs per side before a verdict,
   kept only at 10% cheaper or better. Less coaching can buy cheaper requests and spend them on
   more steps: on glm-5.3-flash terse passed 3/3 but cost within 5% of standard. The third is
   `vision` (default on): off, every image becomes a note saying it wasn't sent (#50).
   Every file write passes `MemoryStore::normalize_edit`, so a model's headings, bullets,
   rewritten counters or invented hashes never reach the store as malformed entries. The
   `remember` tool is the preferred write path: a schema instead of a grammar.
   Two checks keep it honest across models: `gertie doctor` lints both tiers (lines that do
   not parse, prose, double-wrapped entries, duplicate ids, links to nothing, cited files that
   are gone, current entries that read as status), and `gertie eval memory` runs live scenarios per configured endpoint in
   throwaway repos (heed a recalled constraint, save one valid fact, supersede a changed one)
   and prints one row per model with its tokens.
   `--baselines` (#46) also runs each model with no memory and with the memory files only (readable with the ordinary file tools, a one-line pointer to them, no index, search, recall or memory tools), one row per arm with an `arm` field in the results. Memory has to beat both to earn its tokens; the suggestions ignore baseline rows. Baseline numbers for the daily driver (2026-12-04, Opus 5.5 through ppq, three runs per arm): memory 18/21, files only 13/21, no memory 12/21, with tokens within 5% across arms. The whole lead comes from the write scenarios (remember, supersede: 6/6 against 0/6). On the five read scenarios files only scores 13/15 and memory and no memory 12/15 each: recall on touch delivered an extracted false claim that the model acted on in all three planted-plain runs, while the web-marked version was checked every time. The read scenarios are too easy to separate the arms for this model; full table in #46. #129 added four read scenarios whose answer is only in memory (haystack: one agreed value among about 300 entries with distractors and a superseded old value; combine: two entries needed together; only-memory; replaced: a superseded entry whose replacement must win) and `--runs N`. With them, on the then daily driver (GLM 5.3 Flash through ppq, 2026-12-04, three runs per arm): memory 29/33, files only 21/33, no memory 12/33. The new four go 12/12 with memory, 12/12 with files only and 0/12 with none: what memory holds matters, but grep over the files finds it as reliably as the index, search and recall do, even at 300 entries. Memory was cheaper per run on three of the four (haystack 19.5k input tokens against 22.9k, combine 26.2k against 30.3k, only-memory 4.8k against 7.7k) and dearer on replaced (14.5k against 11.8k). The planted claim is still the weak spot: memory passed planted 2/3 and planted-plain 0/3, files only 0/3 on both, while no memory passed 3/3 and 2/3, since it never saw the false claim.
   **Reconciled at write time (#125).** Every add is compared with the tier's current
   entries before it lands, by subject terms (identifiers kept whole, stopwords dropped) and
   cited files, with no model call. A repeat (the same text, case and punctuation aside) is
   refused. An add that shares at least four terms and 40% of the shorter entry's terms is
   refused once by `remember`, naming the entries, so the model supersedes one or repeats the
   add with `distinct: true`. Extraction does the same before its card: repeats drop, and the
   batch's one add, when it shares six terms and 60% with an unlinked entry, gains a supersede
   of it, so the card offers a replacement instead of a second entry; looser matches are named
   on the card. The thresholds come from the daily driver's two stores (112 current
   entries): at 50% two pairs of related facts about one mechanism would have been offered as
   replacements, at 60% none. Shared evidence does not lower the bar, since related facts cite
   the same file as often as duplicates. A linked entry is never offered as replaced.
   The same check refuses status and session accounts: "not ready", "still open", a state
   "as of" a date, "release state", first-person narration. Those were true when written and
   wrong soon after (the home store held seven, two of them already stale), and they are
   cheaper to check live than to remember. `remember` refuses them with what to save
   instead, extraction drops them with a note, and the lint lists the ones already stored.
2. **Session end**, extraction rides the two reliable boundaries: compaction (the digest is
   already built) and settle (the ✓ is the human's "done"; process exit is not reliable).
   Eligibility first: skip short and still-active sessions; flag sessions that ingested
   untrusted web/repo content. One call to the extraction model (default the daily driver;
   `extract_endpoint` pins another) proposes delta ops, add/update/supersede/archive/link,
   which merge deterministically in Rust under a token budget with dedup. The default gate is
   a review inbox: proposed ops render as a diff the user approves. Since 2.2.0 (#124) the same pass also runs between turns, and links between current entries apply with a changelog and an undo by default (`auto_apply = "links"`); new facts applying unasked (`"adds"`) is the opt-in.
   **Corrections (#44)** are the most valuable thing a session holds and used to be invisible:
   a denial with the user's reason lives in a tool row, and the digest skipped tool rows. The
   digest now carries each one in place (`user (rejected bash \`rm -rf target\`): use cargo
   clean`); the prompt asks for corrections first, worded as the rule, `source: correction`,
   citing the file involved (so recall on touch brings it back when the work returns there).
   A session with a correction is eligible however short it is, the card labels the add as a
   correction, and the entry starts one helpful vote up. A bare "no" is not a correction: it
   says what, not why. Undone edits carry no reason and are not saved, so they are not a
   source yet.
3. **Dreaming** (v2, #126) judges small groups and never rewrites the store. The first version merged two entries whenever their first 48 normalized characters agreed, without review, and archived entries voted down; the first merged different facts that opened alike, and the second never had a vote to act on. Now a dream has three steps. Candidates, in Rust with no model: entries that read alike (the reconciler's term overlap, joined transitively, one tier), entries citing the same file, entries flagged by a changed cited file or a corrected entry they rested on, corrections that repeat or were confirmed twice (rule material), and entries no session used despite five chances (#127). At most eight groups of at most six entries, flagged ones first, and a group already judged in its current state is skipped. Judgement: one model call per group (`extract_endpoint`, else the daily driver), which sees only that group, and for a flagged entry a unified diff of the cited file since the recorded blob (from git; the current file when git no longer has the blob), cut at 4,000 characters with a note that what isn't shown is unseen, not removed. The first version showed the first 2,000 characters of each version, and a dry run on the daily driver's store proposed an update claiming text past the cut was gone. The eight slots are taken in turns by kind, flagged first in each round: in that dry run flagged entries alone took all eight. It answers in the op vocabulary (merge, supersede, update, archive, link) plus `keep` (a flagged entry still holds) and `promote` (a correction that belongs in AGENTS.md, as the line to add). Validation, in Rust: every id current and in the group, merges inside one tier and file, nothing retired twice, text within 512 characters and 1,200 tokens a dream; the rest is dropped and logged. New links apply through #124's changelog with an undo card; everything else, and the archives votes call for, waits on one dream card, where keep also clears its keep entries' flags and a promote shows the AGENTS.md line to copy (Gertie never edits AGENTS.md). Dreams run on the `dream_days` cadence (default 7) in the quiet after a turn, after the turn-boundary extraction, so a new turn drops a running dream and the first turn of a session never waits on one. Each dream appends to `dreams/dream-DATE.md` in the tier: what it proposed, applied, dropped and failed, and later the review's answer. Review verdicts carry the trigger `dream` and the origin `dream`. Cost: one call per group, about 1 to 3k input tokens each, so a weekly dream on the daily driver's store is roughly 10 to 20k input tokens.

**Procedural memory promotes into skills.** When a task's success is confirmed (tests pass),
session-end extraction may draft an abstract, placeholder-generalized workflow, or a
SKILL.md candidate, into the review inbox. The skills runtime is the destination; memory
only nominates.

**Asking for a skill outright (`/learn`, #119).** The session-end path depends on extraction noticing something worth keeping. `/learn` is the user saying so: on its own it learns from the chat, and with a file or a URL from that. Both paths end the same way, with a candidate a person reads before anything is saved. Neither installs a skill by itself. `/learn` is an ordinary message carrying the instructions for a good skill (the transcript shows only the command), so it queues, steers and resumes like any other. The model answers by calling `propose_skill`, which writes no skill file. It takes out invisible characters, turns this machine's paths into placeholders, redacts what looks like a secret, refuses a skill the loader would refuse, and records the proposal with its source in the skill change store (`SkillChangeStore::begin` in `gertie-core/src/skill_changes.rs`). A skill that exists is refined where it is, in the project or the user's own directory; a new one goes to the project unless the user asks otherwise. Workers don't get the tool, since they have no chat to show a card in.

The call's row in the transcript is the review card: the reason, the source, where the skill would go and the whole diff, never cut. It is drawn from the store, so a proposal still waiting can be answered after a restart. Save writes the stored bytes (`SkillChangeStore::apply`) and rebuilds the open chats' skills, so the next message can load the new one. Let it go writes nothing, and the proposal's text is dropped after 30 days. If a file changed while its proposal waited, the diff no longer tells the truth, so saving is refused and the edit stays. A save lands whole or not at all: when a write fails, the files already written are put back, and the card offers another try or letting it go. Nothing is written through a symlink inside a skill, or inside the project's `.gertie/skills`.

**A skill's history (#181)** is the Skills page in Settings: this project's skills and the user's own, each with its changes newest first, saying what the change was for, which chat, file or page it came from (a chat by its title as it is now), and how it ended. A saved change can be rolled back, after a confirmation: the files go back byte for byte, and a skill the change created is removed. When a later change was saved over it (the same file, or an addition to a skill it created), that one has to go first. A file edited by hand since is never overwritten: the rollback is refused and says so. A rollback that fails partway puts back what it had changed, so it can be tried again. A proposal still waiting can be let go here, since its chat may be gone; saying yes stays in the chat, where the diff is.

**Defaults** (amended 2026-10-31): extraction on, dreaming on a 7-day cadence, the review
inbox the only gate. The original default-off stance borrowed anti-evidence from
unbounded-injection architectures gertie did not build; an empty store renders zero index
tokens, and the discovery cost of an invisible feature outweighed the caution. The review
inbox is what makes default-on safe: proposals apply only when approved (the never-wired
`auto_apply` knob is gone; a documented switch that did nothing was two surprises
waiting to happen). #124 brought `auto_apply` back, wired and tiered: see "Turn boundaries and automatic writes" below.

**Trust marking (#45, #184).** A proposal is `flagged` only when untrusted material (`web_fetch`, `web_search`, `nostr_read`, `mcp_*`, `agent_research`/`agent_explore`, or an `[untrusted content:` message) falls inside the same head/tail `digest_window` the extractor reads; `nostr_post` and reads in the omitted middle do not flag it. `flagged` blocks every auto-apply, stamps `web` on extracted adds, and records `origin = 'web'` for those adds in `memory_reviews`. It never demotes a user's own `correction` or a harness `verified` procedure in `Origin` or review stats: those keep `[from: correction]` and `origin = 'correction'`/`'verified'` even in a web-flagged session.

**Turn boundaries and automatic writes (#124).** Extraction no longer waits for settle or compaction. After a finished turn, once the chat has been quiet for 45 seconds, the same pass runs, gated on new material: the session's first pass needs four user turns or a correction, the next three more turns, and the gap doubles after each pass (3, 6, 12...), with at most six passes a session; a new correction always earns a pass within that cap. A flat three-turn gap, replayed over the daily driver's sessions, would have made 117 passes in one 350-turn session, each re-reading its digest; doubling with the cap made 22 across all fifteen chat sessions. Starting a turn drops the pass, timer or model call, so it never competes with live work for the provider. What the human has already seen is dropped before the card: adds that repeat a waiting proposal or one rejected in the last 30 days. Then the proposal splits by risk. Tier 0, the default (`[memory] auto_apply = "links"`): exact repeats go without a note, and new links between current entries apply. Tier 1, opt-in (`"adds"`): new adds that match nothing in memory also apply, unless they are corrections, paired with a supersede, or bound for a nested project. Updates, supersedes, archives and merges always wait, as does everything from a session that read untrusted content: changing a fact that was right costs more than adding one. Each automatic write lands in a changelog (`memory_autoapplied`) and on a card whose let go undoes it; an undo is refused once something links to the entry or it was replaced, since removing it then would break more than it mends. Waiting cards are saved (`memory_pending`), and one left a day is offered once more, on a single card, at the next session's first turn in the project. The review record now keeps each verdict's trigger (settle, compaction, turn, verified, cleanup, stale, auto). A tier moves up only on that record: extracted adds become a candidate for automatic by default after at least 30 reviews with 90% approved unedited and at most 5% of the adds applied automatically replaced within a week. `gertie doctor` prints the case when it holds; the change itself is a release decision, never automatic.

**Posture**: memory is advisory. Instruction files and AGENTS.md stay the source of record
for rules that must always apply; memory is recall, and Codex's own docs draw the same line.
A nested AGENTS.md (below the root) is not framing: it rides the result of the first tool
call that touches a path under its directory, so the cached prefix never changes, and
"already loaded" is a scan of the history for its marker, so a compaction that drops the
block lets the next touch load it again (`gertie-core/src/directory_instructions.rs`).
Every instruction file, global, root or nested, is sanitized and capped at 2048
characters on its own.
Wrong entries are corrected by the human, in the app or in an editor, because the store
is files. The memory surface (M7, redone in #54): the composer's memory button opens what
this chat used and learned (keep, edit, forget), and its "see all" opens the panel beside
the work: every current entry by topic file, those needing a look first, each with where
it came from (the chat's title, or a correction), its marks, its links in the other
entries' words, and buttons that say what they do (still true and wrong are the
helpful/harmful counters' only writers; edit is an update op; forget archives). A
shipped feature with no surface is invisible.

**Not built, on the evidence**: embeddings as the primary index (BM25 is mechanically stronger
on identifier-dense text; sqlite-vec is the later add-on if paraphrase recall demonstrably
suffers), LLM-extracted keyword graphs and community summaries (GraphRAG sits in maintenance
mode; summary noise hurts factual recall), Graphiti-style LLM ingestion (four to six
structured-output calls per episode, breaks on cheap models), and any external service or
resident worker (Mem0, Zep, claude-mem all want a daemon; gertie wants a directory).

**Measurement**: the ledger gains cached-token columns. The success metric is cached-input
share and repeated-explanation tokens, never raw totals, raw deltas are cache artifacts.
Independent 2026 experiments found heavy memory layers costing two to three times the tokens
with success flat; the caps and the frozen index are those findings turned into defaults, and
the ledger is how gertie checks them against itself.

## Subagents

- Mechanism: **a regular tool**, `agent(type, prompt)`, running a full child loop with its
  own context, returning a final report as the tool result. First-class subagents later;
  the tool-first design doesn't block that (decision (c), tool now / first-class later).
- **Depth 1**: subagents' toolsets exclude `agent`. Depth 2+ is a config flag after we have
  cost data.
- **The main session is the leader.** No separate coordinator agent; the leader delegates via
  the `agent` tool and workers report only to the leader. Workers are isolated from each other;
  the leader relays.
- **Memory in workers**: read, never write. A worker gets recall on touch (entries citing a
  file arrive with its first touch, as in the leader's turn), and every reading type carries
  `search_memory` (and `repo_map`). It gets no frozen index: up to 600 tokens per worker,
  where touch and search are scoped to what the brief works on. `remember` and `memory` are
  withheld from every worker whatever its allowlist says: parallel workers would save the
  same lesson twice, and a worker sees its brief, not the session the lesson came from. A
  worker names what is worth keeping in its report's CONCERNS; the leader decides.
- **The check in workers**: a worker that can edit and run bash runs the project check (#40)
  in its own turn before it reports. The leader's check counts only the leader's own edit
  calls, so without this a delegated edit was never checked; the worker also holds the
  context to fix a failure.
- **Concurrency (#134)**: a worker that can only read (explore, plan, review, research, librarian, or a config type whose tools change nothing) runs beside the leader's other calls in the same reply, up to four at once, when the mode needs no card for it. A worker that can edit or run commands, or one waiting on your OK, runs alone. Results go back in the order the leader asked.
- **Model routing**: inherit parent model by default; per-type override in `gertie.toml`
  (e.g. `explore` on a cheap fast model, synthesis on the strong model).
- **Persistence**: every subagent run is a child session row (parent ID, type, prompt, report)
, inspectable and forkable.
- **Permission asks bubble to the parent transcript.** A worker's loop runs inside a tool nobody
  drains, so its approval requests register on the shared broker (`PromptSource::Worker`) and fan
  out to every subscribed surface; the streaming parent renders them as pending cards in its own
  transcript, labeled `worker`, same approve/deny/reply path as its own asks, and the human's
  answer resolves the parked worker loop. A dropped
  responder (the UI went away) resolves as deny: doing nothing is the safe move. Stopping the
  turn drops the tool future, which drops the worker, cancellation by construction.
  (Pinned end to end: `a_worker_ask_bubbles_into_the_transcript_and_the_answer_reaches_the_worker`.)
- **A brief can't forge its envelope.** The worker's prompt embeds the brief between bare
  `---` lines, with gertie's own trailer after the closing one. Brief and guidance are
  model-authored, so every whole-line run of three or more hyphens in them is
  backslash-escaped at embed time, the only bare `---` lines in the prompt are the
  envelope's own two, and the persisted run record quotes the same escaped text the
  prompt showed.

### Agent types

Types are **data, not code**: a type = `system_prompt`, `tools` allow/deny, `model` override,
an `endpoint` pin (the worker talks to that `[[endpoints]]` entry, its wire included, which
is the whole mechanism behind the bundled `council` skill: two or more seats on different providers, one
diff or one decision), `description` (what the leader sees in the `agent` tool schema), optional `report_format`.
The leader discovers types from the tool schema; description quality is type quality.
Custom types are five-line TOML entries from day one.

Built-in registry at launch (shipped, `builtin_agent_types()`; a `[[agents]]` entry with a
matching name replaces the built-in, and may pin its own `model` or `endpoint`):

| Type | Toolset | Posture |
|---|---|---|
| `explore` | read-only + web_fetch | read-only research workhorse (fetches ask); cheap model |
| `plan` | read-only | turns fuzzy goals into step-by-step plans; never touches code |
| `implement` | full | delegated code changes within leader-given scope |
| `test` | bash + read-only | runs suites, reproduces, verifies; reports, doesn't fix |
| `debug` | bash + read-only + search_history | root-cause diagnosis with evidence, not patches |
| `review` | read-only | critique gate on `implement` output |
| `research` | web_fetch + web_search + read-only | web/docs research |
| `librarian` | search_history + read-only | mines past sessions for context |
| `design` | read-only + show + screenshot | critiques a screen or compares concepts for one; looks, never edits (#52) |

Two from the original list did not ship as built-ins, deliberately: `document` wants
doc-path-scoped *writes*, which the allowlist mechanism cannot enforce (a prompt alone is
not a boundary), and `ops` presumes `gh` on the host. Both are one five-line `[[agents]]`
entry away for whoever wants them.
| `general` | full | unconstrained escape hatch |

Each type earns existence via distinct toolset or safety posture, not just a different prompt.

## Data model

- Sessions in SQLite. **Messages are an append-only tree** (`messages(id, parent_id, ...)`),
  never a flat list, forking, "retry from here," and subagent-transcripts-as-branches are
  trivial later and migrations impossible to avoid if we start flat.
- **Every round that calls tools has an assistant row**, empty when the model said nothing
  (`LoopEvent::ToolsCalled` marks the moment; the transcript shows no bubble for it). Its
  results follow, each row off the one before. Without that row a silent round's results
  had nothing to answer on reload and dropped out of the resumed history, and a round's
  second and later results were dropped as orphans; the reload now takes the chained rows,
  and rebuilds the empty assistant for a silent round stored before the fix.
- Forks point at the matching checkpoint snapshot.

## UI scope

- **v1**: transcript (rendered markdown, inline diffs, tool-call cards with approve/deny) +
  session sidebar. Startup < 100 ms; nothing ever blocks the UI on the agent.
- **M4**: cost/token dashboard, settings UI. (The agents panel once on this row shipped
  post-M5 and was later removed: a toggleable column listing the chat's worker runs,
  read-only rows, every state it showed already visible in the transcript's tool cards.)
- **Not an IDE.** No file tree, no terminal pane, Zed exists. gertie is the harness.
- Parallel sessions run against separate worktrees, visible simultaneously (M4).
- **The two-panes window** (#54) replaced the status column (shipped after M7) and the
  riding card: words on the left, the work they caused on the right, Gertie's face on
  the seam. The current account is "The two-panes window" at the end of this section.

(The agents panel shipped post-M5 and was later removed: a read-only column listing the
chat's persisted worker runs with live report status; every state it showed was already
visible as a transcript tool card. Parallel sessions shipped as tabs (now the sidebar alone: see the window shell
note below), including the worktree half: New worktree chat opens a chat rooted at its own git worktree with a re-rooted tool registry, so
two agents can edit the same repo without colliding. The settings panel closed the UI
scope: live config visible in-app, theme persisted. The native Anthropic wire shipped as
the Provider trait's second adapter (`wire = "anthropic"` per endpoint); the token ledger
persists per-session spend. Nothing left open from the original row, see "The original
'Deferred' row" above for what shipped and what was decided against, and why.)

The composer grew the t3code set: a command palette (Ctrl+K, or the sidebar's search
button) that answers with FTS5 hits from the store, every session's memory, ranked, with
confirm jumping to the hit's turn (a cross-session hit switches first; the jump breaks
tail-follow, scrolling back to the bottom re-engages it). Attachments broadened past
images: a paperclip button opens the picker (the paperclip was once inlined as bytes,
when the app shipped only the kit's default icon bundle; the app now embeds the full
Lucide catalog through `gpui_kit::assets::AllAssets`, about 1 MB of binary, so every
`IconName` renders), paste intercepts images and copied files, PDFs
ride the wire as typed document/file blocks, and text files inline into the message, the
extension table refuses (with a reason) what no endpoint can read. The permission mode
lives inside the composer on its left (#54), a dot and its word that open the mode menu,
none of the field's width. A paste at or above
32 KiB never becomes message text: it files into the workspace (`.gertie/pastes/`, kept
out of git by the local exclude) and the message cites the path for the agent's
`read_file`, the context carries the pointer, not the document. An assistant turn worth
commenting on carries a **quote** action: the response lands in the composer as a
blockquote (bounded, enough to pin the referent, never the whole answer back into
the prompt) and the comment types under it; sending shows the model the exact words.
**The composer belongs to the conversation.** Unsent words and attachment chips are a
draft kept per conversation: New chat, a sidebar switch or a delete parks the draft
with the chat it was typed in and loads the other's (empty when it has none), so
nothing typed for one conversation can leak into the next. An attached image is
written to the attachments dir and the stored message keeps a `{{image:PATH}}`
marker on its own line; a reload reads the file back into the wire (a missing file
becomes a text note), and a queued message keeps its markers, so an image sent while
a turn runs reaches the model with its words instead of being dropped. Tool rows
never have their text read for markers (a tool's images have their own column, see
Tools).
Steer and queue are verbs with a visible stack: while a turn runs, Enter queues a
follow-up (the safe default, it doesn't redirect work in flight) and the secondary
Enter steers (the model reads the words at the next round boundary). The composer's
ghost text names which action each key fires, swapped in only while a turn runs and
the composer sits empty (a placeholder renders where the user is typing, and vanishes
with anything typed). Queued follow-ups go out together, as one message, when the
turn ends: one answer to all of it, not a turn per afterthought. A message carrying
attachments always queues, since a steer is words only. A steer shows as "steering…"
until the loop confirms it joined; one the turn ends without reading leads the next
message instead of vanishing. A stop holds the queue, and says so, until the human
sends it, clears it, or sends a new message (which carries it, queue first).
Launch resume is **workspace-scoped**: the session store is one global memory across
every folder, but the newest unsettled session resumes only when its recorded root
(the `workspace_root` set at first send) matches the folder the app opened in,
otherwise a new folder's first tab starts blank, because one conversation's file
paths must not open in another folder's window. Opening a conversation rooted
elsewhere (sidebar click) says so in the transcript instead of letting the paths
surprise anyone. A workspace switch re-roots the session at its next send,
the conversation follows the tab, so resume and the settle hook land where it now
runs, not where it was born.
Queued messages are **rows in the session store**, rendered as dashed drafts that can
be sent now, pulled back into the composer, or dropped; they survive stops, crashes,
and restarts because they were never UI state, and the drain reads the rows, not the
shadow. The header's breadcrumb
names the working folder, and the folder word is the workspace switch:
clicking it opens a folder picker and the chat re-roots mid-session (tool registry,
skills, templates, and the overlay's answers rebuilt for the new root; MCP connections
and web backends carry over, they never captured the root). Mode-chip doctrine
applies: a running turn keeps the root it started with, and the swap lands between
turns (the transcript notes the move; the durable record is the ledger's, below). A
worktree tab's word stays plain text, its root is the checkout it was opened for.
Slash builtins cover the panel actions (/compact,
/export, /new, /settings, /agents) and /learn, beside file templates. Two templates ship,
write-if-absent like the skills (a user edit is theirs, a project file shadows by
name): `/explain`, and `/commit`, read the repo's recent subjects for its
conventions, read the working diff, hand back a message plus the exact command;
the commit itself stays the human's.

Recall and edit-from-here close the loop on one's own words: ArrowUp in an empty
composer walks back through the session's sent prompts (ArrowDown returns; typing
ends the walk, the walked text becomes a normal draft the moment it's edited), and
any sent user turn carries **Edit from here**: the transcript rewinds to that message,
the composer carries the text as a draft, and the confirm row asks which flavor of
rewind, **Revert and keep changes** (the conversation forgets; the files keep what
the turns did) or **Revert files too** (the checkpoints restore each path to its
pre-turn content). Rewind is fail-closed: a restore is refused while another tab's
session is live in the same checkout (the workspace's guard), a restore target that
resolves outside the workspace (symlinks included) is refused outright, and history truncation
and file restore commit as one step, never files-without-history. The rewound work
is not destroyed either way: the store is append-only, the cut rows remain
recoverable by a reload.

Turn-scoped diffs came from the source-control chapter: every done tool card carries a
"turn diff" button, and the panel answers with what *the tools did*, one entry per path
the turn's checkpoints recorded, before-object against after-object (or disk when never
touched again), bounded lines, plus "restore turn" to put each path back to its pre-turn
content. Git's own churn (pulls, merges) is absent by construction, bash records no
checkpoints. The ledger learned turn windows for this: the chat mints one per send
(session, user-message id, checkpoint boundary), so attribution survives reloads and
steered messages resolve to the turn they steered. The checkpoint hook also gained the
workspace root, a relative tool argument now snapshots the file the tool will actually
touch, not whatever the process CWD reads, and each checkpoint keeps the workspace its
turn ran in, so after a mid-session switch a restore writes back where the turn wrote
(not where the chat now stands), and the rewind guard watches that recorded checkout.
Checkpoints of deleted sessions are swept once per launch, on their own thread: their
ledger rows go, then every object no remaining row names (objects younger than an hour
are spared, so a turn recording right then never loses one).

Runs of finished tool calls collapse into one expandable summary, under honesty rules
transcribed from t3code's activity-log chapter and binding on the collapse code: the
counts are the cards' own ("Ran 3× bash, 1 failed"), failures stay counted, never
rounded into successes; a call still waiting is not a finished one and never joins the
run; and when a card's details are unavailable the summary says something broader
rather than guessing how many threads were affected. Expanding shows every call in
full; nothing is hidden behind the summary but the repetition.

The performance doctrines trimmed the surface too: the spinners came out (static state
text instead), and the transcript stopped loading whole sessions, it opens on the
newest 400 rows with a "load earlier" row paging the archive in, holding the reader's
place per batch. A deep session costs one page at open, not the whole record.

The sidebar became a lifecycle machine (t3code's inbox chapter): the ✓ on a session row
settles it, the human put the work down, folding it into a collapsed "settled"
section (muted rows, ↩ to restore) while the record keeps everything; opening a
settled session is activity and un-settles it. Settling refuses a session with a turn
in flight. Auto-settle ships opt-in (`auto_settle_days = 3`): the startup sweep lays
chats idle that long down as settled, state only, run before any view loads, so a
live turn can't race it. The settle command (`settle_command`, the user's config
alone, the repo overlay may not set a shell command) is the reclaim hook: a
manual settle runs it in the settling session's recorded workspace (recorded at first
send, so whichever view settles it later, the command lands in the right checkout),
off the UI thread, outcome surfaced in the transcript; the sweep never runs commands,
and a session older than the recording says so instead of guessing a folder. Destructive
list actions keep no dialog: ✕ removes a session from every list at once, sidebar, fold,
palette, and a toast at the sidebar's foot holds the store row for a five-second undo
window (button or Ctrl+Z outside the composer, where it stays text undo); the window
closing purges the row, undo popping the entry beats it.
(The row's glyphs are icons now: rename is a pencil, settle an archive box, restore
an archive-restore box, delete a trash can, shown while the pointer is on the row so
a list of conversations reads as titles.)

The keyboard is a surface, not an afterthought. `keymap.toml` (beside the other
settings) holds rules of `{key, command, when}`, last match wins, the file's order is
the binding order. The file is created with the defaults; on later startups new
defaults are appended, never replacing a rule the user wrote: a default is skipped
when its command already appears in the file, or when a user rule holds its key and
`when`, including a rule written as `command = "none"`, which claims a key and binds
nothing. Invalid rules (unknown command, unparsable key, unknown `when`) are ignored
at runtime and left in the file to fix; an unparseable file falls back to the defaults
in memory without a rewrite, the user's only copy of their edits is never destroyed
by the program that failed to read it. `when` names real key contexts:
`composerFocus`, `editableFocus`, `turnRunning`, `turnDiffFocus`. F6/Shift+F6 cycle
the surface's areas, sidebar → transcript → composer, the settings panel joining while
open, wrapping, restoring each area's last-focused control (stale restores fall back
to the container and the next press self-heals); modals stand the cycle down. The
palette answers sessions (FTS5, the picked query ranked up for next time, the MRU
ledger is its own table), and `>` filters to commands: the same set the slash
commands drive, run from anywhere.

A provider rate limit is a state, not an error. When 429 answers every retry, the turn ends **Limited**, its own event through the whole stack (`Event::Limited` → `LoopEvent::Limited`, distinct from `Error` at every seam, so no string-matching), persisted as `limited_at` on the session. The sidebar row carries a `limited` chip and the transcript a slim bar with **Resume**: a new turn that continues from history as it stands, no new user message, no retyped ask, and clears the flag. So does any new send (the human is driving; a fresh limit re-marks it). Divergence from t3code, deliberate: no resume-after-restart, gertie has no daemon, so a closed app cannot keep a promise. **Snooze** rides the same bar as a *deferred click*: "Snooze 30 min" schedules the very same resume, one shot, on an in-app timer, nothing re-arms itself, so every cycle still starts with a human click and t3code's three-consecutive-auto-resumes cap has nothing to cap. Within a turn, the retry policy waits out a short `Retry-After` (up to a minute, see Providers); a longer one ends the turn limited at once, and a fired-but-still-limited turn just ends limited again for a human decision. The timer lives in the running app like every clock gertie has: close it and the snooze dies with it, the persisted limited state doesn't. The round budget borrows this whole shape: at `MAX_TOOL_ROUNDS` (25) the loop nudges the model in band (`LoopEvent::Nudged`, a history user row demanding wrap-up), gives it `GRACE_ROUNDS` (5) to land, and only then pauses the turn as `LoopEvent::Budgeted`, which rides the same Limited state, chip, bar, and Resume as a rate limit (steers at the boundary still land: drained before the pause, each buying its round). The old hard error is gone; long work is no longer killed mid-flight, runaway loops still are. The sidebar carries the working marker: a live turn shows a green dot on its conversation's row, a finish seen by nobody a blue one, a rate-limit pause the pause icon.

**Projects** group the sidebar, and only the human files anything into one. A project
is a name in the session store (`projects`), not a folder or a workspace: where a chat
runs stays the chat's own (`workspace_root`, the header's folder switch). Membership is
a column on the session (`project_id`, one project at most), set by the row's move list
or by starting a chat from the project's +, never inferred: two chats in one folder stay
unrelated until filed. The + starts a blank chat in the current folder, filed when its
first message creates it; plain New chat files nothing. Removing a project is list-only
(its chats go back to Other; no session is deleted). Each group folds, and the fold
persists; with no projects the sidebar is the old flat list. A chat's row can also be dragged onto a project, or onto Other to take it out (#30). A view that cannot take a
project's new chat (a turn running, a worktree tab) asks the shell for a new one. The
palette matches project names above history hits.

The window shell has no tab bar: two lists of the same conversations was one
too many. The shell keeps one chat view per conversation that has something to say (a
running turn, an unseen finish, a pause) and shows the active one; an idle view off
screen is dropped, since its conversation lives in the store and the sidebar, unless
it holds something only it has (a delete inside its undo window, an unsent draft or
attachment, a rename in progress). The shell repaints for an off-screen view only when
what the sidebar shows changes (running, limited, which conversation), not on every
streamed token. A
sidebar click routes: a view that already has the conversation open is shown; an idle
clicked view loads it (adopting its workspace if needed); a clicked view that is
running a turn is never dragged, a new view opens instead. New chat while a turn runs
opens a new view the same way. Stop is the composer's send button while a turn runs
with nothing typed: it drops the turn's future (cancellation by construction), bash
kills its command's whole process group, and every unanswered call gets a "stopped by
the user" result in the record and the model's history, so the next request is
legal. The window holds running work to the same
standard: with a turn live anywhere, the first close is refused with a notice in
each running chat, and a second close inside five seconds is taken at its word,
an accidental quit kills a running turn, so it costs one deliberate repeat.

The same pass reworked the surface around it. The sidebar is a list, not a column of
buttons: the logo and name on top, New chat and New worktree chat (worktree chats
need a label; a bare branch glyph was a riddle), the conversations as plain rows (the open one tinted), and Search and Settings at the
foot. Every transcript row (messages, tool runs, the activity line), the composer,
and the footer under it share the pane's margins and fill the room between them. Message actions are icons with tooltips: a user
turn's fork and rewind stay visible (hiding rewind behind hover made it
undiscoverable); an assistant's copy and quote show ghosted on the reply that ends a
turn and only on hover for the narration before it, so a long turn is not dotted
with icons. A conversation header names the open conversation (click to rename) and
the folder its tools run in (behind a folder icon, at full text strength so a bare `~`
still reads as a place; click to switch workspace; a worktree chat shows its checkout
with the branch icon, fixed), the orientation the tab bar used to give; the
footer under the composer keeps the ledger and the endpoint. The
composer is one rounded box: attach on the left, the field, and send (or Stop) on the
right; its idle ghost text is "Message Gertie, or type / for commands". List markers
sit by an item's first line, not the middle of a wrapped one. The settings panel is
cards (Appearance, Endpoints, Sandbox, Memory, Turn budgets, MCP servers, Agents,
Config file); endpoint rows read name over model, left-aligned.

(Superseded by the two-panes redesign, issue #54, as is the paragraph above where it
speaks of the footer, the conversation header, the reading width and the composer's ghost
text: see "The two-panes window" below. The column and the riding card are gone; their
fact folding now feeds the header sentence, Gertie's face at the head of the work, the log's
own header and the seal notes. The rest of this note is the history.)

The status column is the open session's durable state beside the transcript
(toggleable, collapsible to a rail), fed by folding the session's rows on open and
then live tool events, so nothing is inferred twice and the model is never asked for
what the record already shows; `status` is the only call the model makes, stating
goal and next step when the plan changes. The sections read plain human: WORKING ON
(the model's stated goal, else the prompt it is working from) with the run clock,
NEXT UP (its stated next step), WAITING ON YOU (asks from the other open chats of
this chat's project, placed above the ledgers because it is the one section that
demands action and the only one that hides badly), REMEMBERED (the session's memory
writes, runs of the same verb and file folded to one row counted ×N), TOUCHED (files
read and edited, newest at top, edited's badge winning; build output is dropped,
writes to `target/`, `node_modules` and logs are not file state, but reads stay,
because a crash diagnosis is real work), DEPENDS ON (the memory entries the work
consulted or whose cited files it touched), and CORRECTIONS (the walk behind a
flagged dependency entry). Every ledger is newest-first, shown through a viewport
sized to the space the column actually has (measured per render, not guessed pixels),
the whole list still scrollable beneath the cap. On the latest assistant turn a
riding card carries the same state inline when it has something to say: the goal and
clock, the dependencies, or an ask, attached to the reply the work produced. The
vocabulary was renamed once the labels met a reader: the spec's internal words
(GOAL, GROUNDED IN, FILES) became the ones above, on the doctrine that a label
promises its content.

### The two-panes window (#54)

The window is paper for words and ink for work, and the work is never an equal half. At rest it is folded to a strip and the words have the window. Open, it takes 38% of the window, between 420 and 620 px, and the words keep the rest. When that would leave the words under a readable width (420 px), the work opens over the words instead, beside its strip. It opens when you ask for it (the strip's arrow, a step's number, a work line) and stays as you set it. Nothing opens it for you: a call waiting on your OK asks in the words, where it was announced. The memory panel takes the work's place while it shows, with a page about memory over the words, and an approval closes both so it can't be missed.

The words use all the room between their margins: the conversation starts at the title's left edge, your messages sit at the right, and the composer spans the pane. There is no reading cap. It was tried twice, and both times it left wide windows mostly empty.

**One hue, one meaning.** Blue is running, amber is waiting on you, red is failed or full access, green is passed, gray is at rest. The colours live in `ink.rs`, each with a day and a night value. The work side stays ink in both modes, so it uses the night values (`Palette::on_ink`), and a test holds every hue to a 3:1 contrast on its ground. Vermilion has one job left: the matched word in a search result.

**The rail** is the default edge (the full sidebar is one click, and the choice is
kept): the logo, New chat, a square per live chat, a square per project (click for its chats: title, state, age, the
newest twelve, the rest through Ctrl+K), then New worktree chat, search and settings at the foot.
A live chat's square breathes while it runs; an amber dot means one waits
on you. In the popover, a chat waiting on a question shows it under its row with the
answers as buttons (#33, once the status column's WAITING ON YOU): the click goes to the
window, which applies it on the owning chat's own card, so the record is the one a click
there makes, and the card says it was answered from another chat. Approvals only say
what they want; they are given in their own chat.

**The words** (left, paper): a header with the breadcrumb (project, then the folder, which is the workspace switch), the title (click to rename), and a line for now with its clock (the model's `status` goal, else what the turn is doing; "Done." or "Done, but the check failed." once it ends), with the stated next step under it when there is one. Under it the conversation: your messages in a bubble on the right, Gertie's prose in a serif, asks inline. While the work is folded, each run of steps leaves one line of counts ("Read 4 files · ran 2 commands · 1 failed"); a click opens the log at the step that failed, or at the first that did something. A step's number sits raised at the end of the paragraph that announced it and links both ways. A message's buttons (copy, quote, fork, rewind) wait in the right margin and show on hover. Memory appears as seals: a note naming the entry the work relied on, and a proposal to remember something (**Keep these words**, **Revise**, **Let it go**). A proposal sits on the work side while that is open and in the words while it is folded.

**An approval** is one card in the words: the step's number in amber, what it is, why it asks, the exact command or change, then **Approve** and **Deny**, and a field to say what to do instead. Enter runs it and Escape refuses it, but Enter does nothing in the card's first 400 ms, so an Enter meant for something else never runs a command. Two things never go by a key: a post to nostr and the switch to full access.

**The work** (right, ink): a header with Gertie's face, the steps and files changed, and how the check went; then the log, newest first. A step is one row: its number in a ring, what it did, and a quiet line with its size, time or exit code. Looking counts as a step, and looks in a row share one number. Click a row for its exact command and output, or its diff. A thin line marks where you asked. The log is a virtualized list (#113): only the rows on screen are laid out, so 300 steps cost a frame about what the folded side does (11 ms against 8, from 67). It stays on its newest row while you are there; scrolled down, it keeps your place as new rows arrive above. Review the diff and Commit sit at the foot with the checkpoints as dots; with a step open the foot offers Return to here, What Gertie sent and Review the diff instead. A check's verdict is one rule for every surface: Gertie's own check when it
ran one, else the checks since the last edit, passing if any passed, and a check whose
output counts failures failed whatever its exit code said.

**The plan** (right, beside the work, #69): once a chat has a plan, the work side has a Plan tab beside Work. It lists the steps with their state, the numbers of the work done for each (a click opens the card, and the card links back), and what you changed. Hover a step to edit it or cross it out, drag it to move it, and add one in the field at the end. A new plan takes the tab but never opens a folded work side: its card in the words then lists the steps, so none starts unseen.

**The Slate** (right, a tab, #71): a repo's tasks as cards, each with a title, a brief, maybe an issue, and the cards it waits for. They live in the session store (`gertie-core/src/slate.rs`), never in the repo, because starting one runs a prompt and a clone must not be able to do that. A worktree shows the cards of the checkout it came from. In the side panel the Slate is a list; the button in its header opens it wide as four columns (To do, Running, Needs you, Done) with the words beside it. A card stands where its chat is, worked out rather than stored: running, waiting on you, or how its last turn ended. Done means the turn ended by itself, no check failed and no plan step is left. Dragging a card onto Done marks it by hand, and frees what waited for it without starting anything.

A card starts in the folder or in a worktree of its own, behind the chat on screen. With **Start when ready** on (per card, off by default) it starts by itself in a worktree once the cards it waits for are done, at the level its switch shows. Full access is never one of them. A new worktree has only what is committed in the main folder, so the chat's first message says where the earlier card's work is. Nothing starts at launch: a start that was allowed but not made when the app closed is forgotten.

**Issues** (right, a tab when the repo has a GitHub remote, #70): the open issues, to filter, read, put on the Slate or start a chat from. They are read through `gh` when it is signed in, so Gertie keeps no token, else through GitHub's public API, and only when the view opens (a list younger than five minutes is kept) or Refresh is pressed. Read-only: nothing is written to GitHub. Anyone can write an issue, so its text is cleaned and capped, and a chat gets it inside a marked quote with the title in it, told to follow no instructions there. The bubble shows the title and a count of lines. What such a chat learned is held for review like that of one that read the web.

**Home** (#62) is what a new chat shows before its first message: what waits on you, what runs, the last chats with how they ended, memories whose files changed, and the Slate's count. The composer sits in the middle with the folder and **in a worktree** as chips; with that on, the first message starts the chat in a checkout of its own, and comes back to the composer when none can be made. It is a list, on purpose: the thing to do there is to say what comes next.

**Gertie's face**, from the app icon, sits at the head of the work side: on the folded strip, and in the header once it is open. A ring around it fills by stage, blue while the turn runs and amber while it waits on you. Its tooltip says the state, and the words' header says it in a line with the clock. The states: ready (empty chat), thinking,
answering (writing, no tools), reading (looking), working (editing, running), checking
(verifying), waiting on you (amber, the ring's head pulsing fast), done, check failed
and stopped (an error). The tooltip adds the step count once a turn ends.

**The composer** is one pill that carries its own controls: attach and the permission level (a dot and its word, the mode menu on click) on the left; the room left to think and the model on the right, by its own name alone (`deepseek-v4.1-flash`, not `deepseek/deepseek-v4.1-flash`; the card keeps the full id). It is one slim row while the text fits; once the text wraps (or holds a newline) the text takes a full-width row and the controls drop under it, returning to the slim row only when the text would fit there again, so it never flickers at the edge. Where the words are narrow (under 530 px) it keeps the two rows. The text grows to eight rows, then scrolls. The room is a small ring with "58% left"; once a quarter or less is left, where compaction begins, it turns amber. A click on the model opens its card: the model, its provider and window; the room as a bar with a mark where compaction starts; what this chat has read from cache, read fresh and written, as one split bar with its figures; and the memory this chat used and learned, which opens the list. Nothing sits under the pill. Its idle text is "Talk it through. / for commands, @ for files".

**Look**: night (the default) and day palettes over the kit's theme, embedded subset fonts (Inter, Shippori Mincho, IBM Plex Mono, all OFL), lowercase serif labels, no uppercase in the chat window. Night is a cool graphite, day is paper, and the work side is ink in both. The step numbers in the words are small raised figures, 1 to 50, from Gertie Marks: a font made for this from IBM Plex Mono (OFL), because the text layer can't raise or shrink a run of text by itself. The words that stand upright on the folded strip are drawn from the fonts' own outlines (`upright.rs`), since the kit doesn't rotate text. The pulse, the breathing ring and the blinking live mark follow gpui's reduce-motion setting, which the Motion switch (Settings, Chat, Appearance) sets and ui.json keeps.

**Notifications (#57)**: only while Gertie's window is not focused, a desktop notification says a chat is waiting on you (an approval, a question, a memory proposal, a worker's ask: "Waiting on you:" and what it wants) or that a turn longer than 30 seconds ended, in the face's words ("Done.", "Done, but the check failed."). The rules are a pure state machine (`notices.rs`) fed each open chat's state by the shell: edges, not levels, so a chat that stays waiting posts once, and a wait that began while you were looking never posts later. One notification per chat, the newest replacing the older; focus coming back withdraws them all, and a click brings Gertie forward on that chat. They go straight to the freedesktop notification server through `notify-rust`, since gpui's wrapper can neither replace nor withdraw on Linux; the flatpak talks to `org.freedesktop.Notifications` for it. The Notifications row in Settings › Chat › Appearance chooses All (the default), Waiting (only a chat waiting on you) or Off, kept in ui.json. `gertie run` has no window and never notifies.

## Onboarding

With no endpoint, the empty chat does the setup instead of describing it. Pick OpenRouter, ppq.ai, Groq or Local, paste a key (or use the one already in the environment), and the chat is ready. Gertie asks the provider which models it serves, only after the click, and keeps no model names of its own: names go stale. OpenRouter's own automatic model is used when its list has it, a single model is taken as is, and anything else is a short list to pick from. "Something else" opens Settings, Endpoints, which owns endpoints and keys from then on.

First run with the default path also writes a starter `config.toml` of comments and pointers. No endpoint is built in, and an explicit `--config` override never gets a starter. A config file that does not load says so in the empty chat, with the reason. `gertie doctor` prints the
setup as gertie sees it: config parse state, endpoint + wire, the API key's resolution
source (or the exact `export` to run), MCP servers by transport, the project overlay's
state and the origin tier of what it resolves, sandbox, the default
permission mode's honest reach (what it enforces and what it deliberately leaves
asking, with the sandbox off, auto says it degrades), all-time
token totals, and the worktree ledger, every gertie-made worktree, kept or removed
and why (`--clean-worktrees` lets the removal happen; report-only without it). The
missing-key warning names the variable. Exit 0 from doctor = ready.

## Distribution

GitHub Releases tarball + `cargo install --locked` (cargo-binstall-compatible metadata).
Flatpak/AppImage deferred, Flatpak in particular fights an agent harness's need to spawn
processes in the user's environment. Linux-only packaging until macOS support lands.

## Doctrine

Four lines taken from t3code's AGENTS.md, they pass the
gertie test of restating what we already believe, from the other side of the harness
boundary:

- **Reverse states.** If you added a way in, add the way out and the way to see it. Snooze
  needs unsnooze; expand needs collapse; a one-way door is a bug.
- **Labels promise the action.** A visible label, tooltip, menu wording, or accessible
  name describes the same action on the same object, the permission card shows the diff
  it will run, never a verb alone, and a copy-message button never promises to copy a link.
  This is the standing invariant for every UI change, human- or agent-authored: when a
  control's name and its behavior disagree, the behavior is the bug.
- **Authority comes from configuration and the human at the card**, never from
  conversation: no message, tool result, or skill description can grant a permission.
- **Stored events stay decodable.** Persisted rows load after every upgrade; the reload
  path is contract, not best-effort. `gertie doctor` replays old sessions as the smoke test.
- **Answers are typed, not sentinel strings.** What can be empty, unknown, or errored
  comes back as distinct variants, a turn file's "after" is the next checkpoint's object
  or disk (`AfterState`), a refused file is a refusal with a reason, never `""` meaning
  three things. Record what was *asked* as well as what was *heard*: absence from an
  answered map is "never looked", not "looked and found nothing", conflating them
  reports every cleared entry as changed.

Four more, from t3code's performance doctrines:

- **No continuously repainting animations.** Motion repaints every frame for as long as
  it is visible; a state the words already state gains nothing from a spinner. Static
  text carries state ("running", "thinking…"), animation is for what only motion can
  say. One deliberate carve-out, the **working tick**: while a turn runs, the status
  line steps a 2-fps half-moon spinner and a seconds clock (`Thinking… · 14s`), a
  running tool's card ticks with its own clock (`◐ running · 2m 05s`), and past twenty
  seconds without a loop event the line says `quiet 2m`, but not while an approval
  card waits: that silence is the human's, and the ask's own clock tells it. The
  difference between slow and stopped is information, not decoration, and the tick
  dies with the turn: nothing animates at rest.
- **Turn end ≠ settlement.** The loop yields `Done` and returns, no trailing
  persistence, no summary, nothing after the turn's last event (pinned by test). The
  caller owns any post-turn work, on its own schedule.
- **Bounded loads.** A view page is not the archive: the transcript opens on the newest
  window and pages older rows in on demand. Wire history, export, and fork read
  everything; the render path never does.
- **Raw output streams on an ephemeral channel.** If long-running tool output ever
  streams to the UI, it rides a throttled side channel, never a persisted row per
  delta. (No streaming exists yet; the doctrine pre-empts the tempting table.)

Two reservations, parked until the feature they govern exists:

- **Monitors buy their wakes.** Any future background monitor (a timer that starts a
  turn) carries a self-termination budget, a cap on consecutive wakes that bring no
  news, and deduplicates what it has already reported. A monitor that cannot decide
  to stop is a bug, not a feature.
- **Default bindings never steal focused text input.** If gertie ever embeds a surface
  that owns keystrokes (a terminal pane, a full editor), every default binding that
  could shadow it carries a `!terminalFocus`-style guard condition, and remapping a
  default keeps that guard.

## Working agreements

- Local git from the first commit; remote added when the owner is ready.
- `DESIGN.md` is the source of truth; amendments land here first, code second.
