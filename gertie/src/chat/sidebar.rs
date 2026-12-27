//! The session sidebar as its own module: the rows (active and
//! settled), the rename/delete/undo affordances, the utility buttons.
//! One `impl ChatView` block: no new types, the render body moved
//! whole (issue #16 step 3), the methods it calls stay on ChatView.

use super::*;
use crate::chat::status::ProjectAsk;

impl ChatView {
    /// Folds the sidebar to its rail (or back), persisted as one
    /// app-wide store flag: the sidebar is chrome, not session state.
    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let _ = self.store.set_store_flag(
            crate::chat::status::SIDEBAR_EXPANDED_FLAG,
            !self.sidebar_collapsed,
        );
        cx.notify();
    }

    /// The rail (#54, #105), the window's default edge: Gertie's mark,
    /// then the live chats (the one you're in, and any running, needing
    /// you or finished unseen, from every project), then one circle per
    /// project in its colour, and the utilities at the foot. A live chat
    /// opens on a click; a project opens its chat list.
    fn render_sidebar_rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let pal = crate::ink::palette(cx);
        let current_project = self.project_id();

        // The live chats: the current one first, then the ones that
        // need you, then running, then finished unseen.
        let mut live: Vec<(&gertie_core::SessionSummary, Live)> = self
            .sessions
            .iter()
            .filter_map(|summary| {
                let active = self.session_id == Some(summary.id);
                let mark = self.session_marks.get(&summary.id).copied();
                let asking = self.open_asks.iter().any(|ask| ask.session == summary.id);
                let state = if mark == Some(SessionMark::Limited)
                    || asking
                    || (active && self.waiting_on_human())
                {
                    Live::NeedsYou
                } else if mark == Some(SessionMark::Running) || (active && self.streaming) {
                    Live::Running
                } else if mark == Some(SessionMark::Unseen) {
                    Live::Unseen
                } else if active {
                    Live::Quiet
                } else {
                    return None;
                };
                Some((summary, state))
            })
            .collect();
        live.sort_by_key(|(summary, state)| (self.session_id != Some(summary.id), *state));
        live.truncate(LIVE_SHOWN);
        let live_marks = live.into_iter().map(|(summary, state)| {
            let session_id = summary.id;
            let stored_root = summary.workspace_root.clone();
            let active = self.session_id == Some(session_id);
            let project = self
                .projects
                .iter()
                .find(|project| Some(project.id) == summary.project_id)
                .map(|project| project.name.clone())
                .unwrap_or_else(|| "Other".to_string());
            let tip = format!("{} · {project}{}", summary.title, state.words());
            div()
                .id(SharedString::from(format!("rail-live-{}", session_id.0)))
                .test_support()
                .relative()
                .size(px(LIVE_SIZE))
                .flex_shrink_0()
                .rounded(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(11.5))
                .border_1()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .map(|chat| {
                    if active {
                        chat.bg(pal.square_on)
                            .border_color(pal.square_line)
                            .text_color(pal.text)
                    } else {
                        chat.bg(pal.square)
                            .border_color(gpui_kit::transparent_black())
                            .text_color(pal.text_muted)
                            .hover(|style| style.text_color(pal.text))
                    }
                })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.rail_popover = None;
                    if this.session_id != Some(session_id) {
                        this.open_chat(session_id, stored_root.clone(), window, cx);
                    }
                }))
                .child(chat_initial(&summary.title))
                // A dot in the one hue that says why: waiting on you, or
                // running where you can't see it.
                .when(
                    state == Live::NeedsYou || (!active && state != Live::Quiet),
                    |chat| {
                        chat.child(
                            div()
                                .absolute()
                                .top(px(-2.))
                                .right(px(-2.))
                                .size(px(10.))
                                .rounded_full()
                                .border_2()
                                .border_color(pal.rail)
                                .bg(match state {
                                    Live::NeedsYou => pal.wait,
                                    Live::Running => pal.live,
                                    _ => pal.text_muted,
                                }),
                        )
                    },
                )
        });

        let mut groups: Vec<(Option<i64>, String)> = self
            .projects
            .iter()
            .map(|project| (Some(project.id), project.name.clone()))
            .collect();
        groups.push((None, "Other".to_string()));
        // The open chat is the one lit square; its project is lit only
        // while there is no chat to light.
        let chat_shown = self
            .session_id
            .is_some_and(|id| self.sessions.iter().any(|summary| summary.id == id));
        let circles = groups.into_iter().filter_map(|(project, name)| {
            let count = self
                .sessions
                .iter()
                .filter(|summary| summary.project_id == project)
                .count();
            if count == 0 && project.is_none() {
                return None;
            }
            let current = current_project == project;
            let tip = format!("{name} · {count} chat{}", if count == 1 { "" } else { "s" });
            let id = SharedString::from(format!("rail-project-{}", project.unwrap_or(0)));
            Some(
                div()
                    .id(id)
                    .test_support()
                    .size(px(PROJECT_SIZE))
                    .flex_shrink_0()
                    .rounded(px(10.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .bg(pal.square)
                    .text_color(if project.is_some() {
                        pal.text_muted
                    } else {
                        pal.faint
                    })
                    .when(current && !chat_shown, |square| {
                        square
                            .bg(pal.square_on)
                            .border_color(pal.square_line)
                            .text_color(pal.text)
                    })
                    .hover(|style| style.text_color(pal.text))
                    // Not over its own open list.
                    .when(
                        !matches!(self.rail_popover, Some((open, _)) if open == project),
                        |square| {
                            square.tooltip(move |window, cx| {
                                Tooltip::new(tip.clone()).build(window, cx)
                            })
                        },
                    )
                    .on_click(
                        cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                            let y: f32 = event.position().y.into();
                            this.rail_popover = match this.rail_popover {
                                Some((open, _)) if open == project => None,
                                _ => Some((project, y)),
                            };
                            cx.notify();
                        }),
                    )
                    .child(initials(&name, true)),
            )
        });
        v_flex()
            .id("sidebar-rail")
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .items_center()
            .border_r_1()
            .border_color(pal.rail_line())
            .bg(pal.rail)
            .py(px(15.))
            .gap(px(9.))
            .key_context("Sidebar")
            .track_focus(&self.sidebar_focus)
            .child(
                div()
                    .id("sidebar-expand")
                    .cursor_pointer()
                    .tooltip(|window, cx| {
                        Tooltip::new("Gertie · open the sidebar").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                    .child(logo(30.))
                    .test_support(),
            )
            .child(
                rail_icon("rail-new-chat", IconName::Plus, "New chat", cx)
                    .mt(px(6.))
                    .size(px(34.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(pal.line)
                    .bg(pal.button)
                    .text_color(pal.text)
                    .on_click(cx.listener(|this, _, window, cx| this.new_session(window, cx))),
            )
            .child(
                v_flex()
                    .id("rail-projects")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_center()
                    .gap(px(9.))
                    // Room for a dot over the first square's corner.
                    .pt(px(3.))
                    .pb_2()
                    .overflow_y_scroll()
                    .children(live_marks)
                    .children(circles),
            )
            .child(
                rail_icon("rail-search", IconName::Search, "Search (Ctrl+K)", cx)
                    .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
            )
            .child(
                rail_icon("rail-settings", IconName::Settings, "Settings", cx)
                    .when(self.panel == Panel::Settings, |icon| {
                        icon.bg(pal.square_on).text_color(pal.text)
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx))),
            )
            .children(self.render_rail_popover(cx))
            .test_support()
            .into_any_element()
    }

    /// The project popover off the rail (#54): the project's chats,
    /// newest first (title, state, age), the newest twelve and the rest
    /// in Ctrl+K; a new chat filed there; the full sidebar a click away.
    fn render_rail_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (project, y) = self.rail_popover?;
        let pal = crate::ink::palette(cx);
        let name = match project {
            Some(id) => self.projects.iter().find(|p| p.id == id)?.name.clone(),
            None => "Other".to_string(),
        };
        let chats: Vec<&gertie_core::SessionSummary> = self
            .sessions
            .iter()
            .filter(|summary| summary.project_id == project && !summary.settled)
            .collect();
        const SHOWN: usize = 12;
        let more = chats.len().saturating_sub(SHOWN);
        let rows = chats
            .iter()
            .take(SHOWN)
            .map(|summary| {
                let session_id = summary.id;
                let stored_root = summary.workspace_root.clone();
                let mark = self.session_marks.get(&session_id).copied();
                let active = self.session_id == Some(session_id);
                let running = mark == Some(SessionMark::Running) || (active && self.streaming);
                let asks: Vec<&ProjectAsk> = self
                    .open_asks
                    .iter()
                    .filter(|ask| ask.session == session_id)
                    .collect();
                let needs_you = mark == Some(SessionMark::Limited)
                    || !asks.is_empty()
                    || (active && self.waiting_on_human());
                let unseen = mark == Some(SessionMark::Unseen);
                let state = div()
                    .size(px(8.))
                    .flex_shrink_0()
                    .rounded_full()
                    .map(|dot| {
                        if needs_you {
                            dot.bg(pal.wait)
                        } else if running {
                            dot.bg(pal.live)
                        } else if unseen {
                            dot.bg(pal.text_muted)
                        } else {
                            dot
                        }
                    });
                let row = h_flex()
                    .id(SharedString::from(format!("rail-chat-{}", session_id.0)))
                    .test_support()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(pal.square_on))
                    .hover(|row| row.bg(pal.square_on))
                    .child(state)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::ink::SANS)
                            .text_size(px(12.5))
                            .text_color(pal.text)
                            .child(summary.title.clone()),
                    )
                    .children(summary.idle_secs.map(|secs| {
                        div()
                            .flex_shrink_0()
                            .font_family(crate::ink::SANS)
                            .text_size(px(11.5))
                            .text_color(pal.text_muted)
                            .child(age_words(secs))
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.rail_popover = None;
                        this.open_chat(session_id, stored_root.clone(), window, cx);
                    }));
                // A waiting chat's asks under its row: a question answers
                // in place, through the owning chat's own card (the record
                // is the one a click there makes); an approval only says
                // what it wants, it is given in its own chat.
                let asks: Vec<AnyElement> = asks
                    .into_iter()
                    .map(|ask| self.render_rail_ask(ask, cx))
                    .collect();
                v_flex().child(row).children(asks)
            })
            .collect::<Vec<_>>();
        let top = (y - 28.).max(8.);
        let panel = v_flex()
            .id("rail-popover")
            .test_support()
            .occlude()
            .w(px(300.))
            .max_h(px(460.))
            .p_2()
            .gap_0p5()
            .rounded(px(14.))
            .border_1()
            .border_color(pal.line)
            .bg(pal.sheet)
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.rail_popover = None;
                cx.notify();
            }))
            .child(
                h_flex()
                    .px_2()
                    .pt_1()
                    .pb_2()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::ink::SERIF)
                            .text_size(px(15.))
                            .text_color(pal.text)
                            .child(name),
                    )
                    .child(
                        div()
                            .font_family(crate::ink::SANS)
                            .text_size(px(11.5))
                            .text_color(pal.text_muted)
                            .child(match chats.len() {
                                0 => "no open chats".to_string(),
                                1 => "1 chat".to_string(),
                                count => format!("{count} chats"),
                            }),
                    ),
            )
            .child(
                v_flex()
                    .id("rail-popover-chats")
                    .min_h_0()
                    .flex_shrink(1.)
                    .overflow_y_scroll()
                    .children(rows),
            )
            .when(more > 0, |panel| {
                panel.child(
                    div()
                        .px_2()
                        .py_1()
                        .font_family(crate::ink::SANS)
                        .text_size(px(11.5))
                        .text_color(pal.text_muted)
                        .child(format!("and {more} more in Ctrl+K")),
                )
            })
            .child(
                h_flex()
                    .mt_1()
                    .pt_2()
                    .px_1()
                    .gap_1()
                    .border_t_1()
                    .border_color(pal.line)
                    .when_some(project, |row, id| {
                        row.child(
                            Button::new("rail-popover-new")
                                .label("New chat here")
                                .icon(IconName::Plus)
                                .xsmall()
                                .ghost()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.rail_popover = None;
                                    this.new_chat_in(id, window, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("rail-popover-sidebar")
                            .label("Open the sidebar")
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rail_popover = None;
                                this.toggle_sidebar(cx);
                            })),
                    ),
            );
        Some(
            gpui_kit::deferred(
                gpui_kit::anchored()
                    .position(gpui_kit::point(px(RAIL_WIDTH + 8.), px(top)))
                    .snap_to_window_with_margin(px(8.))
                    .child(panel),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    /// One waiting ask under its chat's row in the rail popover.
    fn render_rail_ask(&self, ask: &ProjectAsk, cx: &mut Context<Self>) -> AnyElement {
        let pal = crate::ink::palette(cx);
        let who = if ask.worker { "a worker asks" } else { "asks" };
        let words = v_flex()
            .gap_0p5()
            .child(
                div()
                    .font_family(crate::ink::SANS)
                    .text_size(px(11.))
                    .text_color(pal.wait)
                    .child(if ask.is_question() {
                        who
                    } else {
                        "wants your OK"
                    }),
            )
            .child(
                div()
                    .font_family(crate::ink::SERIF)
                    .text_size(px(13.5))
                    .line_height(gpui_kit::relative(1.4))
                    .text_color(pal.text)
                    .child(ask.question.clone()),
            );
        let body = if ask.is_question() {
            let options = ask.options.iter().enumerate().map(|(index, option)| {
                let (session, id, answer) = (ask.session, ask.ask, option.clone());
                div()
                    .id(SharedString::from(format!(
                        "rail-answer-{}-{index}",
                        ask.ask
                    )))
                    .test_support()
                    .px_2p5()
                    .py(px(3.))
                    .rounded_full()
                    .border_1()
                    .border_color(pal.control)
                    .cursor_pointer()
                    .font_family(crate::ink::SANS)
                    .text_size(px(12.))
                    .text_color(pal.text)
                    .hover(|style| style.bg(pal.square_on))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if let Some(shell) = this.shell_ask.clone() {
                            shell(
                                ShellRequest::AnswerAsk {
                                    session,
                                    ask: id,
                                    answer: answer.clone(),
                                },
                                window,
                                cx,
                            );
                        }
                        cx.notify();
                    }))
                    .child(option.clone())
            });
            words
                .child(h_flex().pt_1().gap_1p5().flex_wrap().children(options))
                .into_any_element()
        } else {
            words
                .child(
                    div()
                        .font_family(crate::ink::SANS)
                        .text_size(px(11.5))
                        .text_color(pal.text_muted)
                        .child("open the chat to approve or deny"),
                )
                .into_any_element()
        };
        div()
            .id(SharedString::from(format!("rail-ask-{}", ask.ask)))
            .test_support()
            .ml(px(26.))
            .mr_2()
            .mb_1p5()
            .pl_2p5()
            .border_l_2()
            .border_color(pal.wait)
            .child(body)
            .into_any_element()
    }

    /// The sidebar column, whole: sessions scroll, the utility
    /// buttons stay put at the foot. A focus area (F6): the
    /// container tracks focus so the cycle can find it.
    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.sidebar_collapsed {
            return self.render_sidebar_rail(cx);
        }
        let visible = self.visible_sessions();
        let pal = crate::ink::palette(cx);

        // Session sidebar: sessions scroll, the utility
        // buttons stay put at the foot. A focus area (F6):
        // the container tracks focus so the cycle can find it.
        v_flex()
            .w(px(240.))
            .h_full()
            .flex_shrink_0()
            .key_context("Sidebar")
            .track_focus(&self.sidebar_focus)
            .border_r_1()
            .border_color(pal.rail_line())
            .bg(pal.rail)
            .font_family(crate::ink::SANS)
            .child(
                v_flex()
                    .id("session-sidebar")
                    .flex_1()
                    .min_h_0()
                    .pt(px(15.))
                    .px(px(10.))
                    .gap_0p5()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    // Who this is: the mark and the name, as in
                    // the launcher.
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .pl_1()
                            .pb(px(13.))
                            .items_center()
                            .child(logo(30.))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(15.))
                                    .font_family(crate::ink::SERIF)
                                    .text_color(pal.text)
                                    .child("Gertie"),
                            )
                            .child(
                                // The fold affordance, mirroring the
                                // status column's: same button, mirrored
                                // chevron, in the header where folds live.
                                Button::new("sidebar-collapse")
                                    .icon(IconName::ChevronLeft)
                                    .xsmall()
                                    .outline()
                                    .size(px(26.))
                                    .rounded(px(8.))
                                    .bg(pal.button)
                                    .border_color(pal.line)
                                    .text_color(pal.text_muted)
                                    .tooltip("Fold the sidebar")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)),
                                    ),
                            ),
                    )
                    .child(
                        sidebar_row("new-chat", IconName::Plus, "New chat", None, false, cx)
                            .border_1()
                            .border_color(pal.line)
                            .bg(pal.button)
                            .text_color(pal.text)
                            .tooltip(|window, cx| {
                                Tooltip::new("Start a new conversation").build(window, cx)
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_session(window, cx)),
                            )
                            .test_support(),
                    )
                    // A worktree chat: its own checkout of this
                    // repo, for parallel work that must not
                    // collide. Only where a shell can make one.
                    .when(self.shell_ask.is_some(), |col| {
                        col.child(
                            sidebar_row(
                                "new-worktree-chat",
                                IconName::GitBranchPlus,
                                "New worktree chat",
                                None,
                                false,
                                cx,
                            )
                            .tooltip(|window, cx| {
                                Tooltip::new(
                                    "A new chat in its own git worktree of this repo, \
                                     so parallel edits never collide",
                                )
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(ask) = this.shell_ask.clone() {
                                    let repo = this.repo_root();
                                    ask(ShellRequest::NewWorktreeChat { repo }, window, cx);
                                }
                            }))
                            .test_support(),
                        )
                    })
                    .children(self.grouped_rows(&visible, cx))
                    // The settled fold: put-down work, collapsed
                    // by default, findable, never in the way.
                    .when(visible.iter().any(|summary| summary.settled), |col| {
                        let count = visible.iter().filter(|summary| summary.settled).count();
                        col.child(
                            div()
                                .id("settled-fold")
                                .test_support()
                                .mt_2()
                                .px_2()
                                .h(px(26.))
                                .flex()
                                .items_center()
                                .gap_1()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(cx.theme().muted_foreground)
                                .hover(|row| row.text_color(cx.theme().foreground))
                                .child(
                                    Icon::new(if self.settled_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .with_size(px(12.)),
                                )
                                .child(div().text_size(px(11.)).child(format!("Settled ({count})")))
                                .tooltip(|window, cx| {
                                    Tooltip::new("Conversations put down, expand to bring one back")
                                        .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settled_open = !this.settled_open;
                                    cx.notify();
                                })),
                        )
                        .when(self.settled_open, |col| {
                            col.children(self.settled_session_rows(&visible, cx))
                        })
                    }),
            )
            .child(
                // The utilities: stacked at the
                // sidebar's foot, findable, never
                // in the way.
                v_flex()
                    .gap_0p5()
                    .px(px(10.))
                    .pt_2()
                    .pb(px(15.))
                    // The undo toast: sessions inside their
                    // five-second window, newest first. One
                    // line, one button, the whole mechanism.
                    .when(!self.pending_deletes.is_empty(), |util| {
                        let newest = self.pending_deletes.last().expect("non-empty just checked");
                        let older = self.pending_deletes.len() - 1;
                        util.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(if older > 0 {
                                            format!("deleted “{}” and {} more", newest.title, older)
                                        } else {
                                            format!("deleted “{}”", newest.title)
                                        }),
                                )
                                .child(
                                    Button::new("undo-delete")
                                        .label("Undo")
                                        .xsmall()
                                        .outline()
                                        .tooltip("Put it back (Ctrl+Z outside the composer)")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.undo_delete_clicked(cx)
                                        })),
                                ),
                        )
                    })
                    .child(
                        sidebar_row(
                            "search-history",
                            IconName::Search,
                            "Search",
                            Some("Ctrl+K"),
                            false,
                            cx,
                        )
                        .tooltip(|window, cx| {
                            Tooltip::new("Search every session").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx)))
                        .test_support(),
                    )
                    .child(
                        sidebar_row(
                            "toggle-settings",
                            IconName::Settings,
                            "Settings",
                            None,
                            self.panel == Panel::Settings,
                            cx,
                        )
                        .tooltip(|window, cx| {
                            Tooltip::new("Configuration, theme, and token totals").build(window, cx)
                        })
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)),
                        )
                        .test_support(),
                    ),
            )
            .into_any_element()
    }

    /// The active list: a header with the add-project button, then one
    /// group per project (its chats under a collapsible header) and an
    /// "Other" group for chats outside every project. With no projects
    /// the list is flat, as before projects existed.
    fn grouped_rows(
        &self,
        visible: &[gertie_core::SessionSummary],
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = vec![self.list_header(cx)];
        if self.creating_project {
            rows.push(
                h_flex()
                    .w_full()
                    .mt_1()
                    .child(Input::new(&self.rename_input).small())
                    .into_any_element(),
            );
        }
        let active: Vec<&gertie_core::SessionSummary> =
            visible.iter().filter(|summary| !summary.settled).collect();
        if self.projects.is_empty() {
            rows.extend(active.iter().map(|summary| self.session_row(summary, cx)));
            return rows;
        }
        let owner = |summary: &gertie_core::SessionSummary| {
            gertie_core::project_of(&self.projects, summary).map(|project| project.id)
        };
        for project in &self.projects {
            let chats: Vec<_> = active
                .iter()
                .filter(|summary| owner(summary) == Some(project.id))
                .collect();
            rows.push(self.project_header(project, chats.len(), cx));
            if !project.collapsed {
                rows.extend(chats.iter().map(|summary| {
                    div()
                        .pl(px(24.))
                        .child(self.session_row(summary, cx))
                        .into_any_element()
                }));
            }
        }
        let others: Vec<_> = active
            .iter()
            .filter(|summary| owner(summary).is_none())
            .collect();
        if !others.is_empty() {
            rows.push(self.other_header(others.len(), cx));
            if !self.other_collapsed {
                rows.extend(others.iter().map(|summary| {
                    div()
                        .pl(px(24.))
                        .child(self.session_row(summary, cx))
                        .into_any_element()
                }));
            }
        }
        rows
    }

    fn list_header(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .pl_2()
            .pt_4()
            .pb_1()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .text_size(px(11.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child(if self.projects.is_empty() {
                        "Chats"
                    } else {
                        "Projects"
                    }),
            )
            .child(
                Button::new("add-project")
                    .icon(IconName::FolderPlus)
                    .xsmall()
                    .ghost()
                    .tooltip("New project: a group to file conversations under")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.add_project_clicked(window, cx)),
                    ),
            )
            .into_any_element()
    }

    /// One project's header: the fold chevron, the name (the chat count
    /// while folded), a + for a new chat filed there, and on hover
    /// rename and remove.
    fn project_header(
        &self,
        project: &gertie_core::Project,
        chats: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = project.id;
        if self.renaming_project == Some(id) {
            return h_flex()
                .w_full()
                .mt_1()
                .child(Input::new(&self.rename_input).small())
                .into_any_element();
        }

        let group = SharedString::from(format!("project-row-{id}"));
        let hover_bg = cx.theme().foreground.opacity(0.06);
        let action = |name: String, icon: IconName, tip: &'static str| {
            Button::new(SharedString::from(name))
                .icon(icon)
                .xsmall()
                .ghost()
                .tooltip(tip)
        };
        div()
            .id(SharedString::from(format!("project-{id}")))
            .map(|row| takes_chats(row, Some(id), cx))
            .test_support()
            .group(group.clone())
            .w_full()
            .min_w_0()
            .h(px(34.))
            .mt_1()
            .pl(px(5.))
            .pr_1()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(9.))
            .cursor_pointer()
            .hover(move |row| row.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_project(id, cx)))
            .child(small_square(&project.name, false, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .child(project.name.clone()),
            )
            .when(project.collapsed && chats > 0, |row| {
                row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(cx.theme().muted_foreground)
                        .child(chats.to_string()),
                )
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .opacity(0.)
                    .group_hover(group, |actions| actions.opacity(1.))
                    .child(
                        action(
                            format!("project-rename-{id}"),
                            IconName::Pencil,
                            "Rename this project",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.start_project_rename(id, window, cx);
                            },
                        )),
                    )
                    .child(
                        action(
                            format!("project-remove-{id}"),
                            IconName::FolderMinus,
                            "Remove from the list (the folder and its chats stay)",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.remove_project_clicked(id, cx);
                        })),
                    ),
            )
            .child(
                action(
                    format!("project-new-{id}"),
                    IconName::Plus,
                    "New chat in this project",
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.new_chat_in(id, window, cx);
                })),
            )
            .into_any_element()
    }

    /// The "Other" group's header: chats not filed under any project.
    fn other_header(&self, chats: usize, cx: &mut Context<Self>) -> AnyElement {
        let hover_bg = cx.theme().foreground.opacity(0.06);
        div()
            .id("project-other")
            .map(|row| takes_chats(row, None, cx))
            .test_support()
            .w_full()
            .h(px(34.))
            .mt_1()
            .pl(px(5.))
            .pr_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(9.))
            .cursor_pointer()
            .hover(move |row| row.bg(hover_bg))
            .tooltip(|window, cx| Tooltip::new("Chats not in any project").build(window, cx))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_other(cx)))
            .child(small_square("Other", true, cx))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.5))
                    .text_color(cx.theme().muted_foreground)
                    .child("Other"),
            )
            .when(self.other_collapsed, |row| {
                row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(cx.theme().muted_foreground)
                        .child(chats.to_string()),
                )
            })
            .into_any_element()
    }
}

