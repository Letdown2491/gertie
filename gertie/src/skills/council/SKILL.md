---
name: council
description: Trigger this when the user says "council" or asks for a panel of independent reviews or opinions.
---

# Council

A council is independent seats answering the same brief, then reading each other, then one chairman synthesizing. Before summoning: address outstanding review comments and known issues, and run the relevant checks. Council reviews the updated state of a change, never a known-broken one. If the user wants to discard the implementation and explore new ideas, skip fixes to code being replaced.

## When not to convene

Most changes do not need a council. Pick the lightest rung that answers the question.

- One opinion: dispatch `agent_review` (the built-in review worker) or a single `agent_council_*` seat. Use this for a normal change you want a second read on.
- The full council: a decision with real trade-offs, or a change touching security, auth, data loss, or concurrency. This is the expensive rung; 60 to 120 seconds is normal.
- The trigger stays with the user. Convene when the user says "council" or asks for a panel; do not escalate to a council off a conversation cue of your own.

## Examples

What a user types to summon a council, by intent. The trigger is the word "council" or "panel"; these are shapes, not the only phrasings.

Review a change. The seats read `git diff <base>`, so name a base and any paths to skip:

- "Council this before I merge: the permission broker rewrite. Reviewers only."
- "Panel on the diff from main, just the sandbox changes."

Decide. Give the question, the options, and what is fixed:

- "Council the call: SQLite or flat files for the token ledger. Constraint is no new deps."
- "Panel this: should the design lens ride in-loop, or be a dispatched worker?"

One opinion, the light rung, not a council:

- "Just get a second read on this change."
- "Have one seat sanity-check the migration plan."

Steer one seat without a new round:

- "Tell the flash seat my data never exceeds 100GB, see if it still recommends partitioning."

After fixes, a new round over changed code:

- "I've addressed the blockers, council again."

## Seats

The seats are configured in `[[agents]]` in config.toml: custom agent types named `council-*`, each pinned to its own `endpoint` (its own provider or wire). They appear in the tool list as `agent_council_*`. Write one brief file per member and dispatch every seat in the same turn; they run one after another, and that is fine. Give each seat the same brief.

Two seats is the floor. If fewer than two `agent_council_*` tools exist, or a seat failed to load (a startup warning said its endpoint is not configured), say so and stop. Never substitute another model or your own judgment for a missing seat; a council of substitutes is just you, twice. Two independent opinions is the least that makes peer review mean anything; three is better, not required.

## The brief

One brief per round, self-contained. Two templates, one core.

Review brief:

```
Review only. Do not edit, commit, push, or comment on PRs.
Repo: <abs path>  Base: <sha>
Intent: <one sentence>  Out of scope: <paths>
See: git diff <base> [-- <paths>]
Read the surrounding code. Find bugs, broken callers, and mismatch with
intent. Skip style unless it hides a bug.
Severity: blocker = the intended case is wrong; should = a real bug
callers will hit; nit = the rest.
Reply:
SCORE: n/10
VERDICT: APPROVE or CHANGES
<id> [blocker|should|nit] <file>:<line> <claim>. Fix: <suggestion>
```

Decision brief:

```
Decide only. Do not edit, commit, or run anything that changes state.
Question: <the decision, one sentence>
Options: <each option, named>
Constraints: <what is fixed: time, budget, compatibility, team>
What would change the answer: <the fact that would flip your call>
Reply:
RECOMMEND: <one option>
REASON: <why, in a few lines>
ASSUMPTIONS: <what you took as given>
DISSENT: <the strongest case against your own recommendation>
```

## Deliberation

Stage 1 is every seat's own report, dispatched together, no seat seeing another's. Stage 2 is peer review: once all Stage 1 reports land, send each seat the others' reports with the seat and model names stripped, and ask it to rank them on correctness, completeness, and feasibility, and to name where its own Stage 1 answer was wrong. Anonymize, so no seat knows which model wrote which report. Stage 3 is the chairman, below. This second stage is what makes it a council rather than N reviews that never meet.

## Rounds

Count each full pass as one round; a fresh review after fixes starts a new round. Default budget: 3 rounds. Extend to 5 only for security, auth, data loss, or concurrency issues with evidence, or when the user asks. Later rounds check only changed code and open findings; stop early if a round returns only nits.

Check each finding yourself before acting:

- Agree: make the smallest fix, prefer deleting or narrowing over new locks, caches, helpers, or options. One focused test that fails without the fix, if the intent needs it.
- Disagree: say why, with evidence (file:line, test, output).
- Nit or out of scope: decline in one line; list as follow-up.

Do not agree just to end the loop. Do not let repeated rounds become scope creep; it is your job to keep scope limited. Budget end is not approval.

A nudge revises one seat without a new round. When the user challenges a seat's assumption ("your data will never exceed 100GB"), re-dispatch that one seat with the correction appended to its brief, and ask it to say what changed and what stayed. Do not re-run the other seats; a nudge is aimed, not a fresh council.

## The chairman

The chairman is you, and you cast no Stage 1 opinion: a synthesizer with a stake in what it ranks is the bias a council exists to remove. Do the digest first, then the recommendation.

- Digest: where the seats agree, where they diverge, and who dissented, quoting each. This part is checkable against the raw reports, so make it faithful before you judge.
- Recommendation: your call, with a confidence of high, medium, or low. When the seats split, say so and give each side's confidence; do not paper a real disagreement over as consensus.

## Audit

For a decision with real cost, or any split the digest cannot settle, dispatch one more read-only pass over the raw reports and your digest: dropped dissent, overstated consensus, or a misquoted seat. This is a fidelity check, not a second opinion; it answers whether the digest matches the reports, never which call is right.

## Reporting

Summarize agreements, disagreements, and recommended next steps, carrying each seat's scores forward:

| Seat | Round 1 | Round 2 |
| --- | --- | --- |
| council-anthropic | 7/10 | 9/10 |

If a seat gave no score, write `no score`; do not invent one.

The verdict is a decision worth keeping. When the council settles something durable, propose a memory entry from the synthesis (the user keeps, edits, or lets it go as usual), and on a later council point at that entry so the seats argue from what was already decided. When the council is satisfied, make the changes and report: rounds, findings fixed and declined with reasons, and what changed.
