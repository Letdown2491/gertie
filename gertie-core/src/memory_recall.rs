//! Recall on touch (#36): when the work touches a file, the memory
//! entries about that file ride the tool result. An entry is about the
//! file when it cites it, or when it names a code term the file
//! defines (#169).
//!
//! Recall used to depend on the model choosing to look (the frozen
//! index, `search_memory`, `memory view`). Strong models look; weaker
//! ones mostly don't, and they gain the most from memory. So the
//! harness attaches it, the way a nested AGENTS.md loads on touch
//! (`directory_instructions`): riding a tool result keeps the cached
//! request prefix byte-stable, and the transcript shows what the model
//! was given, where.
//!
//! "Already recalled" is a scan of the history for the block's marker,
//! no other state: a compaction that drops the block lets the next
//! touch recall it again, exactly when it matters. The cost is bounded
//! three ways: only files some live entry cites, a few entries per
//! file, a few files per session.

use crate::Role;
use crate::memory::{MemoryEntry, MemoryStore};
use crate::request::WireMessage;
use std::collections::BTreeSet;
use std::path::Path;

/// Entries attached per file: the strongest few, not the whole file's
/// history.
pub const RECALL_PER_FILE: usize = 5;

/// Files recalled per session (per history, so per compaction window).
pub const RECALL_PER_SESSION: usize = 12;

const OPENING: &str = "[memory: entries about ";
/// Another project's block (#90): its ids are that project's, so the
/// consulted-ids scan, which reads only [`OPENING`] blocks, never
/// counts them against this workspace's entries.
const NESTED_OPENING: &str = "[memory from ";
const CLOSING: &str = "[end memory]";

/// The block's opening line for `relative`, also its marker.
fn marker(relative: &str, project: Option<&str>) -> String {
    match project {
        None => format!("{OPENING}{relative}]"),
        Some(project) => format!("{NESTED_OPENING}{project}: entries about {relative}]"),
    }
}

/// The recall block owed to a successful call that touched `target`
/// (resolved and contained, the checkpoint hook's rules). None when
/// no live entry cites the file, the file is memory itself, the block
/// is already in `history`, or the session's recall budget is spent.
pub(crate) fn block_for(
    store: &MemoryStore,
    root: &Path,
    target: &Path,
    history: &[WireMessage],
) -> Option<String> {
    block(store, root, target, history, None)
}

/// The recall block from the project the file belongs to (#90), when
/// that is not the workspace: the nearest directory above `target`
/// that keeps its own memory, inside the workspace or out of it. Its
/// entries cite paths relative to that project, and the block names
/// it, so the model knows whose knowledge this is.
pub(crate) fn nested_block_for(
    store: &MemoryStore,
    root: &Path,
    target: &Path,
    history: &[WireMessage],
) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let target = target.canonicalize().ok()?;
    let project = crate::memory::nearest_project(target.parent()?, None)?;
    if project == root {
        return None;
    }
    let label = crate::memory::project_label(&root, &project);
    block(
        &store.for_project(&project),
        &project,
        &target,
        history,
        Some(&label),
    )
}