/// A chat on its way to a project (#30), and what follows the pointer.
#[derive(Clone)]
pub(crate) struct DraggedChat {
    pub session: SessionId,
    pub title: SharedString,
}

impl Render for DraggedChat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = crate::ink::palette(cx);
        div()
            .max_w(px(240.))
            .px(px(10.))
            .py(px(7.))
            .rounded(px(9.))
            .border_1()
            .border_color(pal.square_line)
            .bg(pal.square_on)
            .font_family(crate::ink::SANS)
            .text_size(px(12.5))
            .text_color(pal.text)
            .truncate()
            .child(self.title.clone())
    }
}

/// Makes a project's row the place to drop a chat: it is filed there,
/// or taken out of its project on "Other".
fn takes_chats(
    row: gpui_kit::Stateful<gpui_kit::Div>,
    project: Option<i64>,
    cx: &mut Context<ChatView>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let lit = crate::ink::palette(cx).live.opacity(0.14);
    row.drag_over::<DraggedChat>(move |row, _, _, _| row.bg(lit))
        .on_drop(cx.listener(move |this, chat: &DraggedChat, _, cx| {
            let filed = this
                .sessions
                .iter()
                .find(|summary| summary.id == chat.session)
                .and_then(|summary| summary.project_id);
            if filed != project {
                this.move_session(chat.session, project, cx);
            }
        }))
}

