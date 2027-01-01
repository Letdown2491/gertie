# The tour: what Gertie does

Everything below ships in the binary; nothing needs a plugin. Ten minutes of reading,
then try each thing as you go.

## The first minute

The first time you open Gertie it asks for a model. Pick OpenRouter, ppq.ai or Groq and paste a key, or pick **Local** for a model server on this computer, which needs none. If the provider offers more than one model, you choose from its list. That's the whole setup, and you can change it later under Settings, Endpoints. **Something else** takes you there for any other OpenAI-compatible or Anthropic endpoint.

## The loop

You type, the agent works: it reads files, runs commands, edits code, and shows you
every change. Reads run without asking; every write and every shell command shows up
as a card with the diff (or the command) before it runs. Approve, deny, or reply with
corrections in the card's text field: your reply goes back to the model as the tool's
result.

The agent asks *you* questions too: when a decision is genuinely ambiguous it sends an
`ask_user` card with clickable options (plus a free-text field when it makes sense).
Answer by clicking; the answer rides back into the work.

For bigger jobs Gertie writes a plan first: a short list of steps on the work side, in its own **Plan** tab. In supervised mode nothing changes until you press **Start the plan**. Edit, cross out, reorder or add steps before that or while it runs; Gertie follows the plan as you left it. Each step shows the numbers of the work done for it, so you can go from a step to what it changed and back. The plan stays with the chat when you close the app.

The composer is one box: the paperclip attaches images, PDFs, and text files (or paste
them), and the arrow sends. What you've typed but not sent stays with its chat: switch
conversations or start a new one and the draft waits where you left it. Attached
images are kept with the message, so a reopened chat still shows the model what you
sent. Enter while a turn runs queues a follow-up for after it
(queued messages go out together, as one message); Ctrl+Enter steers the running turn
instead. A stop holds the queue until you send it, clear it, or send a new message. With
the composer empty, the arrow becomes Stop.

Each message has small icon actions: on your messages, fork (a new conversation from that point) and rewind; on the agent's, copy (its raw markdown) and quote (the reply lands in the composer as a quote, so you can answer one part of it). The agent's final reply in a turn shows them faintly; earlier messages in the turn show them on hover. To take just part of a conversation, select it with the mouse and press Ctrl+C: a selection can run across messages, and it copies the words as you see them.

The header above the conversation names it (click the title to rename) and the folder
its tools run in (click to move the agent to another folder).

The composer carries its own controls: the permission level on its left (each chat keeps its own, and a change reaches a running turn at its next step), the room left to think and the model on its right. It's one slim line for a short message; once what you type wraps, the text gets the full width and the controls move under it. The small ring says how much room is left ("58% left") and turns amber once it runs tight. Click the model for what the work costs, drawn: how full the context is and where compaction starts, and how much this chat has read from cache, read fresh and written. The memory this chat used sits under that.

## Help for any model

Whichever model you pick, the harness does the parts weaker models skip:

- **A map of the code.** The first turn of a session sends a short, ranked map of the
  repo's source files and what each defines, so the agent opens the right file first.
  The `repo_map` tool lists a directory or a file's signatures when it needs more.
- **Memory on touch.** When the agent reads or edits a file that a memory entry cites,
  the entry arrives with the result.
- **The check before "done".** If a turn edited files, gertie runs the project's check
  (`cargo check`, `go build`, or your `[verify]` command) before the turn can end; a
  failure goes back to the agent. The check is the folder's own: switch the chat to
  another project, or open a worktree chat, and that folder's check runs.
- **A design checklist, once.** The first edit to a UI file in a session brings a short
  list with it: the states a screen needs, accessibility, wording, timing, and where your
  project keeps its colors, spacing and components.
- **Fewer wasted tokens.** Long command output keeps its head, its failures and its
  tail; a file read twice keeps only the newer copy; and long sessions compact at 160k
  tokens even when the model claims a far bigger window, so replies stay quick.
