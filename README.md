# Gertie

A coding agent for the Linux desktop. You say what you want done; Gertie reads the code, edits files and runs commands in your repo, shows every step as it happens, and asks before it changes anything. It works with any model you point it at, remembers what it learns about your project, and keeps everything on your machine.

Under the hood: a native, GPU-rendered app, a headless core that is a plain Rust library, sessions in SQLite, zero telemetry and no accounts.

<p align="center">
  <img src="assets/gertie-chat.png" alt="Gertie: the conversation on the left, with a page it built shown as a mockup at desktop and phone width, and the work it did on the right, with Gertie's face at the head of the work" width="960">
</p>

```
gertie-core       headless agent core: loop, sessions, permissions, checkpoints
gertie-providers  provider adapters (OpenAI-compatible + native Anthropic wire)
gertie-tools      built-in tools, sandbox, skills, MCP client
gertie            the desktop app (gpui) + `gertie run` headless shell
```

## Why

Most agent harnesses are either Electron apps or CLI wrappers glued to a cloud. Gertie is
a native Linux desktop app with the same engine available headlessly: one core, two
fronts, and nothing that listens beyond your own computer.

- **Local-first**: sessions persist in SQLite with full-text search over every message
  ever recorded. Every turn is checkpointed (git-style snapshots) before file-mutating
  tools run.
