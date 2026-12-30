//! The command palette: Ctrl+K over everything the store remembers.
//!
//! The kit's `Command` component owns the field, the filtering knobs,
//! and the keyboard nav (its own init binds enter/arrows/escape under
//! its key context); this file owns the gertie half: the global
//! trigger, what a row shows (an FTS hit: session, role, snippet), and
//! what confirming one means (the chat jumps to that turn).

use gpui_kit::component::command::CommandItem;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, FontWeight, HighlightStyle, StyledText, actions, div, prelude::*, px, relative,
};

// Open the palette from anywhere in the chat window: no context
// filter, so it fires no matter which control holds focus (a binding
// with no context matches at the deepest level of the dispatch path).
// Its ctrl-k default lives in the keymap's default rules.
actions!(gertie, [OpenPalette]);

/// The palette's commands: the `>` filter's rows. One per action the
/// chat surface actually offers (the same set the slash commands
/// drive), spelled the way a person would search for them. No registry
/// hunting: the chat maps each variant straight onto its handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    NewChat,
    Compact,
    Export,
    Settings,
    /// Reach full access: the chip never offers it, this command
    /// opens the confirm card that does.
    FullAccess,
    /// The memory panel: read and vote on what gertie recalls.
    Memory,
    /// Put `/learn` in the composer (#119).
    Learn,
}

/// Every command: (search name, what it does, the action). The match
/// is a case-insensitive substring over the name AND the description:
/// ">export" and ">markdown" both find the export.
pub const COMMANDS: &[(&str, &str, PaletteCommand)] = &[
    (
        "new chat",
        "start a blank conversation",
        PaletteCommand::NewChat,
    ),
    (
        "compact",
        "summarize and shrink this session's history",
        PaletteCommand::Compact,
    ),
    (
        "export",
        "write this session out as markdown",
        PaletteCommand::Export,
    ),
    (
        "memory",
        "everything gertie remembers here, to mark, edit or forget",
        PaletteCommand::Memory,
    ),
    (
        "learn",
        "keep what this chat worked out, a file or a URL as a skill",
        PaletteCommand::Learn,
    ),
    (
        "settings",
        "open the settings editor",
        PaletteCommand::Settings,
    ),
    (
        "full access",
        "disable every approval; asks for confirmation",
        PaletteCommand::FullAccess,
    ),
];

/// The `>`-filtered command rows: name or description contains the
/// term (empty term = everything); search order is the constant's
/// order, which reads most-used-first.
pub fn command_matches(term: &str) -> Vec<(&'static str, &'static str, PaletteCommand)> {
    let term = term.trim().to_lowercase();
    COMMANDS
        .iter()
        .filter(|(name, description, _)| {
            term.is_empty()
                || name.to_lowercase().contains(&term)
                || description.to_lowercase().contains(&term)
        })
        .copied()
        .collect()
}

/// The `>` mode's rows: one per matched command, the action's name
/// with its description riding beside it.
pub fn command_items(
    commands: &[(&'static str, &'static str, PaletteCommand)],
) -> Vec<CommandItem> {
    commands
        .iter()
        .map(|(name, description, command)| {
            let label = (*name).to_string();
            let description = (*description).to_string();
            let shortcut = (*command == PaletteCommand::NewChat).then_some("Ctrl+N");
            // Red is failed or full access, here as everywhere.
            let dangerous = *command == PaletteCommand::FullAccess;
            CommandItem::new()
                .label(label.clone())
                .keywords([description.as_str()])
                .child(move |_, cx| {
                    h_flex()
                        .gap(px(12.))
                        .px(px(6.))
                        .py(px(1.))
                        .line_height(relative(1.4))
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .w(px(150.))
                                .flex_shrink_0()
                                .text_size(px(13.))
                                .text_color(if dangerous {
                                    crate::ink::palette(cx).danger
                                } else {
                                    cx.theme().foreground
                                })
                                .truncate()
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.5))
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(description.clone()),
                        )
                        .children(shortcut.map(|keys| {
                            div()
                                .flex_shrink_0()
                                .font_family(crate::ink::MONO)
                                .text_size(px(10.5))
                                .text_color(crate::ink::palette(cx).text_muted)
                                .child(keys)
                        }))
                })
        })
        .collect()
}