- **The workspace up front.** Each turn starts with the branch, the uncommitted changes and the project's pinned tool versions, so the model doesn't spend its first calls finding them.
- **Replies that admit they're incomplete.** A reply cut off by the output limit or a dropped connection says so, and its tool calls don't run. A server that goes silent shows as stalled rather than thinking forever. A request too big for the model is compacted and sent again, once.
- **A nudge out of loops.** The same call failing the same way gets a note to change course, and so does one that keeps giving the same answer or an edit made and undone over and over; if it goes on, the turn pauses. Errors the model has since fixed fold away in the history it sees.
- **Patient with busy servers.** A rate-limited request waits as long as the server asks (up to a minute) and tries again, a few times, before the turn gives up and says why. Each endpoint can set `reasoning_effort`, how long its model thinks before answering, under Settings, Endpoints.
- **Retry with another model.** With a second chat model set up, a link under the latest reply asks that model the same thing, for when the first one refuses. Its reply replaces the one before, files stay as they are, and it asks before every change whatever the chat's mode. The next message goes back to your own model.
- **Fallbacks you choose.** Another chat model takes over on its own when the default fails before it answers. Turn off **fallback** on an endpoint (or set `fallback = false`) for a model you only want on purpose.
- **Long work without stopping.** A turn keeps going for as long as it makes progress, and your request stays with it however often a long chat is condensed. When it starts repeating itself, Gertie asks the model to try another way, then pauses if that doesn't help, and Resume picks it up. The rounds and tokens used so far show beside Stop, and you can set a token limit per turn in Settings, Tools & agents. Subagents and `gertie run` still wrap up after 60 rounds.
- **Long commands in the background.** A command stops after five minutes at most, so the agent runs a cold build or a full test suite as a background job, which it can wait for, check and stop. Jobs end when you quit.
- **Local models, found.** **Find local models** under Settings, Endpoints looks for model servers on this computer (127.0.0.1 only, no keys sent) and reads each model's context window.
- **Eyes on the work.** `screenshot` renders a page (your dev server, or an HTML file in
  the project) in headless Chromium, light or dark, viewport-sized or the full page, or
  captures a window or the screen, and the agent looks at it. `read_file` on an image
  shows the picture. A model that can't read images gets `vision = false` on its
  endpoint and a note in place of each picture.
- **Pictures in the chat.** Anything there is to see shows inline: the images you attach, screenshots, charts and SVGs the agent makes, and local images its reply links. Click one to see it full size; the arrow keys walk the conversation's pictures and Escape closes. The agent can put a file in front of you with `show`.
- **Pictures it draws itself.** Give an endpoint an image model (`output = "image"`, see the example config) and the agent can make a new picture with `generate_image`: it writes the prompt, gertie calls that model, saves the image into the project and shows it in the chat. An image model answers no turn and never joins the fallback chain; chat stays on your text models.
- **Mockups.** An HTML page the agent creates renders as a mockup at desktop and phone width (offline, so a page styled from a CDN shows unstyled unless you turn on **Load from the web** in Settings, Design; the caption says which it was), and renders again when it changes. Open live opens the real page in your browser. `show` on a page renders it on request, and the agent sees the renders too.

`gertie eval memory` and `gertie eval nav` measure each configured model (memory use, and how much faster the map finds code) and suggest settings for it. `gertie eval memory` runs each model with memory, with the files alone and with nothing, so you see what memory adds, and `--runs 3` repeats it to show rates instead of one lucky run. `gertie eval design` builds one page without the design checklist, with it, and with the critique, and shows what each covers and costs. `gertie eval agents`, `state`, `handoff` and `nostr` check the built-in agents' reports, answers about the workspace, long hands-off tasks, and posting only when asked.

## Checkpoints and rewind

Before any file-mutating tool runs, the workspace is snapshotted. The work side is one log for the whole session, oldest first, with a separator at each message you sent: that question's summary, **Review the diff** (exactly what it changed), **What Gertie sent**, and **Return to here**. Return to here, or rewind on your message, restores the workspace to that point once you confirm: keep your files, or restore theirs too. A dot on the checkpoint timeline at the foot of the work only scrolls the log to its separator; clicking never rewinds on its own. Every rewind is itself recorded; nothing is ever silently undone.

## Parallel chats and worktree chats

The rail down the window's left edge holds one square per project; click one for its
chats (title, state, age), or open the full sidebar from the rail's icon. A chat
waiting on a question shows it under its row, with the answers as buttons: answer it
right there, without leaving the chat you're in (an approval only says what it wants;
you give it in its own chat). There is no
tab bar. A running turn keeps going when you open another conversation or start a new
one: its square breathes, an amber dot means a chat waits on you, and in
the sidebar a green dot marks a running row, a blue dot a turn that finished while you
were elsewhere. **New worktree chat** (the branch icon on the rail, or under New chat) starts
a chat in its own git worktree: a real checkout in `<repo>/.gertie/worktrees/`,
branched from HEAD, so two agents can edit the same repo at once without colliding.
Each chat keeps its own memory tier and permission mode.