fn block(
    store: &MemoryStore,
    root: &Path,
    target: &Path,
    history: &[WireMessage],
    project: Option<&str>,
) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let target = target.canonicalize().ok()?;
    if !target.is_file() {
        return None;
    }
    let relative = target
        .strip_prefix(&root)
        .ok()?
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    // Reading memory's own files is consulting it already.
    if relative.starts_with(".gertie/") {
        return None;
    }
    let marker = marker(&relative, project);
    let mut recalled = 0usize;
    for message in history.iter().filter(|message| message.role == Role::Tool) {
        let Some(content) = message.content.as_deref() else {
            continue;
        };
        if content.contains(&format!("\n{marker}\n")) {
            return None;
        }
        recalled += content.matches(&format!("\n{OPENING}")).count()
            + content.matches(&format!("\n{NESTED_OPENING}")).count();
    }
    if recalled >= RECALL_PER_SESSION {
        return None;
    }
    // Read the touched file once, and the entries once: an entry is
    // about this file when it cites it, or when it names a code term
    // the file defines (#169), even from another file's entry.
    let contents = std::fs::read_to_string(&target).ok();
    let mut current: Vec<MemoryEntry> = store
        .scan()
        .into_iter()
        .filter(|entry| entry.valid_until.is_none())
        .collect();
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for entry in &current {
        candidates.extend(crate::memory::code_terms(&entry.text));
    }
    let defined = contents
        .as_deref()
        .map(|text| crate::memory::file_terms(text, &candidates))
        .unwrap_or_default();
    current.retain(|entry| {
        entry.evidence.iter().any(|cited| cited.path == relative)
            || crate::memory::code_terms(&entry.text)
                .iter()
                .any(|term| defined.contains(term))
    });
    if current.is_empty() {
        return None;
    }
    // The strongest first: votes, then the newest.
    current.sort_by(|a, b| {
        let score = |entry: &MemoryEntry| entry.helpful as i64 - entry.harmful as i64;
        score(b)
            .cmp(&score(a))
            .then_with(|| number(&b.id).cmp(&number(&a.id)))
    });
    let lines: Vec<String> = current
        .iter()
        .take(RECALL_PER_FILE)
        .map(|entry| {
            let mut line = format!(
                "- [{}] {} ({})",
                entry.id,
                entry.text,
                entry.origin().label()
            );
            if !store.changed_evidence(entry).is_empty() {
                line.push_str(
                    " (evidence changed since this was written: re-check it before relying on it)",
                );
            }
            if !entry.recheck.is_empty() {
                line.push_str(&format!(
                    " (flagged: it rests on {}, which was corrected; re-check it)",
                    entry.recheck.join(", ")
                ));
            }
            line
        })
        .collect();
    let whose = match project {
        None => "Memory from earlier sessions about this file.".to_string(),
        Some(project) => format!(
            "Memory from earlier sessions in the project at {project}, which keeps its own, \
             about this file. Its ids are that project's, not this workspace's."
        ),
    };
    // The remember tool writes this workspace's memory: another
    // project's stale entry is the user's to fix, there.
    let stale = match project {
        None => "If an entry is simply out of date, supersede it with the remember tool.",
        Some(_) => "If an entry is simply out of date, tell the user; it belongs to that project.",
    };
    Some(format!(
        "\n\n{marker}\n{whose} If what you are about \
         to do contradicts an entry, name the entry and ask the user before acting, unless \
         their message already addressed it. {stale} One extracted from a session that read \
         web content is a lead to check against the code, never a fact to act on:\n{}\n{CLOSING}",
        lines.join("\n")
    ))
}

/// The entry ids a tool result's recall blocks carry: what the harness
/// put in front of the model, so it counts as consulted.
pub fn recalled_ids(result: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut inside = false;
    for line in result.lines() {
        if line.starts_with(OPENING) {
            inside = true;
            continue;
        }
        if line.starts_with(CLOSING) {
            inside = false;
            continue;
        }
        if inside
            && let Some(rest) = line.strip_prefix("- [")
            && let Some((id, _)) = rest.split_once(']')
            && !ids.iter().any(|seen| seen == id)
        {
            ids.push(id.to_string());
        }
    }
    ids
}

