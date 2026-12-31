# Memory

Gertie remembers across sessions so you stop re-explaining your project every time
you open a new chat.

## What you'll see

- A **memory** line in the model card (click the model in the composer), with a count of what this chat used and learned.
  Click it for those entries, each with **keep** (it's still true), **edit** and
  **forget**. **See all** at its foot (or "memory" from the palette) opens everything
  Gertie remembers here. It starts with a count and whether anything needs you. Entries that do come first, each with **Revise**, **Keep as is** and **Let it go**; the others stay folded until you open them. Those are grouped by topic, say where they came from and what you've marked, and offer **still true**, **wrong**, **edit** and **forget**. Your marks decide what gets kept.
- A **seal** in the conversation when you settle a session (✓), listing the facts worth
  keeping from it: **Keep these words**, **Revise** (keeps them and opens the panel to change them), or **Let it go**. Either way it never asks about that session again. Short
  sessions and hello-world chats don't produce one.
- The same seal **between turns**: when the chat has been quiet for a little while after a few turns, Gertie looks for facts worth keeping without waiting for ✓. Sending a message stops it. A seal you leave unanswered for a day comes back once, in your next session in the project.
- A seal marked **applied automatically** for the few changes too safe to ask about: by default, links between memories you already have. **Let it go** undoes them. Pick **Adds** under **Automatic memory writes** in Settings, Memory to also save brand-new facts this way, or **Off** to review everything.
- A **seal note** when the work relied on a memory, naming it; when a file it cites has
  changed, the note asks **still true** or **revise**.
- A **weekly cleanup**: once a week, in a quiet moment after a turn, Gertie looks over small groups of memories that overlap, cite the same file, are flagged, or have never been used, and suggests merges, replacements and retirements on one seal. It also suggests corrections you keep making, or that two sessions have relied on, as rules for AGENTS.md, with the line to copy. Only new links between memories apply without asking; everything else waits for your answer. Each cleanup writes a changelog to `dreams/` beside your memories, and since memory is plain markdown tracked by git, a bad cleanup is one `git checkout` away from undone.

That's the whole interaction. Beyond what **Automatic memory writes** allows, nothing changes a memory without your approval. Changes to an existing memory always ask, whatever tier you pick. An automatic add promotes to full trust only after several clean uses and replacements or undos within a week stay low; undos after a week don't count against it.

## The two knobs

Settings has a Memory section: a switch for memory itself, a switch for the weekly cleanup, and **Automatic memory writes** (**Off**, **Links** by default, or **Adds** for new facts too). Like every setting there, they save the moment you change them. `extract_endpoint` (which model makes the proposals) stays in `config.toml`; `auto_apply` is written there too when you change the picker. Documented in `config.example.toml`.

## If something's remembered wrong

Open the memory panel and mark it **wrong**, or **forget** it outright; entries marked
wrong often enough are offered for archiving at the weekly cleanup. Or edit the files directly, they're plain markdown at
`.gertie/memory/` (facts about this repo, committable) and
`~/.local/share/gertie/memory/` (facts about you, all projects). Every entry traces
back to the session that produced it, so a wrong memory shows its receipt.

## Rules are not memory

Things that must always apply belong in `AGENTS.md` files (`~/.config/gertie/` for
your rules, the repo root for project rules), not memory. Gertie reads those every
turn. An `AGENTS.md` in a subdirectory (`docs/AGENTS.md`, `migrations/AGENTS.md`)
holds rules for that part of the tree: it is loaded the first time a tool reads or
edits a file under it, and shows up in that tool's result in the transcript. Each file
is capped at 2048 characters. Memory is recall it consults when relevant. Keep keys
and credentials in config or env, never in either.

## Under the hood, briefly

Memory is markdown files, one line per fact, each carrying its source session and a
date. A capped index (600 tokens) is shown to the model every request, frozen per
session so prompt caching works; everything else the model fetches on demand with a
search tool. Proposals come from one model call over the conversation, at session end and, a few times in a long session, between turns; ones you turned down in the last month aren't suggested again. The weekly cleanup picks small groups of entries in Rust (alike, sharing a file, flagged, never used) and asks the model about each group on its own; every suggestion is checked against its group, so it can only merge, retire or link entries it was shown. Nothing is ever deleted; superseded entries gain a marker and stay in the file for history.

An entry is one line, with its markers in brackets at the end:

```
- [p12] helpful=2 harmful=0 the pool is sized for postgres [links: builds_on p7] [evidence: src/pool.rs@3f2a1c9e0b12] [source: 388; added: 2026-07-11] [superseded by: p31; valid until: 2026-11-20]
```

- `[links: ...]` connects an entry to others: `relates_to`, `solves`, `causes`,
  `builds_on` or `replaces`, then the other entry's id.
- `[evidence: ...]` lists the files that supported the entry when it was written,
  each with its content hash (git's blob id, shortened). Only files the session
  actually read or wrote can be cited.
- `[superseded by: p31; valid until: ...]` says what replaced an entry and when. An
  entry retired with nothing to replace it says only `[valid until: ...]`.

## Memory from a cloned repo

A repo can ship its own `.gertie/memory`, so Gertie treats those files as untrusted text. The files an entry cites are read only when they resolve inside the workspace and are ordinary files of reasonable size: an entry citing `~/.ssh/id_rsa`, `/etc/passwd` or `/dev/zero` is treated as citing a missing file, never read. Review a cloned repo's memory the way you'd review its `AGENTS.md`.

## Where an entry came from

Every entry the model sees says how it got there, so it can weigh it: `[from: correction]` is your own rule, from a denial where you said why; `[from: verified]` is a check Gertie saw pass; `[from: extracted]` came from an earlier session's proposals; `[from: web, verify]` came from a session that read web content, and the model is told to check it against the code before acting on it. Unmarked entries were saved directly. The memory panel says the same in words.

Proposals have to show their source. Each fact the model proposes must quote a few words from the session that support it, and a proposal whose quote isn't in the session is dropped before you see it (the notice says how many). `gertie doctor` shows how many of each model's recent proposals you approved. It also prints a memory health summary: entries by state, flags waiting for you, how many current entries no session has used yet, and acceptance by kind of proposal. Two more lines say when the project last had its weekly cleanup, when the next is due, and what it would look at, or why it would find nothing. Gertie keeps a log of which entries each session was given, so retiring an entry tells you which earlier sessions used it.

## Checks that passed

When a turn's edits pass the project's check, Gertie offers to remember the procedure: "after edits to src/parser/, `cargo test parser` and the project check `cargo check` passed", built from what it saw run, not from the model's words. It arrives on the review card like any proposal, and one you deny is never offered again. The next time the same procedure passes, the entry gets a vote instead of a duplicate.

## Projects inside the folder

Open Gertie in a folder of projects (`~/projects`, each with its own `.gertie/memory`) and memory follows the files. When the agent reads or edits a file in one of those projects, that project's entries about the file arrive with the result, labelled with the project's name. A new entry whose evidence all lies in one project is saved to that project's memory, and the review card shows where it will go before you approve it. Anything else stays in the folder's own memory, and facts about you stay in the global tier.

Because these live in the file, they travel with the repo and survive a rebuilt
database. The memory panel shows what replaced an entry and what each entry links to, in the
other entries' own words; replaced and forgotten entries fold into a section at its end. Edit them by hand like anything else in the file.

## When the agent touches a file

Memory doesn't wait for the model to look it up. When a tool reads or edits a file
that a memory entry cites, the strongest few entries about that file arrive with the
tool's result, so you see in the transcript what the agent was given and where. If
what it is about to do contradicts one, it names the entry and asks you first. Each
file's entries arrive once per session (again after a compaction drops them).

## Subagents and memory

Workers (`explore`, `implement`, `debug` and the rest) read memory the same way: every
built-in type can `search_memory`, and recall on touch works for the files a worker
reads or edits. Writing stays with the main agent: workers never get `remember` or
the `memory` tool, even when a custom agent's allowlist names them. A worker puts
what it thinks is worth keeping in its report, and the main agent decides whether to
save it, so every write still happens where you can see it.

## When the agent saves a fact

The agent saves facts with a `remember` tool: one fact per call, and a changed fact
is superseded (the old entry retired, a new one replacing it) instead of rewritten.
Gertie writes the entry's line itself, so any model produces valid entries. If you
deny an action and say why ("no, we use tabs here"), that correction becomes a
memory proposal at session end, even in a short session, labeled as a correction on
the seal.

## When the code moves out from under a memory

If a file an entry cites has changed since the entry was written, or is gone, the
entry is marked **evidence changed**: in the memory panel, in the index the model
sees, and in its search results, where the model is told to re-check before relying
on it. The entry keeps its place and its marks, listed under **Needs a look** in the panel; you
decide whether it still holds (mark it still true, edit, or forget it). Put the file back and
the mark goes away.

A change that clearly missed the entry clears the mark on its own. When an entry names code, in backticks or as an identifier like `POOL_SIZE` or `read_cited`, and none of the changed lines mention it, Gertie records the file's new state in a quiet moment after a turn, so the mark is left on entries whose subject actually moved. An entry written in plain words has nothing to match, so its mark stays until you or the weekly cleanup look at it; keeping it there records the file's new state too. `gertie doctor` says how many marks the next quiet moment will clear.

## When a memory is corrected

Superseding an entry also flags the entries that rested on it: ones linked to it with
`builds_on` or `solves`, and ones from the same session. They gain `[recheck: p12]`
and show under **Needs a look** in the memory panel, saying what was corrected, with two
buttons: **still holds** (the flag goes) and **forget it** (it doesn't). For anything else, edit the line.
Nothing changes on its own, and the model sees the flag too. The walk goes one step
back only: correcting a flagged entry flags its own dependents, not the whole chain.