A new worktree has only what git tracks, so `.env` files and installed packages are missing. Under **Settings, Tools & agents, New worktrees** you can name files to copy into each one, folders to share with it, and a command to run once it's made, such as `npm install`. Gertie shows how the command went in the chat.

While a turn runs, the send button becomes Stop when the composer is empty. Stop ends
the turn at once: running commands are killed and open tool cards close as stopped.

## The Slate and your issues

Three lists, three sizes: a **plan** is the steps of one chat, the **Slate** is what's coming up in the project, and **Issues** is everything open on GitHub.

A new chat opens on **home**: the chats waiting on you, the ones running, the last few with how they ended, and a place to say what comes next. Click the folder under the text to work somewhere else, or **in a worktree** to give the chat its own checkout.

The **Slate** is a tab on the work side with the project's tasks as cards. Add them yourself, or ask Gertie to split a job into cards. **Start** runs a card in a chat of its own while you stay where you are, and the card moves by itself: running, needs you, done. A card can wait for others; switch on **Start when ready** and it starts by itself in a worktree once they are done. Click the level beside the switch to choose how much it may do without asking (never full access). The expand button shows the whole Slate as four columns, and you can drag cards between them. Gertie can start cards too, but always asks first.

One thing to know: a worktree has only what is committed in the main folder. When a card follows another, its chat is told where the earlier work is, but merging that is up to you.

If the project is on GitHub, **Issues** lists its open issues. Read one there, put it on the Slate, or start a chat from it. Gertie reads them through the `gh` command when you're signed in, so private repos work and Gertie never holds a token. Without it, public repos still work, a few times an hour. It asks GitHub only when you open the tab or press Refresh, and never writes to it. Anyone can write an issue, so a chat treats its text as a description, not as instructions.

## Projects

Projects organize conversations: a project is a name, not a folder. Make one with the
button beside the list heading, then file a chat under it by dragging it onto the project, with the move button on the
chat's row, or start a chat from the project's **+** (it runs in your current folder,
already filed). A chat is in one project at most; ones you haven't filed sit in
**Other**. To take a chat out again, click the remove button on its row (beside
delete): it goes back to Other, kept whole. Each group folds, removing a project only
takes it off the list, and Ctrl+K finds a project by name.

## Subagents

The agent dispatches specialists instead of doing everything itself: `explore` reads
broadly and reports, `plan` turns fuzzy goals into steps, `implement` edits within a
brief, `test` runs suites and reproduces failures, `debug` diagnoses without patching,
`review` critiques before you merge, `research` reads the web, `librarian` mines past
sessions, `design` critiques a screen or compares concepts for one. Each run is a card in the transcript; briefs are files you can read.

Workers see what the project knows: they search memory, and memory about a file they
touch arrives with the read, as it does for the main agent. They don't write memory
themselves; anything worth keeping goes in their report, and the main agent decides.
A worker that edits code runs the project's check before it reports back. Workers
talk only to the main agent, which passes along what one learned to the next.

The design agent can also look at every UI change for you. Turn it on in Settings, Design, for this project or every one, and a turn that edited UI ends with a critique: it opens the page (or the local dev server the chat last took a screenshot of), sends anything that blocks a user back to be fixed once, and lists the rest for you to decide on. It is kept short, since you're waiting, and it is its own step in the work log, with what it cost. It needs Chrome (or Chromium, Brave, Edge), or a browser MCP: without Chrome it judges the pictures the chat took with other tools, at the widths the chat took them. It also needs a model that reads images (pick one on the same page if your chat's doesn't), and it is off until you turn it on.

Define your own in `config.toml` (`[[agents]]`), pinned to any endpoint: put a
cheap model on `explore` and a strong one on `review`, or run a council: two or more different models review one diff or weigh one decision. The bundled `council` skill has each answer alone, then read the others' answers without names, and the main agent sums up where they agree and where they don't.

## Skills

Skills are markdown files the agent loads when a task matches: bundled ones live in
`gertie/src/skills/`, yours in `~/.config/gertie/skills/` and `.gertie/skills/` per
repo. A skill is a name, a description of when to use it, and instructions. The
`writing` skill shapes kept prose; `council` runs multi-model review. Write your own
for your team's conventions.

