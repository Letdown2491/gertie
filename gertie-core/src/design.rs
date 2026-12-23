//! Design help for turns that touch UI: the lens (#51), and the
//! critique before such a turn ends (#172).
//!
//! The lens is a short checklist (states, access, wording, timing, the
//! project's own design system) that rides the result of the first call
//! that edits a UI file. It works the way a nested AGENTS.md does
//! ([`crate::directory_instructions`]): riding a tool result keeps the
//! cached request prefix byte-stable, "already sent" is a scan of the
//! history for the marker, and a turn that never touches UI pays
//! nothing.
//!
//! The critique is a `design` agent run the harness asks for itself
//! when a turn that edited UI is about to end and there is a picture to
//! be had: a page in the workspace, a dev server, or a window. It is
//! off unless the user's config turns it on.

use crate::Role;
use crate::request::WireMessage;
use std::path::Path;
use std::sync::Arc;

/// The critic: the built-in agent type's tool, or the config entry that
/// replaced it.
pub const CRITIC: &str = "agent_design";

/// Says where the project's tokens and components live, for the lens.
/// None when nothing was found. Walks the workspace, so it is asked only
/// when a lens is owed.
pub type DesignSystemSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// What a turn does about UI work. The default does nothing.
#[derive(Clone, Default)]
pub struct DesignSettings {
    /// The lens, and where it learns the design system. None = off.
    pub lens: Option<DesignSystemSource>,
    /// Patterns that add to (or, with a leading `!`, take from) what
    /// counts as a UI file.
    pub ui_files: Vec<String>,
    pub critique: Critique,
}

/// Whether a turn that edited UI ends with a critique (#172).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Critique {
    #[default]
    Off,
    /// Asked for, but it can't run, and why: said once, then it stays
    /// off.
    Unavailable(String),
    AfterUiTurns(LookAt),
}

/// Where the critic can look besides the workspace's own pages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LookAt {
    pub dev_url: Option<String>,
    pub window: Option<String>,
    /// No browser on this machine that Gertie can take pictures with:
    /// the critic gets the chat's own, whatever tool took them.
    pub no_browser: bool,
}

/// What a UI turn is told when there is nothing to look at it with.
pub const NEEDS_BROWSER: &str =
    "The design critique needs Chrome (or Chromium, Brave, Edge), or a browser MCP.";

/// A picture the chat got back from a tool after it edited UI: what the
/// tool said it was, and its data URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Picture {
    pub label: String,
    pub data: String,
}

/// The rounds a critique the harness asked for gets, and how many more
/// to write it up: the user is waiting for the turn to end.
pub(crate) const CRITIQUE_ROUNDS: usize = 12;
pub(crate) const CRITIQUE_GRACE: usize = 3;

/// The most of the chat's pictures one critique gets, the newest.
const MAX_PICTURES: usize = 6;

/// Keeps a result's images for the critique.
pub(crate) fn keep_pictures(
    pictures: &mut Vec<Picture>,
    tool: &str,
    result: &str,
    images: &[String],
) {
    let said: String = result
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect();
    pictures.extend(
        images
            .iter()
            .filter(|data| data.starts_with("data:image/"))
            .map(|data| Picture {
                label: format!("{tool}: {said}"),
                data: data.clone(),
            }),
    );
    let extra = pictures.len().saturating_sub(MAX_PICTURES);
    pictures.drain(..extra);
}

/// Files that are UI whatever they hold.
const UI_EXTENSIONS: [&str; 14] = [
    "tsx", "jsx", "vue", "svelte", "astro", "html", "htm", "css", "scss", "sass", "less", "xaml",
    "qml", "slint",
];

/// Files that are UI only when they use a UI toolkit: the language also
/// writes servers and parsers.
const UI_MARKERS: [(&str, &[&str]); 3] = [
    (
        "rs",
        &[
            "impl Render for",
            "impl IntoElement",
            "egui::",
            "iced::widget",
            "iced::Element",
            "rsx!",
            "view! {",
            "html! {",
        ],
    ),
    (
        "swift",
        &["import SwiftUI", "import UIKit", "import AppKit"],
    ),
    (
        "kt",
        &[
            "@Composable",
            "androidx.compose",
            "import android.view",
            "import android.widget",
        ],
    ),
];

