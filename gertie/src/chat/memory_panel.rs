//! The memory panel (#54 follow-up): everything Gertie remembers here,
//! as sentences you can read, with where each came from, what it
//! means, and buttons that say what they do. Grouped by topic file,
//! entries that need a look first, retired ones folded at the end.

use super::*;
use crate::ink;

/// The panel's side margins.
const PAD: f32 = 26.;

/// The panel's width, in the work side's place.
pub(super) const PANEL_WIDTH: f32 = 440.;

/// A topic file's name as a heading: `build-and-test.md` reads
/// "Build and test".
fn topic_title(file: &str) -> String {
    let stem = file.trim_end_matches(".md").replace(['-', '_'], " ");
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Notes".to_string(),
    }
}

/// `2026-11-28` as "Nov 28"; anything else as written.
pub(crate) fn short_date(date: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = date.split('-').collect();
    match parts.as_slice() {
        [_, month, day] => match (month.parse::<usize>(), day.parse::<u32>()) {
            (Ok(month), Ok(day)) if (1..=12).contains(&month) => {
                format!("{} {day}", MONTHS[month - 1])
            }
            _ => date.to_string(),
        },
        _ => date.to_string(),
    }
}

/// A memory's text, clipped for a reference inside another's line.
fn clip_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>().trim_end())
    }
}

impl ChatView {
    /// Where an entry came from, in words.
    fn memory_origin(&self, entry: &gertie_core::MemoryEntry) -> String {
        let when = entry.added_at.as_deref().map(short_date);
        let from = match entry.source_session.as_deref() {
            Some(gertie_core::memory::CORRECTION_SOURCE) => {
                Some("a correction you gave".to_string())
            }
            Some(source) => Some(
                source
                    .parse::<u64>()
                    .ok()
                    .and_then(|id| self.sessions.iter().find(|session| session.id.0 == id))
                    .map(|session| format!("learned in \u{201c}{}\u{201d}", session.title))
                    .unwrap_or_else(|| "learned in an earlier chat".to_string()),
            ),
            None => None,
        };
        match (from, when) {
            (Some(from), Some(when)) => format!("{from}, {when}"),
            (Some(from), None) => from,
            (None, Some(when)) => format!("added {when}"),
            (None, None) => String::new(),
        }
    }

    /// The memory panel: a header that says what this is, then the
    /// entries.
    pub(super) fn render_memory_panel(&self, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx).on_ink();
        let current: Vec<&gertie_core::MemoryEntry> = self
            .memory_rows
            .iter()
            .filter(|entry| entry.valid_until.is_none())
            .collect();
        let retired: Vec<&gertie_core::MemoryEntry> = self
            .memory_rows
            .iter()
            .filter(|entry| entry.valid_until.is_some())
            .collect();
        let flagged = |entry: &&gertie_core::MemoryEntry| {
            !entry.recheck.is_empty() || self.memory_drift.contains_key(&entry.id)
        };
        let needs_look: Vec<&gertie_core::MemoryEntry> =
            current.iter().copied().filter(flagged).collect();
        let about_you = current
            .iter()
            .filter(|entry| entry.id.starts_with('g'))
            .count();
        let about_project = current.len() - about_you;

        // Topic sections, project files first in first-seen order, then
        // the user's own tier.
        let mut topics: Vec<(String, Vec<&gertie_core::MemoryEntry>)> = Vec::new();
        for entry in current.iter().copied().filter(|entry| !flagged(entry)) {
            let key = if entry.id.starts_with('g') {
                "About you".to_string()
            } else {
                topic_title(&entry.file)
            };
            match topics.iter_mut().find(|(title, _)| *title == key) {
                Some((_, entries)) => entries.push(entry),
                None => topics.push((key, vec![entry])),
            }
        }
        topics.sort_by_key(|(title, _)| title == "About you");