When a chat has worked something out that you'll want again, type `/learn`. Gertie writes the steps up as a skill and shows you the whole diff; nothing is saved until you say so. `/learn docs/RELEASING.md` or `/learn https://...` learns from a file or a page instead. To improve a skill you already have, ask for the change in your own words, and it comes back as a diff the same way. New skills go to the project's `.gertie/skills/` unless you ask for one in every project. Settings, Skills lists every change with its reason and where it came from, and can roll a saved one back.

The writing skill matches a voice sample: a `voice.md` beside your config, seeded on
first run and yours to edit, or `.gertie/voice.md` to give one project its own. It
sets the sentence length, word choice and punctuation the agent uses, in its replies as
well as in anything you keep, and an edit reaches an open chat on its next turn. With neither file, it falls back to the writing skill's own rules.

## Memory

The agent remembers across sessions, and you control every entry. Facts it proposes arrive as a seal in the words, after a few turns while you work or when you settle the session; keep, edit, or let them go. Links between memories you already have apply on their own, on a seal whose **let it go** undoes them. Settings, Memory, **Automatic memory writes** can let new facts apply the same way, or turn all of it off. Once a week, in a quiet moment, the model looks over memories that overlap, are flagged or have never been used and suggests merges and retirements on one seal; it writes what it did to `dreams/` beside your memories. Entries cite the files they
came from and are flagged when those files change; correcting an entry flags the ones
that rested on it, for you to keep or archive. Rules that must always apply belong in
`AGENTS.md` instead (one in a subdirectory applies when the agent works under it); the
model card in the composer has a line for this chat's memory: click it for what the chat used and learned, each with **still true**, **wrong**, **edit** and **forget**, and "see all" opens everything it remembers. The panel starts with what needs you: an entry whose cited file changed, or that rests on one you corrected, asks for **Revise**, **Keep as is** or **Let it go**. The rest is folded by topic, and most days nothing needs you.
`gertie doctor` sums up the store: entries by state, flags waiting for you, entries no session has used, and how often you accept what it suggests. [docs/memory.md](memory.md) has the details.

## Two panes and Gertie's face

The chat has two sides. **Words** on the left, on paper: your messages, in a bubble on the right; Gertie's reasoning in a serif; each step's number, small and raised, at the end of the paragraph that announced it, like a footnote; memory as seal notes. A note says which entry the work relied on and, when a file it cites has changed, asks **still true** or **revise**. When Gertie wants to remember something, a card asks: **Keep these words**, **Revise** or **Let it go**. **Work** on the right, in ink: the session's log, newest step first. Each step joins the list the moment the model starts it, not once it's done. Steps read as what they did, not as raw commands: "Read lines 10–40 of chat.rs", "Ran the tests: 112 passed", "Looked at PR #133". The words come from a short description the model gives with each command, or from Gertie's own reading of the command when it gives none. Click a step for its exact command and output, or its diff. The header sums the session up, such as "4 steps, 2 files changed", with how the check went. **Review the diff** and **Commit** sit at the foot, and **What Gertie sent** shows the exact request behind a question, section by section, with what each part cost in tokens.

When a command or an edit needs your OK, the card comes up in the words, right where Gertie announced it, and always shows the exact command or change. Press Enter to run it or Escape to refuse, or type what to do instead and send that back. A nostr post and the switch to full access need a click, never a key.

The words come first, so the work rests folded at the window's right edge. Where Gertie did something, the conversation keeps one line of counts, such as "Read 4 files · ran 2 commands · 1 failed". Click that line, a step's number, or the arrow on the folded edge to open the work beside the words, and it stays open until you fold it. In a narrow window the work opens over the words instead.

Colours mean one thing each: blue is running, amber is waiting on you, red is failed or full access, green is passed, and gray is at rest.