/// The most of a file read to classify it or find a page's links.
const READ_CAP: u64 = 1024 * 1024;

fn read_capped(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= READ_CAP)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// `*` matches any run of characters, `/` included; everything else
/// matches itself.
fn wildcard(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

/// A pattern with a `/` is matched on the workspace path, one without
/// on the file name.
fn pattern_matches(pattern: &str, relative: &str) -> bool {
    let subject = if pattern.contains('/') {
        relative
    } else {
        relative.rsplit('/').next().unwrap_or(relative)
    };
    wildcard(pattern, subject)
}

impl DesignSettings {
    /// Whether anything here needs to know that UI was touched.
    pub(crate) fn watches(&self) -> bool {
        self.lens.is_some() || self.critique != Critique::Off
    }

    /// Whether `relative` (a workspace path with `/` separators) is a UI
    /// file. The last pattern that matches decides, as in a gitignore;
    /// with none, the file's kind does. A test of UI is not UI.
    pub fn is_ui(&self, root: &Path, relative: &str) -> bool {
        for pattern in self.ui_files.iter().rev() {
            let (wanted, pattern) = match pattern.strip_prefix('!') {
                Some(pattern) => (false, pattern),
                None => (true, pattern.as_str()),
            };
            if pattern_matches(pattern, relative) {
                return wanted;
            }
        }
        let name = relative.rsplit('/').next().unwrap_or(relative);
        if name.contains(".test.") || name.contains(".spec.") {
            return false;
        }
        let extension = extension(relative);
        if UI_EXTENSIONS.contains(&extension.as_str()) {
            return true;
        }
        UI_MARKERS
            .iter()
            .find(|(language, _)| *language == extension)
            .is_some_and(|(_, markers)| {
                read_capped(&root.join(relative))
                    .is_some_and(|text| markers.iter().any(|marker| text.contains(marker)))
            })
    }

    /// The lens, when one is owed: it is on, and no tool result in
    /// `history` carries it. Compaction can drop the row that did; the
    /// next UI edit then brings it back.
    pub(crate) async fn lens_for(
        &self,
        history: &tokio::sync::Mutex<Vec<WireMessage>>,
    ) -> Option<String> {
        let source = self.lens.clone()?;
        if lens_sent(&history.lock().await) {
            return None;
        }
        // The walk runs on its own thread: a large tree must not stall
        // the executor the loop shares with the UI.
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = sender.send(source());
        });
        Some(lens(receiver.await.ok().flatten().as_deref()))
    }
}

const LENS_MARKER: &str = "[design lens]";

fn lens_sent(history: &[WireMessage]) -> bool {
    let opening = format!("\n{LENS_MARKER}\n");
    history.iter().any(|message| {
        message.role == Role::Tool
            && message
                .content
                .as_deref()
                .is_some_and(|content| content.contains(&opening))
    })
}

/// The lens as it rides a result. Under 300 tokens: it is paid on every
/// request after the edit that brought it.
pub fn lens(design_system: Option<&str>) -> String {
    let system = match design_system {
        Some(found) => {
            format!("{found}. Use these; never hardcode a value they define.")
        }
        None => "none detected here. Reuse the values the code already has.".to_string(),
    };
    format!(
        "\n\n{LENS_MARKER}\nThis file is UI. Before you call the work done:\n\
         - States: idle, loading, empty, error, success, disabled; long text and missing data.\n\
         - Access: readable contrast, visible focus in a sensible order, a keyboard path to every \
         action, reduced motion respected, touch targets of 44px.\n\
         - Words: a system error owns the failure and never blames the user; an empty state says \
         what belongs there; each offers one specific next step.\n\
         - Time: no indicator under 100 ms, a light one to 1 s, a clear one to 10 s, progress and \
         cancel beyond. Motion takes 150 to 300 ms.\n\
         - Design system: {system}\n\
         - Then look at it: `show` renders an HTML page at desktop and phone width, `screenshot` \
         a dev server or a window.\n[end design lens]"
    )
}