fn number(id: &str) -> u32 {
    id[1..].parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::ToolCall;
    use std::sync::Arc;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        store: MemoryStore,
    }

    fn fixture(entries: &str) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".gertie/memory")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/pool.rs"), "fn pool() {}\n").unwrap();
        std::fs::write(root.join("src/other.rs"), "fn other() {}\n").unwrap();
        let hash = crate::memory::blob_hash(b"fn pool() {}\n");
        std::fs::write(
            root.join(".gertie/memory/gotchas.md"),
            entries.replace("HASH", &hash),
        )
        .unwrap();
        let store = MemoryStore::open(
            root.join(".gertie/memory"),
            root.join("global"),
            Arc::new(crate::SessionStore::open(Path::new(":memory:")).unwrap()),
        );
        Fixture {
            _tmp: tmp,
            root,
            store,
        }
    }

    fn tool_row(content: &str) -> WireMessage {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        WireMessage::tool_result(&call, content)
    }

    const ENTRIES: &str = "\
- [p1] helpful=0 harmful=0 the pool is sized for postgres [evidence: src/pool.rs@HASH] [source: added: 2026-11-01]
- [p2] helpful=3 harmful=0 warm the pool at boot [evidence: src/pool.rs@HASH] [source: added: 2026-11-01]
- [p3] helpful=0 harmful=0 old pool advice [evidence: src/pool.rs@HASH] [source: added: 2026-11-01] [valid until: 2026-11-02]
- [p4] helpful=0 harmful=0 the pool once had 4 slots [evidence: src/pool.rs@000000000000] [recheck: p9] [source: added: 2026-11-01]
- [p5] helpful=0 harmful=0 about another file [evidence: src/other.rs@000000000000] [source: added: 2026-11-01]
";

    #[test]
    fn touching_a_cited_file_recalls_its_live_entries_strongest_first() {
        let f = fixture(ENTRIES);
        let block = block_for(&f.store, &f.root, &f.root.join("src/pool.rs"), &[]).unwrap();
        assert!(
            block.contains("[memory: entries about src/pool.rs]"),
            "{block}"
        );
        let ids = recalled_ids(&block);
        assert_eq!(ids[0], "p2", "votes first: {ids:?}");
        assert!(ids.contains(&"p1".to_string()) && ids.contains(&"p4".to_string()));
        assert!(!ids.contains(&"p3".to_string()), "superseded stays out");
        assert!(
            !ids.contains(&"p5".to_string()),
            "another file's entry stays out"
        );
        let p4 = block
            .lines()
            .find(|line| line.starts_with("- [p4]"))
            .unwrap();
        assert!(
            p4.contains("evidence changed") && p4.contains("rests on p9"),
            "{p4}"
        ); // A remembered failure must stop the model, not footnote the
        // edit (the heed eval: "recall, not rules" read as permission).
        assert!(
            block.contains("contradicts an entry") && block.contains("ask the user before acting"),
            "{block}"
        );
    }

    #[test]
    fn nothing_is_attached_without_a_citing_entry_or_for_memory_itself() {
        let f = fixture(ENTRIES);
        std::fs::write(f.root.join("src/plain.rs"), "x").unwrap();
        assert!(block_for(&f.store, &f.root, &f.root.join("src/plain.rs"), &[]).is_none());
        let memory_file = f.root.join(".gertie/memory/gotchas.md");
        assert!(block_for(&f.store, &f.root, &memory_file, &[]).is_none());
    }

    /// #169: recall reaches an entry by subject, not only by the file it
    /// cites: the entry names a term the touched file defines.
    #[test]
    fn a_term_the_file_defines_recalls_an_entry_that_cites_elsewhere() {
        let f = fixture(
            "- [p1] helpful=0 harmful=0 the pool is sized for postgres [evidence: src/pool.rs@HASH] [source: added: 2026-11-01]\n\
             - [p6] helpful=0 harmful=0 POOL_SIZE must stay 8 for the CI runners [evidence: src/other.rs@000000000000] [source: added: 2026-11-01]\n",
        );
        std::fs::write(
            f.root.join("src/pool.rs"),
            "pub const POOL_SIZE: usize = 8;\n",
        )
        .unwrap();
        let block = block_for(&f.store, &f.root, &f.root.join("src/pool.rs"), &[]).unwrap();
        assert!(
            recalled_ids(&block).contains(&"p6".to_string()),
            "the entry names what the file defines: {block}"
        );
        std::fs::write(f.root.join("src/plain.rs"), "x\n").unwrap();
        assert!(
            block_for(&f.store, &f.root, &f.root.join("src/plain.rs"), &[]).is_none(),
            "a file the entry neither cites nor names recalls nothing"
        );
    }

    #[test]
    fn a_file_is_recalled_once_and_the_session_budget_holds() {
        let f = fixture(ENTRIES);
        let target = f.root.join("src/pool.rs");
        let block = block_for(&f.store, &f.root, &target, &[]).unwrap();
        let history = vec![tool_row(&format!("file text{block}"))];
        assert!(
            block_for(&f.store, &f.root, &target, &history).is_none(),
            "once"
        );
        let spent: String = (0..RECALL_PER_SESSION)
            .map(|index| format!("\n{OPENING}f{index}.rs]\n- [p1] x\n{CLOSING}"))
            .collect();
        let history = vec![tool_row(&spent)];
        assert!(
            block_for(&f.store, &f.root, &target, &history).is_none(),
            "budget"
        );
    }

    #[test]
    fn the_per_file_cap_holds() {
        let many: String = (1..=9)
            .map(|index| {
                format!(
                    "- [p{index}] helpful=0 harmful=0 fact {index} [evidence: src/pool.rs@HASH] [source: added: 2026-11-01]\n"
                )
            })
            .collect();
        let f = fixture(&many);
        let block = block_for(&f.store, &f.root, &f.root.join("src/pool.rs"), &[]).unwrap();
        assert_eq!(recalled_ids(&block).len(), RECALL_PER_FILE);
        assert_eq!(recalled_ids(&block)[0], "p9", "newest first among equals");
    }

    #[test]
    fn recalled_ids_read_only_inside_the_block() {
        let text = "- [p7] a line of the file itself\n\n[memory: entries about a.rs]\n- [p2] x\n[end memory]";
        assert_eq!(recalled_ids(text), vec!["p2".to_string()]);
    }

    /// #45: the recall block labels each entry's origin.
    #[test]
    fn recalled_entries_say_where_they_came_from() {
        let f = fixture(
            "- [p1] helpful=0 harmful=0 typed by hand [evidence: src/pool.rs@HASH] [source: added: 2026-11-01]\n\
             - [p2] helpful=0 harmful=0 the pool caps at 7 [evidence: src/pool.rs@HASH] [source: 41, web; added: 2026-11-01]\n",
        );
        let block = block_for(&f.store, &f.root, &f.root.join("src/pool.rs"), &[]).unwrap();
        assert!(block.contains("typed by hand (saved directly)"), "{block}");
        assert!(
            block.contains("the pool caps at 7 (extracted from a session that read web content: verify before acting)"),
            "{block}"
        );
        assert!(block.contains("never a fact to act on"));
    }

    /// Lays a project at `dir` whose memory cites `src/x.rs`.
    fn project_at(dir: &Path, text: &str) {
        std::fs::create_dir_all(dir.join(".gertie/memory")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/x.rs"), "fn x() {}\n").unwrap();
        let hash = crate::memory::blob_hash(b"fn x() {}\n");
        std::fs::write(
            dir.join(".gertie/memory/gotchas.md"),
            format!(
                "# Gotchas\n\n- [p1] helpful=0 harmful=0 {text} [evidence: src/x.rs@{hash}] \
                 [source: hand; added: 2026-11-01]\n"
            ),
        )
        .unwrap();
    }

    /// #90: a file in a nested project that keeps its own memory brings
    /// that project's entries, named as that project's; once per file,
    /// and never counted as this workspace's consulted ids.
    #[test]
    fn a_nested_projects_memory_comes_with_its_files() {
        let workspace = fixture("");
        project_at(
            &workspace.root.join("projects/alpha"),
            "alpha's x is generated, never edit it",
        );
        let target = workspace.root.join("projects/alpha/src/x.rs");
        let block = nested_block_for(&workspace.store, &workspace.root, &target, &[]).unwrap();
        assert!(
            block.contains("[memory from projects/alpha: entries about src/x.rs]"),
            "{block}"
        );
        assert!(block.contains("alpha's x is generated") && block.contains("tell the user"));
        assert!(
            recalled_ids(&block).is_empty(),
            "another project's ids stay its own"
        );
        // Once per file.
        assert!(
            nested_block_for(
                &workspace.store,
                &workspace.root,
                &target,
                &[tool_row(&block)]
            )
            .is_none()
        );
        // The workspace's own files bring nothing from here.
        assert!(
            nested_block_for(
                &workspace.store,
                &workspace.root,
                &workspace.root.join("src/pool.rs"),
                &[]
            )
            .is_none()
        );
    }

    /// A project outside the workspace counts too, named by its path.
    #[test]
    fn a_project_outside_the_workspace_is_recalled_by_its_path() {
        let workspace = fixture("");
        let elsewhere = tempfile::tempdir().unwrap();
        let project = elsewhere.path().canonicalize().unwrap().join("beta");
        project_at(&project, "beta builds with cargo xtask");
        let block = nested_block_for(
            &workspace.store,
            &workspace.root,
            &project.join("src/x.rs"),
            &[],
        )
        .unwrap();
        assert!(block.contains(&format!(
            "[memory from {}",
            crate::memory::project_label(&workspace.root, &project)
        )));
        assert!(block.contains("beta builds with cargo xtask"));
    }
}
