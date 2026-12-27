//! The home view (#62): what a new chat shows before its first message.
//! What waits on you, what runs, what you did last, and a place to say
//! what comes next.

use super::panes::small_face;
use super::slate_view::CardChat;
use super::*;
use crate::ink::{self, Palette, quiet_button};
use gertie_core::slate::Live;
use gpui_kit::FontWeight;

/// The column everything on it keeps to.
pub(crate) const HOME_WIDTH: f32 = 860.;
const RECENT: usize = 6;
/// Cards to a side before "more" takes over: the sidebar has them all.
const LIVE: usize = 4;

/// How many of the folder's memories need a look, and the folder.
type Looked = (std::path::PathBuf, usize);

#[derive(Default)]
pub(crate) struct Home {
    /// The next message starts in a worktree of its own.
    pub worktree: bool,
    /// Its worktree is being made: the message is on its way.
    pub leaving: bool,
    memory: Option<Looked>,
    git: Option<(std::path::PathBuf, bool)>,
}

fn number(count: usize) -> String {
    const WORDS: [&str; 10] = [
        "no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    WORDS
        .get(count)
        .map_or_else(|| count.to_string(), |word| word.to_string())
}

/// The headline and the line under it.
fn greeting(waiting: usize, running: usize, finished: usize, fresh: bool) -> (String, String) {
    let is = |count: usize| if count == 1 { "is" } else { "are" };
    let chats = |count: usize| if count == 1 { "chat" } else { "chats" };
    let sentence = |text: String| {
        let mut letters = text.chars();
        letters
            .next()
            .map(|first| first.to_uppercase().chain(letters).collect::<String>())
            .unwrap_or_default()
    };
    let done = (finished > 0).then(|| format!("{} finished today", number(finished)));
    let (headline, running) = match (waiting, running) {
        (0, 0) => ("Ready.".to_string(), None),
        (0, count) => (
            sentence(format!(
                "{} {} {} running.",
                number(count),
                chats(count),
                is(count)
            )),
            None,
        ),
        (count, running) => (
            sentence(format!(
                "{} {} {} waiting on you.",
                number(count),
                chats(count),
                is(count)
            )),
            (running > 0).then(|| format!("{} more {} running", number(running), is(running))),
        ),
    };
    let under = match (running, done) {
        (Some(running), Some(done)) => format!("{running}, and {done}."),
        (Some(one), None) | (None, Some(one)) => format!("{one}."),
        (None, None) if fresh => {
            "Ctrl+K finds anything you've ever asked; memory remembers what matters.".into()
        }
        (None, None) if waiting == 0 && headline == "Ready." => {
            "Ask, paste, or point me at a file.".into()
        }
        (None, None) => String::new(),
    };
    (headline, sentence(under))
}

/// "2h ago", "yesterday".
fn when(secs: u64) -> String {
    match secs / 86_400 {
        0 => issues_view::ago(secs),
        1 => "yesterday".into(),
        days @ 2..14 => format!("{days} days ago"),
        days => format!("{} weeks ago", days / 7),
    }
}

impl ChatView {
    /// A new chat, before its first message.
    pub(crate) fn shows_home(&self) -> bool {
        self.turns.is_empty()
            && !self.is_streaming()
            && !self.no_endpoint()
            && !self.endpoint_label.starts_with("config error")
    }

    /// Looks up what the view says about the folder, once per folder and
    /// off the frame.
    pub(crate) fn prepare_home(&mut self, cx: &mut Context<Self>) {
        if !self.shows_home() {
            // The next visit looks again.
            self.home.memory = None;
            return;
        }
        let root = self.repo_root();
        if self.home.git.as_ref().is_none_or(|(at, _)| *at != root) {
            let git = root.join(".git").exists();
            self.home.worktree &= git;
            self.home.git = Some((root, git));
        }
        let root = self.workspace_root.clone();
        if self.home.memory.as_ref().is_some_and(|(at, _)| *at == root) {
            return;
        }
        self.home.memory = Some((root.clone(), 0));
        let Some(store) = self.memory_store.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let look = cx
                .background_executor()
                .spawn(async move { store.need_a_look() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if look > 0
                    && let Some((at, count)) = &mut this.home.memory
                    && *at == root
                {
                    *count = look;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The first message goes out in a worktree of its own: the shell
    /// makes the chat, this view stays where it is until then.
    pub(crate) fn leave_home(
        &mut self,
        title: String,
        message: FirstMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ask) = self.shell_ask.clone() else {
            return;
        };
        self.home.leaving = true;
        let start = StartChat {
            repo: self.repo_root(),
            title,
            message,
            worktree: true,
            mode: Some(self.mode),
            project: self.pending_project,
            card: None,
            show: true,
        };
        ask(ShellRequest::Start(Box::new(start)), window, cx);
        cx.notify();
    }

    pub fn composer_text_for_test(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// No worktree: the message comes back to be sent another way.
    pub fn hand_back(&mut self, text: &str, cx: &mut Context<Self>) {
        self.home.leaving = false;
        let (input, handle, text) = (self.input.clone(), self.window_handle, text.to_string());
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                input.update(cx, |input, cx| input.set_value(text, window, cx));
            });
        });
        cx.notify();
    }

    fn live_chats(&self, live: Live) -> Vec<(SessionId, &CardChat)> {
        let mut chats: Vec<_> = self
            .board
            .chats
            .iter()
            .filter(|(session, chat)| chat.live == Some(live) && Some(**session) != self.session_id)
            .map(|(session, chat)| (*session, chat))
            .collect();
        chats.sort_by_key(|(session, _)| std::cmp::Reverse(session.0));
        chats
    }

    /// What a quiet chat beside the Slate says it is doing.
    pub(crate) fn watching_words(&self) -> Option<String> {
        let count = self.live_chats(Live::Waiting).len() + self.live_chats(Live::Running).len();
        let chats = if count == 1 { "chat" } else { "chats" };
        (self.slate_showing() && count > 0).then(|| format!("Watching {} {chats}", number(count)))
    }

    fn finished_today(&self) -> usize {
        self.sessions
            .iter()
            .filter(|chat| chat.today && !chat.limited && chat.ended.is_some())
            .filter(|chat| {
                self.board
                    .chats
                    .get(&chat.id)
                    .is_none_or(|card| card.live.is_none())
            })
            .count()
    }

    pub(crate) fn home_words(&self) -> (String, String) {
        if self.home.leaving {
            return (
                "Making it a worktree\u{2026}".into(),
                "The chat opens as soon as its checkout is there.".into(),
            );
        }
        greeting(
            self.live_chats(Live::Waiting).len(),
            self.live_chats(Live::Running).len(),
            self.finished_today(),
            self.sessions.is_empty(),
        )
    }

    /// The face and what it has to say, over the composer.
    pub(crate) fn render_home_head(&self, tall: bool, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let (headline, under) = self.home_words();
        h_flex()
            .id("home")
            .test_support()
            .flex_shrink_0()
            .w_full()
            .pt(px(if tall { 84. } else { 28. }))
            .pb(px(18.))
            .gap(px(18.))
            .items_center()
            .child(small_face(58., &self.seam_state(), pal))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(if self.words_tight { 21. } else { 27. }))
                            .line_height(gpui_kit::relative(1.35))
                            .text_color(pal.text)
                            .child(headline),
                    )
                    .when(!under.is_empty(), |words| {
                        words.child(
                            div()
                                .font_family(ink::SANS)
                                .text_size(px(13.))
                                .text_color(pal.text_muted)
                                .child(under),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The folder and "in a worktree", in the composer's row.
    pub(crate) fn render_home_chips(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let pal = ink::palette(cx);
        let chip = |id: &'static str| {
            h_flex()
                .id(id)
                .test_support()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .h(px(24.))
                .px(px(10.))
                .rounded_full()
                .border_1()
                .border_color(pal.line)
                .cursor_pointer()
                .font_family(ink::SANS)
                .text_size(px(11.5))
                .text_color(pal.text_muted)
                .hover(|chip| chip.text_color(pal.text))
        };
        let own = self.branch_naming.is_some();
        let on = self.home.worktree;
        let git = self.home.git.as_ref().is_some_and(|(_, git)| *git);
        let mut chips = vec![
            chip("home-folder")
                .font_family(ink::MONO)
                .text_size(px(11.))
                .when(own, |chip| {
                    chip.cursor_default()
                        .child(Icon::new(IconName::GitBranch).size(px(11.)))
                })
                .when(!own, |chip| {
                    chip.tooltip(|window, cx| {
                        Tooltip::new("Where it works. Click for another folder").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.switch_workspace(cx)))
                })
                .child(tildify(&self.workspace_root))
                .into_any_element(),
        ];
        if git && !own {
            chips.push(
                chip("home-worktree")
                    .when(on, |chip| chip.border_color(pal.live).text_color(pal.text))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if on {
                            "This chat gets a checkout of its own. Click to work in the folder"
                        } else {
                            "Click to give this chat a checkout of its own"
                        })
                        .build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.home.worktree = !this.home.worktree;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(IconName::GitBranch)
                            .size(px(11.))
                            .text_color(if on { pal.live } else { pal.text_muted }),
                    )
                    .child("in a worktree")
                    .into_any_element(),
            );
        }
        chips
    }

    /// What waits, what runs, and what came before, under the composer.
    pub(crate) fn render_home_lists(&self, cx: &mut Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let waiting = self.live_chats(Live::Waiting);
        let running = self.live_chats(Live::Running);
        let live: std::collections::HashSet<SessionId> = waiting
            .iter()
            .chain(&running)
            .map(|(session, _)| *session)
            .collect();
        let sides: Vec<AnyElement> = [
            ("Waiting on you", waiting, true),
            ("Running", running, false),
        ]
        .into_iter()
        .filter(|(_, chats, _)| !chats.is_empty())
        .map(|(name, chats, asks)| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(10.))
                .child(heading(name, pal))
                .children(
                    chats
                        .into_iter()
                        .take(LIVE)
                        .map(|(session, chat)| self.render_home_card(session, chat, asks, pal, cx))
                        .collect::<Vec<_>>(),
                )
                .into_any_element()
        })
        .collect();
        let recent: Vec<AnyElement> = self
            .sessions
            .iter()
            .filter(|chat| !chat.settled && !live.contains(&chat.id))
            .filter(|chat| {
                !self
                    .pending_deletes
                    .iter()
                    .any(|it| it.session_id == chat.id)
            })
            .take(RECENT)
            .map(|chat| self.render_recent(chat, pal, cx))
            .collect();
        let narrow = self.words_tight;
        v_flex()
            .id("home-lists")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .font_family(ink::SANS)
            .pt(px(12.))
            .pb(px(28.))
            .gap(px(30.))
            .when(!sides.is_empty(), |lists| {
                lists.child(if narrow {
                    v_flex().gap(px(18.)).children(sides)
                } else {
                    h_flex().items_start().gap(px(18.)).children(sides)
                })
            })
            .when(!recent.is_empty(), |lists| {
                lists.child(
                    v_flex()
                        .gap(px(4.))
                        .child(heading("Recent", pal))
                        .children(recent),
                )
            })
            .child(self.render_home_foot(pal, cx))
            .into_any_element()
    }

    fn render_home_card(
        &self,
        session: SessionId,
        chat: &CardChat,
        asks: bool,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let words = match chat.plan {
            Some((done, all)) if !asks && !chat.words.is_empty() => {
                format!("{}, {done} of {all} done", chat.words)
            }
            _ => chat.words.clone(),
        };
        let open = cx.listener(move |this, _, window, cx| {
            let root = this.store.session_workspace(session);
            this.open_chat(session, root, window, cx);
        });
        h_flex()
            .w_full()
            .min_w_0()
            .gap(px(14.))
            .items_center()
            .px(px(16.))
            .py(px(14.))
            .rounded(px(11.))
            .border_1()
            .border_color(if asks {
                pal.wait.opacity(0.35)
            } else {
                pal.line
            })
            .bg(pal.card)
            .child(small_face(34., &chat.seam, pal))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(pal.text)
                            .child(chat.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(pal.text_muted)
                            .child(words),
                    ),
            )
            .child(
                quiet_button(
                    Button::new(SharedString::from(format!("home-open-{}", session.0))),
                    asks,
                    cx,
                )
                .label(if asks { "Answer" } else { "Open" })
                .on_click(open),
            )
            .into_any_element()
    }

    fn render_recent(
        &self,
        chat: &gertie_core::SessionSummary,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (session, root) = (chat.id, chat.workspace_root.clone());
        let project = chat
            .project_id
            .and_then(|id| self.projects.iter().find(|project| project.id == id))
            .map(|project| project.name.clone());
        let ended = if chat.limited {
            "paused".to_string()
        } else {
            chat.ended.clone().unwrap_or_default()
        };
        h_flex()
            .id(SharedString::from(format!("recent-{}", session.0)))
            .test_support()
            .w_full()
            .gap(px(12.))
            .py(px(11.))
            .items_baseline()
            .border_b_1()
            .border_color(pal.line)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_chat(session, root.clone(), window, cx)
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(10.))
                    .items_baseline()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(pal.text)
                            .child(chat.title.clone()),
                    )
                    .children(project.map(|project| {
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .text_color(pal.text_muted)
                            .child(project)
                    })),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .text_color(pal.text_muted)
                    .child(ended),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .w(px(78.))
                    .justify_end()
                    .font_family(ink::MONO)
                    .text_size(px(11.))
                    .text_color(pal.faint)
                    .child(chat.idle_secs.map(when).unwrap_or_default()),
            )
            .into_any_element()
    }

    fn render_home_foot(&self, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let look = self.home.memory.as_ref().map_or(0, |(_, count)| *count);
        let folder = self
            .repo_root()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let to_do = match (self.slate_count(), self.slate_to_do()) {
            (0, _) => "nothing on it yet".to_string(),
            (_, 0) => "nothing to do".into(),
            (_, count) => format!("{count} to do"),
        };
        let link = |id: &'static str, words: String| {
            div()
                .id(id)
                .test_support()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|link| link.text_color(pal.text))
                .child(words)
        };
        h_flex()
            .w_full()
            .gap(px(10.))
            .items_center()
            .text_size(px(12.))
            .text_color(pal.text_muted)
            .when(look > 0, |foot| {
                foot.child(div().size(px(6.)).rounded_full().bg(pal.wait))
                    .child(if look == 1 {
                        "1 memory cites files that have changed".to_string()
                    } else {
                        format!("{look} memories cite files that have changed")
                    })
                    .child(
                        link("home-memory", "Have a look".into())
                            .ml(px(4.))
                            .text_color(pal.text)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.panel != Panel::Memory {
                                    this.toggle_memory(cx);
                                }
                            })),
                    )
            })
            .child(div().flex_1())
            .child(
                link("home-slate", format!("{folder}'s Slate: {to_do}"))
                    .on_click(cx.listener(|this, _, _, cx| this.show_slate(cx))),
            )
            .into_any_element()
    }
}

fn heading(name: &'static str, pal: Palette) -> gpui_kit::Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(pal.text_muted)
        .child(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_greeting_leads_with_what_waits() {
        let said = |waiting, running, finished| greeting(waiting, running, finished, false);
        assert_eq!(
            said(1, 1, 1),
            (
                "One chat is waiting on you.".into(),
                "One more is running, and one finished today.".into()
            )
        );
        assert_eq!(
            said(2, 0, 0),
            ("Two chats are waiting on you.".into(), "".into())
        );
        assert_eq!(
            said(0, 3, 2),
            (
                "Three chats are running.".into(),
                "Two finished today.".into()
            )
        );
        assert_eq!(
            said(0, 0, 0),
            ("Ready.".into(), "Ask, paste, or point me at a file.".into())
        );
        assert_eq!(said(0, 0, 12).1, "12 finished today.");
    }
}