/// The most pages one critique looks at: each is two pictures.
const MAX_PAGES: usize = 3;

/// The most pages opened to find those: a folder of generated docs can
/// hold thousands, and this runs between the turn's rounds.
const MAX_SCANNED: usize = 50;

/// The workspace pages that show what `edited` changed: the edited pages
/// themselves, and for a stylesheet or script, the pages beside or above
/// it that name it.
fn pages_showing(root: &Path, edited: &[String]) -> Vec<String> {
    let is_page = |path: &str| matches!(extension(path).as_str(), "html" | "htm");
    let mut pages: Vec<String> = edited
        .iter()
        .filter(|path| is_page(path) && root.join(path).is_file())
        .cloned()
        .collect();
    let mut scans = MAX_SCANNED;
    for path in edited.iter().filter(|path| !is_page(path)) {
        let name = path.rsplit('/').next().unwrap_or(path);
        let mut directory = Path::new(path).parent();
        while let Some(at) = directory {
            let mut beside: Vec<String> = std::fs::read_dir(root.join(at))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .map(|entry| at.join(entry.file_name()).to_string_lossy().into_owned())
                .filter(|page| is_page(page) && !pages.contains(page))
                .collect();
            beside.sort();
            beside.truncate(scans);
            scans -= beside.len();
            pages.extend(beside.into_iter().filter(|page| {
                read_capped(&root.join(page)).is_some_and(|text| text.contains(name))
            }));
            directory = at.parent();
        }
    }
    pages.truncate(MAX_PAGES);
    pages
}

/// The critic's brief for the UI files a turn edited, or None when there
/// is nothing to look at: a critique of code alone is what the `design`
/// agent on request is for. `pictures` are what it gets when it can't
/// look for itself; it leaves them empty when it can.
pub(crate) fn critique_brief(
    root: &Path,
    edited: &[String],
    look: &LookAt,
    pictures: &mut Vec<Picture>,
) -> Option<String> {
    if edited.is_empty() {
        return None;
    }
    let mut looks: Vec<String> = if look.no_browser {
        Vec::new()
    } else {
        pages_showing(root, edited)
            .iter()
            .map(|page| format!("- `show` with path {page:?}"))
            .collect()
    };
    if let Some(url) = look.dev_url.as_ref().filter(|_| !look.no_browser) {
        looks.push(format!(
            "- `screenshot` with url {url:?}, once at width 1280 and once at width 390"
        ));
    }
    if let Some(window) = &look.window {
        looks.push(format!("- `screenshot` with window {window:?}"));
    }
    if !looks.is_empty() {
        pictures.clear();
    } else if pictures.is_empty() {
        return None;
    } else {
        looks.push(
            "- the attached pictures, which the builder's tools took while it worked, oldest \
             first. `show` and `screenshot` can't render a page here. Skip any that isn't this \
             UI, and check the code before you report something a later edit may have fixed. \
             Say which widths you didn't see."
                .to_string(),
        );
        looks.extend(
            pictures
                .iter()
                .enumerate()
                .map(|(at, picture)| format!("  {}. {}", at + 1, picture.label)),
        );
    }
    let files: String = edited.iter().map(|path| format!("- {path}\n")).collect();
    Some(format!(
        "Mode: critique.\n\nA turn just changed this UI and is about to end. Judge what it \
         changed, not the rest of the product.\n\nChanged files:\n{files}\nLook first:\n{}\n\n\
         Then read the changed files for the states the pictures don't show (loading, empty, \
         error, disabled). Your P1 findings go straight back to the builder, so keep P1 for what \
         blocks a task or hides a required action, and give each a fix they can apply as \
         written. The user is waiting: read what the change touches, a few files at a time, and \
         report within {CRITIQUE_ROUNDS} replies.",
        looks.join("\n")
    ))
}