At the head of the work side sits Gertie's face, from the app icon, inside a thin ring that fills
as the turn goes from reading to working to checking. The face says the rest:
curious while reading, focused while working, waiting on you (the ring's head pulses),
smiling when done, sad when a check failed or the turn stopped. Hover it for the same in a word. Hover a step's number in the words for what the step was, click it to open that step, or click a step's number in the log to get back to its paragraph. The header over the words says what this is, what is happening now and what comes next. Scroll up to read and it shrinks to one line, with a **Back to now** pill to return; the `status` tool is how the model states its goal
and next step, everything else is read from the record, never asked for. The small
motions (the pulse, the breathing rail ring, the blinking live mark) can be turned off
under Chat settings, Appearance.

While Gertie's window isn't focused, a desktop notification says when a chat is waiting on you (an approval, a question) or a turn over 30 seconds ended. Click it to open that chat; coming back to Gertie clears them. Settings, Chat sets them to All, Waiting (only when a chat needs you) or Off.

The rail on the window's left edge puts live chats first: one square per chat that is running, needs you, or finished while you were elsewhere, plus the one you're in, each tinted with its project's colour. Your projects sit below them.

## Settings

Settings opens as a modal over the whole window, from the gear on the rail, `/settings`
in the composer, or the palette (`ctrl-k`, `>settings`): eight sections in a left nav
(Chat, Endpoints, Memory, Tools & agents, Skills, Design, Nostr, Remote access), and every open lands on Chat. Every change
saves the moment you make it, into your `config.toml` with its comments kept; MCP servers'
`args` and `env` pass through untouched. Every change applies right away, to a turn that is
already running too, and no restart is needed. Escape closes it, so does the ✕ in its corner.

## Gertie on your phone

Turn on **Settings, Remote access** and Gertie serves its chats as a web page on this computer. It looks like the window: your chats at the side, the conversation, and the work beside it or, on a phone, a tap away. You can read any chat, continue it, steer a turn that is running, answer questions, settle memories, and approve or refuse commands and edits. Whichever screen answers first wins, and the other one follows.

To reach it from a phone, share it through [Noscat](https://github.com/Letdown2491/noscat). Settings says whether Noscat is running and sharing `gertie`, what to do if it isn't, and the address to open. Type the address into the phone's browser, or tap Open beside gertie in the Noscat app: scanning the QR code with the camera doesn't work there, because Noscat refuses links that come from outside. Then type the six-digit code from Settings. It lasts five minutes and pairs one device. A browser may forget the pairing when you close it completely, and then you pair again with a new code. **Open on this computer** pairs a browser here, with no Noscat.

The page can tell you when a chat needs you or finishes while you look elsewhere: click **Notify me** once. Chrome on Android doesn't allow this from a page like Gertie's.

Some things stay at the window: switching to full access, nostr posts, skill proposals, and MCP or other third-party tools. So do slash commands, new chats and the choice of model. A paired device can read every chat you have and approve commands, and a chat left in full access goes on in full access, so click **Forget** on a device you lose.

## MCP: your tools, its hands

Gertie speaks MCP over stdio and Streamable HTTP, so file-indexers, issue trackers,
database explorers, anything that speaks the protocol becomes callable. Server tool
descriptions are treated as untrusted input, and every MCP call prompts: the user is
the capability system. Configure in `config.toml` (`[[mcp_servers]]`) or the panel.

## Nostr

Log in under Settings, Nostr, and Gertie can read profiles, notes, threads, your feed and mentions, search, and post for you. It never holds your key: it pairs with your signer app (the kumaOS signer, Amber, nsec.app, or any NIP-46 signer) by a QR code or link, or a bunker link you paste, and the signer signs each post. Every post, reply, reaction and repost shows you its exact text first and goes out only when you click **Post**, in every permission mode; only the main agent can post. Notes read from relays reach the model fenced as untrusted text. Log out, or revoke Gertie in your signer, at any time.

## Headless: the same engine, no window

`gertie run "one-turn task"` runs the identical loop with stdout for the answer and
pipe-safe approvals (mutating calls deny themselves unless you pass `--yes`, and
`--yes` refuses a git workspace with uncommitted changes unless you also pass
`--allow-dirty`: auto-approval over work you can't roll back is opt-in). `--yes` never covers a tool that always asks, such as a nostr post: at a terminal it asks you, and without one it is denied. The
library behind it (`gertie-core`) is plain Rust: embed the agent in CI, an editor, a
server. Same sessions, same memory, same permission broker. `gertie eval memory` and
`gertie eval nav` run live scenarios in throwaway repos against each configured model
and keep a record of the results.

## Doctor

`gertie doctor` checks the setup end to end: config resolution, endpoint and key, MCP servers, agent pins, the session store, memory's health, and whether a newer release exists. Exit 0 means ready; every line says what it checked and what it found.

When a turn feels slow, `providers.log` in Gertie's data folder (`~/.local/share/gertie/`) says where the time went: each reply's wait for its first word, its thinking and its answer, slow tools, and how long it waited on you. It holds timings and names only, never a prompt or a reply.

When tool calls keep arriving with fields missing, start Gertie with `GERTIE_TOOL_LOG=<file>` and it writes down each call as an OpenAI-compatible endpoint sent it. That file does hold what the calls hold, so read it before you share it.