        let heading = |title: String, count: usize| {
            h_flex()
                .pt(px(8.))
                .gap_2()
                .font_family(ink::SANS)
                .text_size(px(11.))
                .text_color(pal.ink_muted)
                .child(title)
                .child(div().text_color(pal.ink_faint).child(count.to_string()))
        };
        // A folded line under what needs a person: a count and its words.
        let folded = |id: &'static str, open: bool, count: String, words: &'static str| {
            h_flex()
                .id(id)
                .test_support()
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .gap(px(10.))
                .items_center()
                .rounded(px(10.))
                .border_1()
                .border_color(pal.ink_line)
                .bg(pal.ink_fold)
                .cursor_pointer()
                .font_family(ink::SANS)
                .text_size(px(12.))
                .text_color(pal.ink_muted)
                .hover(|line| line.border_color(pal.edge))
                .child(super::panes::disclosure(open, pal.ink_faint))
                .child(div().flex_1().min_w_0().child(
                    gpui_kit::StyledText::new(format!("{count} {words}")).with_highlights([(
                        0..count.len(),
                        gpui_kit::HighlightStyle {
                            color: Some(pal.ink_body),
                            ..Default::default()
                        },
                    )]),
                ))
        };
        let mut body = v_flex().w_full().px(px(PAD)).py(px(16.)).gap(px(12.));
        if current.is_empty() {
            body = body.child(
                div()
                    .font_family(ink::SANS)
                    .text_size(px(12.5))
                    .line_height(relative(1.6))
                    .text_color(pal.ink_muted)
                    .child(
                        "Nothing yet. When a chat ends, Gertie may propose what's worth \
                         keeping; you'll see it in the words, with keep or let it go. You \
                         can also just tell it to remember something.",
                    ),
            );
        }
        if !needs_look.is_empty() {
            body = body
                .child(
                    div()
                        .font_family(ink::SANS)
                        .text_size(px(11.))
                        .text_color(pal.ink_muted)
                        .child("Needs a look"),
                )
                .children(
                    needs_look
                        .iter()
                        .map(|entry| self.render_memory_entry(entry, cx)),
                );
        }
        // What needs nothing folds to one line under what does; with
        // nothing to look at, the entries are the panel. "Nothing
        // flagged" is all the store knows: it keeps no record of when
        // an entry was last checked, so the line claims no more.
        let quiet = current.len() - needs_look.len();
        let show_kept = self.memory_show_kept.unwrap_or(needs_look.is_empty());
        if quiet > 0 && !needs_look.is_empty() {
            let (count, words) = if quiet == 1 {
                ("1 entry".to_string(), "needs nothing from you.")
            } else {
                (format!("{quiet} entries"), "need nothing from you.")
            };
            body = body.child(
                folded("memory-kept-toggle", show_kept, count, words).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.memory_show_kept = Some(!show_kept);
                        cx.notify();
                    },
                )),
            );
        }
        if show_kept {
            for (title, entries) in topics {
                body = body.child(heading(title, entries.len())).children(
                    entries
                        .iter()
                        .map(|entry| self.render_memory_entry(entry, cx)),
                );
            }
        }
        if !retired.is_empty() {
            let open = self.memory_show_retired;
            let count = retired.len();
            let count = if count == 1 {
                "1 entry".to_string()
            } else {
                format!("{count} entries")
            };
            body = body.child(
                folded(
                    "memory-retired-toggle",
                    open,
                    count,
                    "replaced or forgotten.",
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory_show_retired = !this.memory_show_retired;
                    cx.notify();
                })),
            );
            if open {
                body = body.children(
                    retired
                        .iter()
                        .map(|entry| self.render_memory_entry(entry, cx)),
                );
            }
        }

        // The digest: what is kept, by whom it is about, then whether
        // any of it needs a person.
        let entries = |count: usize| {
            if count == 1 {
                "1 entry".to_string()
            } else {
                format!("{count} entries")
            }
        };
        let summary = match (about_project, about_you) {
            (0, 0) => String::new(),
            (project, 0) => format!("{} about this project.", entries(project)),
            (0, you) => format!("{} about you.", entries(you)),
            (project, you) => {
                format!("{} about this project, {you} about you.", entries(project))
            }
        };
        // Green is what needs nothing, which is all the store knows: it
        // keeps no record of when an entry was last checked.
        let settled = (!current.is_empty()).then(|| {
            let quiet = current.len() - needs_look.len();
            let fine = match (quiet, needs_look.len()) {
                (_, 0) => "Nothing needs you.".to_string(),
                (0, _) => String::new(),
                (1, _) => "1 needs nothing from you.".to_string(),
                (quiet, _) => format!("{quiet} need nothing from you."),
            };
            let look = match needs_look.len() {
                0 => String::new(),
                1 => "1 needs a look.".to_string(),
                count => format!("{count} need a look."),
            };
            h_flex()
                .id("memory-digest")
                .test_support()
                .gap(px(4.))
                .when(!fine.is_empty(), |line| {
                    line.child(div().text_color(pal.pass).child(fine))
                })
                .when(!look.is_empty(), |line| line.child(look))
        });
        let header = v_flex()
            .flex_shrink_0()
            .px(px(PAD))
            .pt(px(22.))
            .pb(px(14.))
            .gap(px(7.))
            .border_b_1()
            .border_color(pal.ink_line)
            .child(
                h_flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .font_family(ink::SERIF)
                            .text_size(px(18.))
                            .line_height(relative(1.25))
                            .text_color(pal.ink_text)
                            .child("Memory"),
                    )
                    .child(
                        Button::new("memory-close")
                            .icon(IconName::Close)
                            .xsmall()
                            .custom(pal.ink_button(false, cx))
                            .text_color(pal.ink_muted)
                            .tooltip("Back to the chat")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.panel = Panel::None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .font_family(ink::SANS)
                    .text_size(px(12.))
                    .line_height(relative(1.6))
                    .text_color(pal.ink_muted)
                    .when(!summary.is_empty(), |digest| digest.child(summary))
                    .children(settled),
            );
        let footer = self.memory_store.as_ref().map(|store| {
            let folder = store.root(gertie_core::Tier::Project);
            let shown = folder
                .strip_prefix(&self.workspace_root)
                .map(|inside| inside.display().to_string())
                .unwrap_or_else(|_| tildify(&folder));
            let words = "Kept as plain files in ";
            let code = words.len()..words.len() + shown.len() + 1;
            div()
                .flex_shrink_0()
                .px(px(PAD))
                .py(px(12.))
                .border_t_1()
                .border_color(pal.ink_line)
                .font_family(ink::SANS)
                .text_size(px(11.5))
                .text_color(pal.ink_faint)
                .child(
                    gpui_kit::StyledText::new(format!(
                        "{words}{shown}/ you can read and edit by hand."
                    ))
                    // Its own run, or the face doesn't reach it.
                    .with_highlights([(code.clone(), pal.ink_faint.into())])
                    .with_font_family_overrides([(code, ink::MONO.into())]),
                )
        });
        v_flex()
            .id("memory-panel")
            .test_support()
            .w(px(PANEL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(pal.ink)
            .border_l_1()
            .border_color(pal.ink_line)
            .text_color(pal.ink_text)
            .child(header)
            .child(
                div()
                    .id("memory-panel-rows")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .children(footer)
            .into_any_element()
    }

    /// The words side while the memory is open: what it is, in the
    /// conversation's place. The conversation waits behind it.
    pub(super) fn render_memory_words(&self, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let words = |text: &'static str| {
            div()
                .font_family(ink::SERIF)
                .text_size(px(15.5))
                .line_height(relative(1.72))
                .text_color(pal.prose)
                .child(text)
        };
        v_flex()
            .id("memory-words")
            .test_support()
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.paper)
            .px(px(super::panes::WORDS_PAD))
            .pt(px(20.))
            .child(self.render_breadcrumb(cx))
            .child(
                div()
                    .pt(px(3.))
                    .font_family(ink::SERIF)
                    .text_size(px(27.))
                    .line_height(relative(1.25))
                    .text_color(pal.text)
                    .child("What Gertie remembers"),
            )
            .child(
                v_flex()
                    .pt(px(18.))
                    .gap(px(13.))
                    .child(words(
                        "Gertie reads these before it works here, and flags the ones whose \
                         cited files changed. Most of the time nothing needs you; when \
                         something does, it is at the top of the panel.",
                    ))
                    .child(words(
                        "An entry is a plain line in a plain file. You can read it, edit it, \
                         or delete it by hand, and the panel shows the same thing the files \
                         hold.",
                    )),
            )
            .into_any_element()
    }

    /// Opens an entry's words for editing, in its place.
    fn edit_memory(
        &mut self,
        id: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
        input.update(cx, |state, cx| state.focus(window, cx));
        self.memory_edit = Some((id, input));
        cx.notify();
    }

    /// "Keep as is" on an entry whose cited files changed: it holds as
    /// written, so its evidence is recorded again from the files now.
    fn confirm_memory(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        if let Err(error) = store.reverify_evidence(id) {
            self.push_notice(format!("memory: {id} not updated ({error})"), cx);
        }
        self.refresh_memory_rows();
        self.invalidate_grounding();
        if let Some(gone) = self.memory_drift.get(id) {
            self.push_notice(
                format!(
                    "memory: {id} still needs a look, {} is gone. Revise it or let it go.",
                    gone.join(", ")
                ),
                cx,
            );
        }
        cx.notify();
    }

    /// One memory: its words, where it came from, what's going on with
    /// it, and what you can do.
    fn render_memory_entry(
        &self,
        entry: &gertie_core::MemoryEntry,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pal = ink::palette(cx).on_ink();
        let id = entry.id.clone();
        let retired = entry.valid_until.is_some();
        let flagged = !entry.recheck.is_empty() && !retired;
        let drifted = !flagged && !retired && self.memory_drift.contains_key(&entry.id);
        let text_of = |other: &str| {
            self.memory_rows
                .iter()
                .find(|row| row.id == other)
                .map(|row| clip_words(&row.text, 48))
                .unwrap_or_else(|| other.to_string())
        };

        // Where it came from, and what you've said about it.
        let mut meta = vec![self.memory_origin(entry)];
        if entry.helpful > 0 {
            meta.push(format!("marked true {}×", entry.helpful));
        }
        if entry.harmful > 0 {
            meta.push(format!("marked wrong {}×", entry.harmful));
        }
        if let Some(until) = entry.valid_until.as_deref() {
            meta.push(format!("retired {}", short_date(until)));
        }
        let meta = meta
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");

        // How it relates to others, in their words, not their ids.
        let mut structure = Vec::new();
        let chain = memory_chain(&self.memory_rows, &entry.id);
        if let Some(last) = chain.last() {
            structure.push(format!("Replaced by: {}", text_of(last)));
        }
        for link in &entry.links {
            structure.push(format!(
                "{}: {}",
                link.relation.replace('_', " "),
                text_of(&link.to)
            ));
        }
        let drift = self.memory_drift.get(&entry.id).map(|changed| {
            let words = if changed.len() == 1 {
                "Its cited file changed: "
            } else {
                "Its cited files changed: "
            };
            let files = changed.join(", ");
            let range = words.len()..words.len() + files.len();
            gpui_kit::StyledText::new(format!("{words}{files}"))
                .with_highlights([(
                    range.clone(),
                    gpui_kit::HighlightStyle {
                        color: Some(pal.cite),
                        ..Default::default()
                    },
                )])
                .with_font_family_overrides([(range, ink::MONO.into())])
        });

        let action = |name: String, label: &'static str, tip: &'static str| {
            div()
                .id(SharedString::from(name))
                .test_support()
                .cursor_pointer()
                .text_color(pal.text_muted)
                .hover(|style| style.text_color(pal.text))
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .child(label)
        };
        let editing = self
            .memory_edit
            .as_ref()
            .filter(|(editing, _)| *editing == entry.id)
            .map(|(_, input)| input.clone());

        let words = match editing {
            Some(input) => v_flex()
                .gap_2()
                .on_action(
                    cx.listener(|this, _: &gpui_kit::component::input::Enter, _, cx| {
                        this.save_memory_edit(cx);
                    }),
                )
                .child(Input::new(&input).small().w_full())
                .child(
                    h_flex()
                        .gap_3()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .child(
                            action(
                                format!("memory-panel-save-{id}"),
                                "save",
                                "Keep these words",
                            )
                            .text_color(pal.text)
                            .on_click(cx.listener(|this, _, _, cx| this.save_memory_edit(cx))),
                        )
                        .child(
                            action(
                                format!("memory-panel-cancel-{id}"),
                                "cancel",
                                "Leave it as it was",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.memory_edit = None;
                                cx.notify();
                            })),
                        ),
                )
                .into_any_element(),
            None => div()
                .font_family(ink::SANS)
                .text_size(px(13.))
                .line_height(relative(1.55))
                .text_color(if retired {
                    pal.ink_faint
                } else {
                    pal.ink_label
                })
                .when(retired, |text| text.line_through())
                .child(entry.text.clone())
                .into_any_element(),
        };

        let flag = flagged.then(|| {
            let walk = gertie_core::correction_walk(&self.memory_rows, &entry.id)
                .iter()
                .map(|step| step.sentence())
                .collect::<Vec<_>>()
                .join(" ");
            div()
                .font_family(ink::SANS)
                .text_size(px(11.5))
                .line_height(relative(1.5))
                .text_color(pal.ink_muted)
                .child(format!("Something it rests on was corrected. {walk}"))
        });
        // An entry that needs a look asks one question with three
        // answers, the same three whatever flagged it.
        let answers = ((flagged || drifted) && self.memory_edit.is_none()).then(|| {
            h_flex()
                .gap(px(9.))
                .pt(px(5.))
                .child(
                    ink::ink_quiet_button(
                        Button::new(SharedString::from(format!("memory-revise-{id}"))),
                        true,
                        cx,
                    )
                    .label("Revise")
                    .tooltip("Change its words to what is true now")
                    .on_click(cx.listener({
                        let id = id.clone();
                        let text = entry.text.clone();
                        move |this, _, window, cx| {
                            this.edit_memory(id.clone(), text.clone(), window, cx)
                        }
                    })),
                )
                .child(
                    ink::ink_quiet_button(
                        Button::new(SharedString::from(format!("memory-keep-{id}"))),
                        false,
                        cx,
                    )
                    .label("Keep as is")
                    .tooltip("It's still true: clear the flag")
                    .on_click(cx.listener({
                        let id = id.clone();
                        move |this, _, _, cx| {
                            if flagged {
                                this.settle_recheck(id.clone(), true, cx)
                            } else {
                                this.confirm_memory(&id, cx)
                            }
                        }
                    })),
                )
                .child(
                    ink::ink_quiet_button(
                        Button::new(SharedString::from(format!("memory-archive-{id}"))),
                        false,
                        cx,
                    )
                    .label("Let it go")
                    .bg(gpui_kit::transparent_black())
                    .border_color(gpui_kit::transparent_black())
                    .text_color(pal.ink_faint)
                    .tooltip("Stop recalling it (the line stays in the file's history)")
                    .on_click(cx.listener({
                        let id = id.clone();
                        move |this, _, _, cx| {
                            if flagged {
                                this.settle_recheck(id.clone(), false, cx)
                            } else {
                                this.forget_memory(id.clone(), cx)
                            }
                        }
                    })),
                )
        });

        let plain = !retired && !flagged && !drifted;
        let actions = (plain && self.memory_edit.is_none()).then(|| {
            h_flex()
                .gap_4()
                .font_family(ink::SANS)
                .text_size(px(12.))
                .child(
                    action(
                        format!("memory-vote-up-{id}"),
                        "still true",
                        "Counts in its favor: recalled more readily, and kept by the weekly cleanup",
                    )
                    .on_click(cx.listener({
                        let id = id.clone();
                        move |this, _, _, cx| {
                            this.vote_memory(id.clone(), true, cx);
                            cx.notify();
                        }
                    })),
                )
                .child(
                    action(
                        format!("memory-vote-down-{id}"),
                        "wrong",
                        "Counts against it: recalled less, and enough of these and the cleanup drops it",
                    )
                    .on_click(cx.listener({
                        let id = id.clone();
                        move |this, _, _, cx| {
                            this.vote_memory(id.clone(), false, cx);
                            cx.notify();
                        }
                    })),
                )
                .child(
                    action(format!("memory-panel-edit-{id}"), "edit", "Change its words")
                        .on_click(cx.listener({
                            let id = id.clone();
                            let text = entry.text.clone();
                            move |this, _, window, cx| {
                                this.edit_memory(id.clone(), text.clone(), window, cx)
                            }
                        })),
                )
                .child(
                    action(
                        format!("memory-panel-forget-{id}"),
                        "forget",
                        "Stop recalling it now (the line stays in the file's history)",
                    )
                    .on_click(cx.listener({
                        let id = id.clone();
                        move |this, _, _, cx| this.forget_memory(id.clone(), cx)
                    })),
                )
        });

        v_flex()
            .id(SharedString::from(format!("memory-row-{id}")))
            .test_support()
            .w_full()
            .gap(px(8.))
            .map(|row| {
                if flagged || drifted {
                    // A card, its left edge amber: it waits on you. The edge
                    // is a piece behind the card, so it bends with its
                    // corners; a child would be clipped square.
                    row.relative()
                        .px(px(16.))
                        .py(px(14.))
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(20.))
                                .rounded_l(px(10.))
                                .bg(pal.wait),
                        )
                        .child(
                            div()
                                .absolute()
                                .left(px(2.))
                                .right_0()
                                .top_0()
                                .bottom_0()
                                .rounded(px(10.))
                                .border_1()
                                .border_color(pal.edge)
                                .bg(pal.ink_card),
                        )
                } else {
                    row.gap(px(6.))
                        .pb(px(12.))
                        .border_b_1()
                        .border_color(pal.ink_line)
                }
            })
            .child(words)
            .when(!meta.is_empty() && plain, |row| {
                row.child(
                    div()
                        .font_family(ink::MONO)
                        .text_size(px(11.))
                        .text_color(pal.ink_faint)
                        .child(meta),
                )
            })
            .when(!structure.is_empty(), |row| {
                row.child(
                    div()
                        .id(SharedString::from(format!("memory-structure-{id}")))
                        .test_support()
                        .font_family(ink::SANS)
                        .text_size(px(12.))
                        .line_height(relative(1.5))
                        .text_color(pal.text_muted)
                        .child(structure.join(" · ")),
                )
            })
            .when_some(drift, |row, drift| {
                row.child(
                    div()
                        .id(SharedString::from(format!("memory-drift-{id}")))
                        .test_support()
                        .font_family(ink::SANS)
                        .text_size(px(11.5))
                        .line_height(relative(1.5))
                        .text_color(pal.ink_muted)
                        .child(drift),
                )
            })
            .children(flag)
            .children(answers)
            .children(actions)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_files_read_as_headings_and_dates_as_words() {
        assert_eq!(topic_title("build-and-test.md"), "Build and test");
        assert_eq!(topic_title("gotchas.md"), "Gotchas");
        assert_eq!(short_date("2026-11-28"), "Nov 28");
        assert_eq!(short_date("someday"), "someday");
    }
}