/// The palette rows' first column: who said it, or what it is.
fn who_column(who: &str, cx: &App) -> AnyElement {
    div()
        .w(px(52.))
        .flex_shrink_0()
        .font_family(crate::ink::MONO)
        .text_size(px(10.5))
        .text_color(cx.theme().muted_foreground)
        .child(who.to_string())
        .into_any_element()
}

/// What Enter does with a row: it opens.
fn enter_mark(cx: &App) -> AnyElement {
    div()
        .flex_shrink_0()
        .font_family(crate::ink::SANS)
        .text_size(px(13.))
        .text_color(crate::ink::palette(cx).faint)
        .child("↵")
        .into_any_element()
}

/// The store's snippet as one line of plain text, and where its match
/// sits: the `▶…◀` markers come out and their ranges are returned.
fn marked(snippet: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let mut text = String::with_capacity(snippet.len());
    let mut ranges = Vec::new();
    let mut open = None;
    for c in snippet.chars() {
        match c {
            '▶' => open = Some(text.len()),
            '◀' => {
                if let Some(start) = open.take()
                    && start < text.len()
                {
                    ranges.push(start..text.len());
                }
            }
            // Newlines and indentation read as one space.
            c if c.is_whitespace() => {
                if !text.ends_with(' ') {
                    text.push(' ');
                }
            }
            c => text.push(c),
        }
    }
    (text, ranges)
}

/// A key, drawn as its cap.
pub fn key_cap(key: &'static str, cx: &App) -> AnyElement {
    let pal = crate::ink::palette(cx);
    div()
        .px(px(6.))
        .rounded(px(5.))
        .border_1()
        .border_color(pal.control)
        .font_family(if key == "↵" {
            crate::ink::SANS
        } else {
            crate::ink::MONO
        })
        .text_size(px(10.5))
        .text_color(pal.faint)
        .child(key)
        .into_any_element()
}

/// What the foot counts: the rows here, of everything that matches.
pub enum Tally {
    Commands(usize),
    Found { shown: usize, total: usize },
}

/// The palette's foot: the keys that work here, and how many rows
/// there are.
pub fn footer(tally: &Tally, cx: &App) -> AnyElement {
    let pal = crate::ink::palette(cx);
    let commands = matches!(tally, Tally::Commands(_));
    let key = |key: &'static str, what: &'static str| {
        h_flex()
            .gap(px(4.))
            .items_center()
            .child(key_cap(key, cx))
            .child(what)
    };
    let (count, rest) = match tally {
        Tally::Commands(1) => (1, "command".to_string()),
        Tally::Commands(count) => (*count, "commands".to_string()),
        Tally::Found { shown, total } => (*shown, format!("of {total}")),
    };
    h_flex()
        .id("palette-foot")
        .px(px(18.))
        .py(px(10.))
        .gap(px(18.))
        .border_t_1()
        .border_color(pal.control)
        .font_family(crate::ink::SANS)
        .text_size(px(11.))
        .text_color(pal.text_muted)
        .child(key("↑↓", "move"))
        .child(key("↵", if commands { "run" } else { "open" }))
        .child(if commands {
            key("esc", "close")
        } else {
            key(">", "commands")
        })
        .child(div().flex_1())
        .when(count > 0, |foot| {
            foot.child(
                h_flex()
                    .gap(px(4.))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(count.to_string()),
                    )
                    .child(rest),
            )
        })
        .into_any_element()
}

/// Project rows for the palette: the name, marked as a project.
pub fn project_items(projects: &[gertie_core::Project]) -> Vec<CommandItem> {
    projects
        .iter()
        .map(|project| {
            let name = project.name.clone();
            CommandItem::new()
                .label(name.clone())
                .keywords(["project"])
                .child(move |_, cx| {
                    h_flex()
                        .gap(px(12.))
                        .px(px(6.))
                        .py(px(1.))
                        .line_height(relative(1.4))
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(who_column("project", cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.))
                                .text_color(cx.theme().foreground)
                                .truncate()
                                .child(name.clone()),
                        )
                        .child(enter_mark(cx))
                })
        })
        .collect()
}

