//! User voice rules (`~/.config/gertie/voice.md` and the workspace's
//! `.gertie/voice.md`) carried directly in the system prompt (#187), so a
//! model obeys them in chat from the first reply without loading a skill.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const START_MARKER: &str = "<!-- voice-rules:start -->";
pub const END_MARKER: &str = "<!-- voice-rules:end -->";
pub const VOICE_MAX_CHARS: usize = 4_000;

pub const USER_HEADING: &str =
    "## Voice rules from the user (override the defaults above and the writing skill's defaults)";
pub const PROJECT_HEADING: &str =
    "### Project voice (.gertie/voice.md, overrides the user file above where they differ)";

/// Default directory of `config.toml` for a given explicit `--config` path.
pub fn config_dir_for(config_path: Option<&Path>) -> Option<PathBuf> {
    config_path
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| {
            crate::config::Config::path().and_then(|path| path.parent().map(Path::to_path_buf))
        })
}

fn read_capped(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(VOICE_MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}\n\n(voice.md truncated)"))
    } else {
        Some(head.to_string())
    }
}

/// The marked block for a user `voice.md` path and workspace root, or None
/// when neither file holds non-whitespace text.
pub fn voice_block(config_dir: Option<&Path>, workspace_root: &Path) -> Option<String> {
    voice_block_from_texts(
        config_dir.and_then(|dir| read_capped(&dir.join("voice.md"))),
        read_capped(&workspace_root.join(".gertie/voice.md")),
    )
}

fn voice_block_from_texts(user: Option<String>, project: Option<String>) -> Option<String> {
    if user.is_none() && project.is_none() {
        return None;
    }
    let mut body = String::from(USER_HEADING);
    body.push_str("\n\n");
    match user {
        Some(text) => body.push_str(&text),
        None => body.push_str("(no user voice.md)"),
    }
    if let Some(project) = project {
        body.push_str("\n\n");
        body.push_str(PROJECT_HEADING);
        body.push_str("\n\n");
        body.push_str(&project);
    }
    Some(format!("{START_MARKER}\n{body}\n{END_MARKER}"))
}

/// Replaces the marked voice block in `system_prompt`, or inserts it right
/// after the built-in `## Voice` section when absent. Idempotent: removing
/// voice rules removes the block and restores the base prompt.
pub fn replace_voice_block(system_prompt: &str, block: Option<&str>) -> String {
    if let (Some(start), Some(end_rel)) = (
        system_prompt.find(START_MARKER),
        system_prompt.find(END_MARKER),
    ) {
        let end = end_rel + END_MARKER.len();
        if start <= end_rel {
            let before = system_prompt[..start].trim_end_matches('\n');
            let after = system_prompt[end..].trim_start_matches('\n');
            let mut out = String::new();
            match block {
                Some(block) => {
                    out.push_str(before);
                    out.push_str("\n\n");
                    out.push_str(block);
                    if !after.is_empty() {
                        out.push_str("\n\n");
                        out.push_str(after);
                    }
                }
                None => {
                    out.push_str(before);
                    if !after.is_empty() {
                        out.push_str("\n\n");
                        out.push_str(after);
                    }
                }
            }
            return out;
        }
    }
    let Some(block) = block else {
        return system_prompt.to_string();
    };
    // Insert right after the built-in `## Voice` paragraph, before ROUNDS_SECTION.
    let anchor = gertie_core::ROUNDS_SECTION;
    if let Some(pos) = system_prompt.find(anchor) {
        let head = system_prompt[..pos].trim_end_matches('\n');
        let tail = &system_prompt[pos..];
        format!("{head}\n\n{block}\n\n{tail}")
    } else {
        format!("{}\n\n{block}", system_prompt.trim_end_matches('\n'))
    }
}

#[derive(Default)]
pub struct VoiceCache {
    user_meta: Option<(SystemTime, u64)>,
    project_meta: Option<(SystemTime, u64)>,
    initialized: bool,
}

fn file_meta(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

impl VoiceCache {
    /// Returns Some(new_prompt) when the voice files changed since last check.
    pub fn refresh(
        &mut self,
        system_prompt: Option<&str>,
        config_dir: Option<&Path>,
        workspace_root: &Path,
    ) -> Option<Option<String>> {
        let user_meta = config_dir.and_then(|dir| file_meta(&dir.join("voice.md")));
        let project_meta = file_meta(&workspace_root.join(".gertie/voice.md"));
        if self.initialized && self.user_meta == user_meta && self.project_meta == project_meta {
            return None;
        }
        self.initialized = true;
        self.user_meta = user_meta;
        self.project_meta = project_meta;
        let prompt = system_prompt?;
        Some(Some(replace_voice_block(
            prompt,
            voice_block(config_dir, workspace_root).as_deref(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_voice_block_inserts_replaces_and_removes_idempotently() {
        let base = format!("intro\n\n{}\n\n## Tail\nkeep", "voice default");
        let one = voice_block_from_texts(Some("no em dashes".into()), None).unwrap();
        let p1 = replace_voice_block(&base, Some(&one));
        assert!(p1.contains("no em dashes"));
        assert!(p1.contains("## Tail\nkeep"));
        assert_eq!(replace_voice_block(&p1, Some(&one)), p1);

        let two =
            voice_block_from_texts(Some("colons easy".into()), Some("short lines".into())).unwrap();
        let p2 = replace_voice_block(&p1, Some(&two));
        assert!(p2.contains("colons easy"));
        assert!(p2.contains("short lines"));
        assert!(!p2.contains("no em dashes"));
        assert_eq!(p2.matches(START_MARKER).count(), 1);

        let p3 = replace_voice_block(&p2, None);
        assert_eq!(p3, base);
    }

    #[test]
    fn cache_refreshes_only_when_files_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = VoiceCache::default();
        let first = cache
            .refresh(Some("base"), Some(tmp.path()), &root)
            .unwrap()
            .unwrap();
        assert_eq!(first, "base");
        assert!(
            cache
                .refresh(Some(&first), Some(tmp.path()), &root)
                .is_none()
        );
        std::fs::write(tmp.path().join("voice.md"), "No em dashes.").unwrap();
        let second = cache
            .refresh(Some(&first), Some(tmp.path()), &root)
            .unwrap()
            .unwrap();
        assert!(second.contains("No em dashes."));
    }
}