/// A report's findings as (priority 1 to 3, the line), in its order:
/// `P1 src/cart.tsx:40 | ...`, bulleted or bold or not.
pub fn findings(report: &str) -> Vec<(u8, String)> {
    report
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches(['-', '*', ' ']);
            let priority = match line.get(..2)? {
                "P1" => 1,
                "P2" => 2,
                "P3" => 3,
                _ => return None,
            };
            // "P1" the label, not "P10" or a sentence about P1s.
            matches!(line[2..].chars().next(), Some(' ' | ':' | '*' | '|'))
                .then(|| (priority, line.replace("**", "")))
        })
        .collect()
}

/// What a critique came to, for the turn and for whoever shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CritiqueOutcome {
    /// Findings that went back to the builder for one more round.
    pub blocking: usize,
    /// P2 and P3 findings: reported, not acted on.
    pub reported: Vec<String>,
    /// Why there is no critique, when the critic failed.
    pub failed: Option<String>,
    /// The critic's own spend, all its requests together.
    pub usage: crate::tool::WorkerUsage,
    pub seconds: u64,
}

impl CritiqueOutcome {
    /// What the user is told, None when there is nothing to say beyond
    /// the step itself.
    pub fn notice(&self) -> Option<String> {
        if let Some(error) = &self.failed {
            let advice = if error.contains(&crate::CutOff::OutputLimit.describe()) {
                " It was asked again for a short report and ran out again. Another model may do \
                 better: pick one in Settings, Design."
            } else {
                ""
            };
            return Some(format!(
                "The design critique didn't finish: {error}{advice}"
            ));
        }
        if self.reported.is_empty() {
            return None;
        }
        let blocking = match self.blocking {
            0 => String::new(),
            1 => "One blocking finding went back to be fixed. ".to_string(),
            n => format!("{n} blocking findings went back to be fixed. "),
        };
        Some(format!(
            "{blocking}The design critique also noted, not acted on:\n{}",
            self.reported.join("\n")
        ))
    }
}

const ASKED: &str = "[gertie asked for a design critique before ending the turn: ";

/// One line for a finished critique's step, its cost included: "2
/// blocking, 1 smaller · 900 tokens in, 80 out, 12s". None for any
/// other result.
pub fn critique_summary(result: &str) -> Option<String> {
    let (cost, report) = result.strip_prefix(ASKED)?.split_once(']')?;
    let findings = findings(report);
    let blocking = findings
        .iter()
        .filter(|(priority, _)| *priority == 1)
        .count();
    Some(match (blocking, findings.len() - blocking) {
        (0, 0) => format!("no findings · {cost}"),
        (0, smaller) => format!("nothing blocking, {smaller} smaller · {cost}"),
        (blocking, smaller) => format!("{blocking} blocking, {smaller} smaller · {cost}"),
    })
}