/// One icon on the rail: quiet until the pointer is on it, its name in
/// the tooltip.
fn rail_icon(
    id: &'static str,
    icon: IconName,
    tip: &'static str,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let pal = crate::ink::palette(cx);
    div()
        .id(id)
        .size(px(36.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(10.))
        .cursor_pointer()
        .text_color(pal.faint)
        .hover(move |icon| icon.bg(pal.square_on).text_color(pal.text))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .child(Icon::new(icon).with_size(px(15.)))
}

/// A chat's age in a few characters: "now", "5m", "3h", "2d", "6w".
pub(crate) fn age_words(secs: u64) -> String {
    match secs {
        0..60 => "now".to_string(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        86_400..1_209_600 => format!("{}d", secs / 86_400),
        _ => format!("{}w", secs / 604_800),
    }
}

/// The rail's width (#54).
pub(crate) const RAIL_WIDTH: f32 = 64.;
/// A live chat's square on the rail, and a project's circle.
const LIVE_SIZE: f32 = 36.;
const PROJECT_SIZE: f32 = 36.;
/// The most live chats the rail shows; the sidebar has the rest.
const LIVE_SHOWN: usize = 8;

/// A live chat's state on the rail (#105), in the order they stack.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Live {
    NeedsYou,
    Running,
    Unseen,
    /// The chat you're in, with nothing going on.
    Quiet,
}

impl Live {
    fn words(self) -> &'static str {
        match self {
            Live::NeedsYou => " · needs you",
            Live::Running => " · running",
            Live::Unseen => " · finished while you were away",
            Live::Quiet => "",
        }
    }
}

