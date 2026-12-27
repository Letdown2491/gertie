# Releasing

How a Gertie release is cut. Five steps, in order. The invariant: every release
lands the same four files in one commit, and the tag that follows is what CI
builds and publishes.

The host has no Rust toolchain, so build, test and clippy go through the
container: `./scripts/build.sh <subcommand>` (see the header of that script).

## 1. The audit

A read-through of everything since the last tag, focused on what is new and
risky. Fix what it turns up during the audit, not after.

Write the findings to `docs/HARDENING.md` as a new section:

```
## Code audit for X.Y.Z (YYYY-MM-DD)
```

Lead with a sentence naming what the release changed and what the audit looked
at, then the findings as bullets. Bold the ones a user would care about. Close
with what was checked and left alone, the known limits, and the `cargo audit`
result. See the 2.7.0 section for the shape.

Commit the audit on its own, before the version bump:

```
audit: fixes from the read-through for X.Y.Z
```

## 2. The release commit

Before the bump, the tree has to be green:

```
./scripts/build.sh test
./scripts/build.sh clippy
./scripts/build.sh fmt --all --check
```

Then one commit, always these four files:

- `Cargo.toml`: the `version` under `[workspace.package]`.
- `Cargo.lock`: refreshed by the next build or check, never edited by hand.
- `assets/io.github.Letdown2491.gertie.metainfo.xml`: a new `<release
  version="X.Y.Z" date="YYYY-MM-DD">` with four to six user-facing paragraphs,
  in the voice of the entries already there.
- `README.md`: the `**X.Y.Z**` status line, new version leading, older ones
  trailing.

The message is one line and one sentence:

```
release: X.Y.Z

Version X.Y.Z, a metainfo release entry dated YYYY-MM-DD, and the README's
status: <what shipped, in a clause>.
```

## 3. Merge to main

The release commit lands on main. Straight there is fine, or through a
`release/X.Y.Z` branch and a pull request as some releases did. Main is the
trunk before the tag, so nothing untested rides along.

## 4. Tag and push

An annotated tag, not a lightweight one. CI derives the version from it:

```
git tag -a vX.Y.Z -m "Gertie X.Y.Z"
git push origin main
git push origin vX.Y.Z
```

If the push is rejected because release CI landed a commit while you were
working, fetch and rebase onto `origin/main`, then push again.

## 5. What CI does

`.github/workflows/release.yml` triggers on `v*`. One run builds the Linux
binary, the deb, the rpm, and the flatpak bundles for x86_64 and aarch64, and
attaches them to the GitHub release with a `SHA256SUMS` file. It generates the
release notes, and signs the flatpak listing to Orchard when `ORCHARD_NSEC` is
set. Watch the run; a release is a claim, not a side effect.

## After CI is green

Two things, neither in the repo:

- Close the release's milestone on GitHub, and move anything still open to the
  next one. A milestone that stays open after its release stops being a
  roadmap.
- Write the announcement. The rules are in `.gertie/voice.md`: about 100 words,
  the reference is the 2.4.0 note, and it closes on "Local Linux app, no
  account, no telemetry." with the link.

The site under `.gertie/site-mockup/` is not deployed anywhere yet, so there is
no site step. Add one here when it goes live, naming the target and the exact
upload. Note that `.gertie/` is gitignored, so that material is not in the repo
and a reader of this file cannot see it.