/// Reads the critic's result, and writes what the model gets: the
/// report, who asked for it and what it cost, and what to do now.
pub(crate) fn settle_critique(
    result: &str,
    usage: crate::tool::WorkerUsage,
    seconds: u64,
) -> (String, CritiqueOutcome) {
    let head = format!(
        "{ASKED}{} tokens in, {} out, {seconds}s]",
        usage.input, usage.output
    );
    let mut outcome = CritiqueOutcome {
        usage,
        seconds,
        ..CritiqueOutcome::default()
    };
    if let Some(error) = result.strip_prefix("error: ") {
        outcome.failed = Some(error.to_string());
        return (format!("{result}\n{head}"), outcome);
    }
    for (priority, line) in findings(result) {
        if priority == 1 {
            outcome.blocking += 1;
        } else {
            outcome.reported.push(line);
        }
    }
    let tail = if outcome.blocking > 0 {
        "Fix the P1 findings now, and only those: the P2 and P3 findings are for the user to \
         decide on, and they have been told. If a P1 is wrong, say why instead. There is no \
         second critique this turn."
    } else {
        "[critique passed: nothing blocking]"
    };
    (format!("{head}\n{result}\n\n{tail}"), outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::ToolCall;

    fn with_patterns(patterns: &[&str]) -> DesignSettings {
        DesignSettings {
            ui_files: patterns.iter().map(|pattern| pattern.to_string()).collect(),
            ..DesignSettings::default()
        }
    }

    #[test]
    fn ui_files_are_told_by_kind_and_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("panel.rs"), "impl Render for Panel {}\n").unwrap();
        std::fs::write(root.join("parser.rs"), "fn parse() {}\n").unwrap();
        std::fs::write(root.join("Home.kt"), "@Composable\nfun Home() {}\n").unwrap();
        std::fs::write(root.join("Server.kt"), "fun main() {}\n").unwrap();
        let plain = DesignSettings::default();
        for ui in [
            "src/Cart.tsx",
            "index.html",
            "a/b.SCSS",
            "panel.rs",
            "Home.kt",
        ] {
            assert!(plain.is_ui(root, ui), "{ui}");
        }
        for other in [
            "src/cart.ts",
            "parser.rs",
            "Server.kt",
            "gone.rs",
            "README.md",
            "src/Cart.test.tsx",
        ] {
            assert!(!plain.is_ui(root, other), "{other}");
        }
    }

    #[test]
    fn patterns_add_and_take_away_and_the_last_match_wins() {
        let root = Path::new("/nowhere");
        let custom = with_patterns(&["*.templ", "views/*", "!*.html", "docs/*.html"]);
        assert!(custom.is_ui(root, "web/page.templ"));
        assert!(custom.is_ui(root, "views/deep/list.erb"));
        assert!(!custom.is_ui(root, "mail/receipt.html"));
        assert!(custom.is_ui(root, "docs/guide.html"));
        assert!(
            custom.is_ui(root, "src/Cart.tsx"),
            "the built-in list stays"
        );
        assert!(!wildcard("a*b", "a"));
        assert!(wildcard("ab", "ab") && !wildcard("ab", "abc"));
        assert!(wildcard("*a*a", "aa") && !wildcard("*a*a", "a"));
    }

    /// The issue's ceiling, at the bytes/4 estimate used everywhere.
    #[test]
    fn the_lens_stays_under_300_tokens() {
        let system = "tokens: tailwind.config.ts, src/styles/globals.css; components: shadcn \
                      under src/components/ui, Radix UI";
        assert!(lens(Some(system)).contains(system));
        assert!(
            lens(Some(system)).len() / 4 < 300,
            "{}",
            lens(Some(system)).len()
        );
        assert!(lens(None).contains("none detected"));
    }

    #[test]
    fn only_a_tool_row_counts_as_the_lens_sent() {
        let call = ToolCall {
            id: "c".into(),
            name: "edit_file".into(),
            arguments: "{}".into(),
        };
        let row = WireMessage::tool_result(&call, &format!("edited{}", lens(None)));
        assert!(lens_sent(&[row]));
        assert!(!lens_sent(&[WireMessage::user(lens(None))]));
    }

    #[test]
    fn the_critic_looks_at_pages_that_show_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("site/css")).unwrap();
        std::fs::write(root.join("site/css/main.css"), "a{}").unwrap();
        std::fs::write(root.join("site/index.html"), "<link href=\"css/main.css\">").unwrap();
        std::fs::write(root.join("site/other.html"), "<p>unrelated</p>").unwrap();
        std::fs::write(root.join("top.html"), "<p>unrelated</p>").unwrap();
        let edited = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            pages_showing(root, &edited(&["site/css/main.css"])),
            ["site/index.html"]
        );
        assert_eq!(
            pages_showing(root, &edited(&["top.html", "gone.html"])),
            ["top.html"]
        );
        let none = LookAt::default();
        assert_eq!(
            critique_brief(root, &edited(&["src/Cart.tsx"]), &none, &mut Vec::new()),
            None
        );
        assert_eq!(critique_brief(root, &[], &none, &mut Vec::new()), None);
        let dev = LookAt {
            dev_url: Some("http://localhost:5173".into()),
            ..Default::default()
        };
        let brief =
            critique_brief(root, &edited(&["src/Cart.tsx"]), &dev, &mut Vec::new()).unwrap();
        assert!(brief.contains("- src/Cart.tsx"));
        assert!(brief.contains("http://localhost:5173") && brief.contains("390"));
        assert_eq!(
            critique_brief(root, &[], &dev, &mut Vec::new()),
            None,
            "no UI edit, no look"
        );

        // No browser: the chat's own pictures, the newest few, or nothing.
        let blind = LookAt {
            no_browser: true,
            ..dev.clone()
        };
        let page = edited(&["top.html"]);
        assert_eq!(critique_brief(root, &page, &blind, &mut Vec::new()), None);
        let mut pictures = Vec::new();
        for index in 0..9 {
            keep_pictures(
                &mut pictures,
                "mcp_x_shot",
                &format!("shot {index}\nmore"),
                &["data:image/png;base64,AA".to_string()],
            );
        }
        keep_pictures(
            &mut pictures,
            "read_file",
            "doc",
            &["data:application/pdf;base64,AA".into()],
        );
        assert_eq!(pictures.len(), MAX_PICTURES);
        let brief = critique_brief(root, &page, &blind, &mut pictures).unwrap();
        assert!(
            brief.contains("1. mcp_x_shot: shot 3\n") && brief.contains("6. mcp_x_shot: shot 8")
        );
        assert!(!brief.contains("`show` with path") && !brief.contains("localhost"));
        // With a browser the critic looks for itself.
        let brief = critique_brief(root, &page, &none, &mut pictures).unwrap();
        assert!(brief.contains("`show` with path") && pictures.is_empty());
    }

    #[test]
    fn a_report_sorts_into_what_blocks_and_what_is_told() {
        let report = "STATUS: done\nEVIDENCE:\n- **P1** a.html:4 | desktop | error | none | add it\n\
                      P2 a.html:9 | phone | idle | small target | 44px\n* P3: wording\n\
                      P10 is not a priority\nNo other P1 findings.\nSUMMARY: orders can vanish";
        let usage = crate::tool::WorkerUsage {
            input: 900,
            output: 80,
            cached: 0,
        };
        let (text, outcome) = settle_critique(report, usage, 12);
        assert_eq!(outcome.blocking, 1);
        assert_eq!(outcome.reported.len(), 2);
        assert!(outcome.reported[0].starts_with("P2 a.html:9"));
        assert!(text.contains("Fix the P1"));
        assert_eq!(
            critique_summary(&text).as_deref(),
            Some("1 blocking, 2 smaller · 900 tokens in, 80 out, 12s")
        );
        let notice = outcome.notice().unwrap();
        assert!(notice.starts_with("One blocking") && notice.contains("P3: wording"));

        let (text, outcome) = settle_critique("EVIDENCE: no findings", usage, 1);
        assert_eq!((outcome.blocking, &outcome.failed), (0, &None));
        assert!(text.contains("nothing blocking"));
        assert!(critique_summary(&text).unwrap().starts_with("no findings"));
        assert_eq!(outcome.notice(), None);
        assert_eq!(critique_summary("STATUS: done"), None);

        let (_, outcome) = settle_critique("error: worker failed: no key", usage, 1);
        assert_eq!(outcome.failed.as_deref(), Some("worker failed: no key"));
        let notice = outcome.notice().unwrap();
        assert!(notice.contains("no key") && !notice.contains("Another model"));
        let error = format!(
            "error: worker failed: {}",
            crate::CutOff::OutputLimit.describe()
        );
        let (_, outcome) = settle_critique(&error, usage, 1);
        assert!(outcome.notice().unwrap().contains("Another model"));
        assert_eq!(outcome.blocking, 0);
    }

    /// 2.6.0 audit: a folder of generated pages isn't read whole.
    #[test]
    fn the_search_for_a_stylesheets_page_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..MAX_SCANNED {
            std::fs::write(dir.path().join(format!("a{index:03}.html")), "x").unwrap();
        }
        std::fs::write(dir.path().join("z.html"), "main.css").unwrap();
        assert!(pages_showing(dir.path(), &["main.css".to_string()]).is_empty());
        std::fs::remove_file(dir.path().join("a000.html")).unwrap();
        assert_eq!(
            pages_showing(dir.path(), &["main.css".to_string()]),
            ["z.html"]
        );
    }
}