/// Two letters for a mark on the rail (#105). A project's name in parts
/// ("gertie-try") takes each part's first letter, "GT"; one word takes
/// its first two, "Ge". A chat's title always takes its first word's.
pub(crate) fn initials(name: &str, by_parts: bool) -> String {
    let parts: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    let Some(first) = parts.first() else {
        return "·".to_string();
    };
    if by_parts && let Some(second) = parts.get(1) {
        return [first, second]
            .iter()
            .filter_map(|part| part.chars().next())
            .flat_map(char::to_uppercase)
            .collect();
    }
    let mut chars = first.chars();
    chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(chars.next().into_iter().flat_map(char::to_lowercase))
        .collect()
}

/// A chat's square carries one letter, a project's two, so the rail
/// tells them apart without a rule between them.
pub(crate) fn chat_initial(title: &str) -> String {
    initials(title, false).chars().take(1).collect()
}

/// The rail's square, small, beside a project's name in the sidebar.
fn small_square(name: &str, quiet: bool, cx: &App) -> gpui_kit::Div {
    let pal = crate::ink::palette(cx);
    div()
        .flex_shrink_0()
        .size(px(24.))
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .bg(pal.square)
        .text_size(px(10.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(if quiet { pal.faint } else { pal.text_muted })
        .child(initials(name, true))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ages_read_in_a_few_characters() {
        assert_eq!(super::age_words(5), "now");
        assert_eq!(super::age_words(300), "5m");
        assert_eq!(super::age_words(7_200), "2h");
        assert_eq!(super::age_words(3 * 86_400), "3d");
        assert_eq!(super::age_words(30 * 86_400), "4w");
    }
}

#[cfg(test)]
mod rail_tests {
    /// #105: a project in parts takes each part's letter, one word its
    /// first two; a chat takes its first letter alone.
    #[test]
    fn a_project_has_two_letters_on_the_rail_and_a_chat_one() {
        assert_eq!(super::initials("gertie-try", true), "GT");
        assert_eq!(super::initials("gertie", true), "Ge");
        assert_eq!(super::chat_initial("step numbers as footnotes"), "S");
        assert_eq!(super::initials("x", false), "X");
        assert_eq!(super::initials("--", true), "·");
    }
}
