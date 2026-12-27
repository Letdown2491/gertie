# Workspace instructions

- No em dashes anywhere: not in prose, not in lists, not in commit messages. Use a
  period, comma, colon, or parentheses instead. Substantive exceptions: em dashes
  inside quotations, code, and ranges (4–6) are punctuation, not prose, and stay.
- Cite symbols, not line numbers. Name the function, type or constant and the file
  it lives in (`SnapshotStore::prune` in `gertie-core/src/snapshot.rs`), never
  `snapshot.rs:479`. Line numbers rot the moment a file changes; a symbol survives a
  refactor. This covers issues, docs, memory entries and commit messages. A dated
  audit record (docs/HARDENING.md) may keep a line number, where it means "as of
  that audit".