/// One palette row per search hit: who said it, the chat it lives in,
/// and the words around the match, the match itself marked. Ordered as
/// `search` ranked them, best first; the row position is the index into
/// the chat's hit vector, which is what confirming hands back.
pub fn search_items(hits: &[gertie_core::HistoryHit]) -> Vec<CommandItem> {
    hits.iter()
        .map(|hit| {
            let title = hit.session_title.clone();
            let who = role_word(&hit.role);
            let (snippet, matches) = marked(&hit.snippet);
            CommandItem::new()
                .label(title.clone())
                .keywords([who, snippet.as_str()])
                .child(move |_, cx| {
                    let mark = HighlightStyle {
                        color: Some(crate::ink::palette(cx).vermilion),
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    };
                    h_flex()
                        .gap(px(12.))
                        .px(px(6.))
                        .py(px(1.))
                        .line_height(relative(1.4))
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(who_column(who, cx))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(cx.theme().foreground)
                                        .truncate()
                                        .child(title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(StyledText::new(snippet.clone()).with_highlights(
                                            matches.iter().map(|range| (range.clone(), mark)),
                                        )),
                                ),
                        )
                        .child(enter_mark(cx))
                })
        })
        .collect()
}

/// Who said it, in one word: the palette's rows answer "who" at a
/// glance without a legend. Role strings are the store's spelling.
fn role_word(role: &str) -> &'static str {
    match role {
        "user" => "you",
        "assistant" => "gertie",
        "tool" => "tool",
        _ => "system",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_hit_becomes_one_row_in_search_order() {
        let hits = vec![
            gertie_core::HistoryHit {
                session_title: "fix the flaky test".into(),
                session_id: gertie_core::SessionId(1),
                message_id: gertie_core::MessageId(10),
                role: "user".into(),
                snippet: "the ▶flaky◀ one".into(),
            },
            gertie_core::HistoryHit {
                session_title: "fix the flaky test".into(),
                session_id: gertie_core::SessionId(1),
                message_id: gertie_core::MessageId(11),
                role: "tool".into(),
                snippet: "ran ▶flaky◀ suite".into(),
            },
        ];
        let items = search_items(&hits);
        assert_eq!(items.len(), 2);
        // Row order is hit order: the palette's confirm hands the row
        // index back, and that must point at the same hit search ranked.
        assert_eq!(role_word(&hits[0].role), "you");
        assert_eq!(role_word(&hits[1].role), "tool");
        // Role words feed keywords too, so "gertie" narrows to its rows.
        assert_eq!(role_word("assistant"), "gertie");
        assert_eq!(role_word("system"), "system");
    }

    #[test]
    fn a_snippet_gives_up_its_markers_and_keeps_their_places() {
        let (text, ranges) = marked("…the ▶work◀ pane\n    ▶folds◀ to a strip");
        assert_eq!(text, "…the work pane folds to a strip");
        let found: Vec<&str> = ranges.iter().map(|range| &text[range.clone()]).collect();
        assert_eq!(found, vec!["work", "folds"]);
        // A marker cut off by the snippet's edge marks nothing.
        assert!(marked("a ▶cut").1.is_empty());
    }

    #[test]
    fn command_matches_run_over_names_and_descriptions() {
        // Empty term: everything, in the constant's order.
        assert_eq!(command_matches("").len(), COMMANDS.len());
        // Name substring, case-blind.
        assert_eq!(
            command_matches("EXPORT")
                .iter()
                .map(|(name, _, _)| *name)
                .collect::<Vec<_>>(),
            vec!["export"]
        );
        // Description substring too: "markdown" finds the export.
        let markdown: Vec<&str> = command_matches("markdown")
            .iter()
            .map(|(name, _, _)| *name)
            .collect();
        assert_eq!(markdown, vec!["export"]);
        // No hit: empty, not an error.
        assert!(command_matches("no such action").is_empty());
    }
}