- **Permission broker**: reads are auto-approved; writes and shell commands prompt, with
  the diff shown before you decide. Opt-in [Landlock](https://landlock.io) sandboxing isolates bash children (system read-only, writes limited to the workspace and /tmp), and `sandbox_network` can close their network too: TCP only, or everything in a network namespace of its own.
- **Subagents, not a monolith**: nine built-in agent types (explore, plan, implement,
  test, debug, review, research, librarian, design) dispatched by the leader; define your own in
  TOML, pinned to any configured endpoint: a council of models can review one diff or weigh a decision
  (the bundled `council` skill runs it: each answers alone, then they read each other, then the main agent sums up). Workers never spawn workers. They read
  memory but never write it, and a worker that edits runs the project's check before
  it reports.
- **Projects**: named groups for organizing conversations (not folders). File a chat
  under one from its row's move button, or start it from the project's +; a chat is in
  one project at most, and ones you haven't filed sit in Other. Leaving is one click on
  the row too. Each group folds, removing a project only takes it off the list, and
  Ctrl+K finds projects by name.
- **Any model, made sharper**: the harness carries what weaker models miss. A ranked map
  of the repo's code (tree-sitter) sends the model to the right file first; memory
  entries citing a file arrive when the model touches it; when a turn edited files, the
  project check runs before the turn can end; bash output is shaped and re-read files
  collapse, so tokens go to new information; compaction starts at 160k tokens whatever
  the window claims. `gertie eval memory` and `gertie eval nav` score each configured
  model and suggest per-model settings (`memory_writes`, `tool_guidance`). The agent
  can look at its work: `screenshot` renders a page or captures a window,
  `read_file` on an image shows the picture, and `show` hands it its own drawing or
  page as a picture while putting it in front of you.
- **Pictures and mockups in the chat**: images show inline in the conversation (your attachments, screenshots, charts and SVGs the agent makes, images its reply links), and a click opens them full size. An HTML page the agent creates renders as a mockup at desktop and phone width, with Open live for the real page in your browser. With an image model configured (`output = "image"` on an endpoint), the agent can draw a new picture with `generate_image`, saved into the workspace.
- **Help with interfaces**: the first UI edit of a session brings the model a short checklist (states, accessibility, wording, timing) and names your project's design system. The `design` agent critiques a screen or compares concepts, and with the critique on (Settings, Design) it looks at every UI change before the turn ends. The critique is off by default, and needs a model that reads images and either Chrome (or Chromium, Brave, Edge) or a browser MCP.
- **Long work without stopping**: a turn goes on for as long as it makes progress, with no fixed number of steps. When it only repeats itself, Gertie asks the model to try another way, then pauses if that doesn't help. The rounds and tokens used so far show beside Stop, and you can cap a turn's tokens in Settings, Tools & agents.
- **A plan you can change**: for bigger jobs Gertie writes its steps down first, in a Plan tab beside the work. Reword, reorder, cross out or add steps, before it starts or while it runs. In supervised mode nothing changes until you press Start the plan.
- **A Slate for the project's tasks**: cards beside the chat, each started in a chat of its own, in a worktree if you like. A card can wait for others and start by itself when they're done. You see at a glance what runs and what needs you.
- **Your GitHub issues, next to the work**: read the repo's open issues, put them on the Slate, or start a chat from one. Read-only, through your own `gh` sign-in, and only when you look.
- **A home that says where things stand**: a new chat opens on what waits on you, what runs and what finished, with a place to say what comes next.
- **Settings that apply at once**: every change in Settings, and every switch of the permission level, reaches the chat right away, a running turn at its next step, with no restart. Each chat keeps its own permission level.
- **Notifications when you're elsewhere**: while Gertie's window isn't focused, a desktop notification says a chat is waiting on you or that a long turn ended. A click opens that chat, and coming back to Gertie clears them. Choose All, Waiting (only when a chat needs you) or Off in Settings, Chat.
- **Your chats in a browser, on your phone too**: turn on Remote access in Settings, pair with a six-digit code, and the page shows your chats with the work beside them. Read and continue them, answer questions, approve or refuse commands and edits. It is off by default and Gertie itself listens only on your own computer: [Noscat](https://github.com/Letdown2491/noscat) carries the page to your other devices. Full access, nostr posts, skill proposals and third-party tools still wait for you at the window.
- **Parallel and worktree chats**: a running turn keeps going while you open another
  conversation from the rail or the sidebar, which mark it running or finished. New worktree chat
  starts a chat in its own `git worktree`, so two agents can edit the
  same repo without colliding. Settings can give each new worktree your `.env`, share `node_modules` with it, and run a setup command. Stop ends a running turn and cancels the model's
  request, so a stopped reply stops costing output tokens.
- **Words first, work on the side**: paper for words, ink for work. Gertie's reasoning reads in a serif, numbered where it caused work (click a number to jump to its card, and back). The work rests folded at the right edge and opens when you ask. A step that needs your OK asks in the words: Enter runs it, Escape refuses. The log reads in plain words ("Read lines 10–40 of chat.rs", "Ran the tests: 112 passed"), newest first, and a click opens a step's command and output or its diff. Gertie's face sits at the head of the work and says where the turn
  is: reading, working, checking, waiting on you, done, check failed. Memory it relied
  on shows as a seal note, and what it wants to remember is a seal you keep or let go.
  The composer holds the permission level, the room left to think and the model; it stays one slim line until your
  prompt wraps, then gives the text the full width.
- **Memory that looks after itself**: Gertie keeps the facts worth keeping as plain markdown in your repo, each traced to the session it came from and the files that support it. It suggests new ones between turns, links related ones on its own (each link can be undone), and once a week looks over overlapping, outdated and unused entries and suggests what to merge or retire. You keep or let go every suggestion. `gertie doctor` shows the store's health.
- **A voice you set once**: a `voice.md` beside your config (seeded on first run, yours to edit) goes into every chat's system prompt, and reaches a running session on its next turn when you edit it, so replies and the docs, READMEs and commit messages it drafts come out sounding like you, not the model. A project overrides it on style with `.gertie/voice.md`. Point it at a sample of your own writing and it matches your sentences, not a house style.
- **Any endpoint**: speaks the OpenAI-compatible wire (ppq.ai, OpenRouter, Ollama,
  vLLM, Gemini's compat endpoint) plus a native Anthropic adapter. Fallback chains: when
  an endpoint dies before producing content, the next one takes over invisibly. Each endpoint can set how long its model thinks (`reasoning_effort`), and a rate-limited request waits as the server asks and tries again instead of failing the turn.
- **Editable settings**: a modal over the window with eight sections (chat, endpoints, memory and search, tools & agents, skills, design, Nostr, remote access); each change saves as you make it, through
  `toml_edit`, so your config comments and hand-written keys survive. An MCP server's command line, environment and timeout are all editable there. Endpoint changes apply to open chats immediately.
- **MCP**: external tools over stdio *or* Streamable HTTP. Server tool descriptions are
  treated as untrusted input (sanitized, capped); every MCP call prompts. Image results reach a model that can read them, and each server can set how long a call may take (`timeout_secs`, 120 by default).
- **Token ledger**: per-session and all-time token totals, persisted locally. No
  prices-per-model by design; they rot, tokens don't.

## Install

Gertie runs on Linux, on Wayland or X11, with GPU rendering. Every [release](https://github.com/Letdown2491/gertie/releases/latest) carries:

- **Debian and Ubuntu:** the `.deb` (`sudo apt install ./gertie_*_amd64.deb`).
- **Fedora and friends:** the `.rpm` (`sudo dnf install ./gertie-*.x86_64.rpm`).
- **Flatpak:** a bundle for x86_64 and aarch64 (`flatpak install --user gertie-*-linux-x86_64.flatpak`; its runtime comes from Flathub). Gertie is also in [Orchard](https://github.com/Letdown2491/orchard), a flatpak store that verifies what it installs.
- **The bare binary:** `gertie`, for your PATH. It needs the usual client libraries (on Debian/Ubuntu: `libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libxcb1-dev libvulkan-dev`).

`SHA256SUMS` lists every file's checksum.

**From source** (Rust 1.97+, Linux on Wayland or X11 with GPU rendering):

```sh
git clone https://github.com/Letdown2491/gertie.git
cd gertie
cargo install --locked --path gertie   # installs the `gertie` binary
```

(The maintainers build and test inside a pinned container via `./scripts/build.sh`; a
plain `cargo build` works too: `gertie` needs the usual Wayland/X11 client libraries.
`scripts/install-user.sh` installs a container build into `~/.local` with its desktop
entry and icon: the release binary by default, `--debug` for the debug one.)

`gertie doctor --check-updates` compares your installed version against the newest release.

If a tool keeps getting calls with fields missing, start Gertie with `GERTIE_TOOL_LOG=<file>`: it writes down every tool call exactly as an OpenAI-compatible endpoint sent it. The file holds whatever the calls hold, so look it over before you share it.

## Quick start

```sh
gertie doctor          # checks config, endpoint, and key resolution; exit 0 = ready
gertie                 # the desktop app
gertie run "fix the flaky test in ci and explain why"   # one headless turn
gertie eval memory     # scores each configured model on using memory (live calls)
gertie eval nav        # measures what the repo map saves each model in finding code
```

First launch writes a starter `~/.config/gertie/config.toml` with comments and pointers
only: no endpoint is built in, so none is invented for you. Add yours in the app
(settings, Endpoints) or by hand:

```toml
[[endpoints]]
name = "mine"
base_url = "https://your-provider.example/v1"   # any OpenAI-compatible server
model = "the-model-id"                          # the id your endpoint serves
api_key_env = "MY_API_KEY"
```

Keys resolve from the environment first (`MY_API_KEY` above); a local server needs
no key at all.

**Memory and instructions**: Gertie remembers across sessions. Facts it proposes, between turns or when you settle a session, land as a seal in the conversation you keep, edit or let go, and the memory panel shows everything it remembers, where each entry came from, and what needs a look; rules that must always apply go
in `AGENTS.md` at the repo root (or `~/.config/gertie/AGENTS.md` for global ones). An
`AGENTS.md` in a subdirectory scopes its rules to that part of the tree: Gertie loads it
the first time it reads or edits a file under it. All are plain markdown you can edit by
hand. [docs/memory.md](docs/memory.md)
explains the whole system, including the weekly cleanup pass ("dreaming").

<p align="center">
  <img src="assets/gertie-memory.png" alt="Gertie's memory panel: entries whose cited files changed wait under Needs a look, each with Revise, Keep as is and Let it go" width="960">
</p>

`config.example.toml` documents everything else: wire selection (`openai` |
`anthropic`), fallback endpoints, MCP servers, custom agents, search backends,
sandboxing. `gertie run` prompts for approval of mutating tool calls; pipe-safe mode
denies them unless `--yes` is given, and `--yes` refuses uncommitted work unless
`--allow-dirty` is given too. [docs/TOUR.md](docs/TOUR.md) is the guided
version of this whole list.

## Security posture

- Zero telemetry. Outbound traffic: the endpoints you configure, the search backend,
  and `web_fetch` to model-chosen hosts (each fetch prompts with its URL; the update
  check is opt-in), and GitHub when you open the Issues view of a repo hosted there.
- API keys resolve from the environment (`api_key_env`), never required in the config
  file; a literal key is allowed but flagged in the status line. Commands the agent runs and MCP servers start without them: every `api_key_env` and anything named like a key is withheld, unless `[security] keep_env` lets it through.
- Tool calls: reads auto-approved; `web_fetch` shows a card with its URL before it
  dials; writes and bash prompt with a diff; an edit to a file that runs later (git hooks and config, `AGENTS.md`, `.envrc`, `.gertie/`, `.cargo/`, `.vscode/` and the like) asks in every mode short of full access; bash can be Landlock-sandboxed at the
  kernel level (opt-in), and a sandboxed command the auto mode runs unasked can't change those files either. `screenshot` asks before capturing; the auto mode runs a
  capture of a project page or a localhost dev server unasked, never a window, the
  screen, or a remote page. A page shown as a mockup renders offline unless you turn on loading from the web in Settings (a repo can't), and even then it can't reach your computer or local network unless you allow private fetches. Mockups and screenshots of project pages load no file from outside the workspace.
- Remote access (Settings → Remote access) is off by default and serves only `127.0.0.1` for paired
  devices. Other local user accounts and processes on this computer can still reach that loopback
  port, so pairing codes and device sessions guard it; turning Remote access off closes the port.
  A paired device can read every chat you have, stored ones too, write to them and approve tools, so forget one you lose. A stored chat goes on in the mode it was left in.
  Switching to Full access, nostr posts, skill proposals, and MCP or other
  third-party tool calls always stay in the desktop window and cannot be approved from the phone.
- MCP tools are third-party code: descriptions are sanitized untrusted input and every
  call prompts: the user is the capability system.
- Long-term memory is advisory and auditable: plain markdown files you can read and edit, every entry traced to its source session. By default the only change that applies without asking is a link between two memories you already have, shown on a card that undoes it. Automatic memory writes in Settings, Memory (`auto_apply` in `[memory]`) can also let new facts apply automatically; changes to an existing memory always wait for you. A memory file a cloned repo ships is untrusted: the files it cites are read only inside the workspace. See [docs/memory.md](docs/memory.md).
- Nostr is off until you log in, and Gertie never holds your key: it pairs with your NIP-46 signer app, which signs each post. Logged in, Gertie talks to your configured relays and the signer's. Every post, reply, reaction and repost shows its exact text and waits for your click, in every permission mode, and only the leader can post (workers can't). Notes read from relays are fenced as untrusted text, and a note is taken only from a relay answer that matches its id.

## Status

**2.9.0**: open Gertie in a browser, on your phone or another computer through Noscat, to read and continue your chats, approve permission cards and answer questions (off by default, paired with a code, and never able to switch to Full access); your `voice.md` rules now shape every chat reply and update on your next turn after an edit; Settings lets you choose how much memory applies on its own; Gertie tells the model which permission mode you are in; and worker cards, corrections, and recheck flags settle cleanly. 2.8.0: you can teach it a procedure: type `/learn` and it writes up what the chat worked out as a skill, or learns from a file or a page, and shows you the whole diff before anything is saved; Settings, Skills lists every change to a skill and can roll a saved one back; and memory now knows when entries are about the same thing. 2.7.0 let you see and steer the work as a whole: a plan you can edit while it runs, a Slate of tasks that each run in a chat of their own, your GitHub issues beside them, and a home that says what waits on you. New worktrees come with your `.env` and a setup command, and a long tool call no longer drops a piece of itself. 2.6.0 let long tasks run without stopping to be told to go on, and helps with interfaces: a checklist, a design agent, and an optional critique of every UI change. 2.5.0 let the agent draw pictures, run long builds in the background and retry a reply with another model. 2.4.0 brought a new look, and you can see what the agent makes: the window follows the redesign (the conversation first, the work folded at the side, approvals in the words), pictures and mockups show in the chat and the agent can see its own drawings and pages, settings and permission modes apply at once, and a notification says when a chat needs you. 2.3.0 brought memory that keeps itself honest; 2.2.0 brought faster turns and memory that looks after itself; 2.1.0 brought the work you can follow (each step live, numbered in the chat, one log per session) and nostr through your own signer; 2.0.0 brought the two-panes window. Feature-complete against [DESIGN.md](DESIGN.md), which records every decision and its rationale. New to Gertie? [The tour](docs/TOUR.md) walks the whole surface in ten minutes.

## License

MIT. See [LICENSE](LICENSE).
