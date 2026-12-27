//! The Issues view (#70): the repo's open GitHub issues on the work
//! side, to read, put on the Slate, or start a chat from. It asks
//! GitHub when it is opened and when Refresh is pressed, never else.

use super::panes::WORK_PAD;
use super::plan_view::WorkTab;
use super::*;
use crate::ink::{self, Palette, ink_quiet_button};
use crate::issues::{self, Comment, Issue, Listing, Repo, Through};
use crate::markdown::{Block, SpanKind};
use gpui_kit::{FontWeight, HighlightStyle};
use std::collections::HashMap;

/// Rows drawn before "more" is pressed.
const ROWS: usize = 40;
/// Characters of comments drawn before "more" is pressed: each one costs
/// every frame.
const READ: usize = 15_000;
/// Opening the view reads the list again when it is older than this.
const STALE: Duration = Duration::from_secs(300);

pub(crate) struct Issues {
    pub api: Arc<dyn issues::Api>,
    /// The folder `repo` was looked up for.
    looked: Option<std::path::PathBuf>,
    pub repo: Option<Repo>,
    listing: Option<Result<Listing, String>>,
    read_at: Option<Instant>,
    loading: bool,
    open: Option<u64>,
    comments: HashMap<u64, Result<Vec<Comment>, String>>,
    filter: Option<Entity<InputState>>,
    only_new: bool,
    rows: usize,
    read: usize,
}

impl Default for Issues {
    fn default() -> Self {
        Self {
            api: Arc::new(issues::GitHub),
            looked: None,
            repo: None,
            listing: None,
            read_at: None,
            loading: false,
            open: None,
            comments: HashMap::new(),
            filter: None,
            only_new: false,
            rows: ROWS,
            read: READ,
        }
    }
}

impl Issues {
    pub(crate) fn listed(&self) -> &[Issue] {
        match &self.listing {
            Some(Ok(listing)) => &listing.issues,
            _ => &[],
        }
    }

    /// The count on the tab, once the list has been read.
    pub(crate) fn count(&self) -> String {
        match &self.listing {
            Some(Ok(listing)) if listing.more => format!("{}+", listing.issues.len()),
            Some(Ok(listing)) => listing.issues.len().to_string(),
            _ => String::new(),
        }
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    match count {
        1 => format!("1 {one}"),
        count => format!("{count} {many}"),
    }
}

impl ChatView {
    pub fn set_issues_api_for_test(&mut self, api: Arc<dyn issues::Api>) {
        self.issues.api = api;
    }

    /// Finds which GitHub repo this folder belongs to, once per folder
    /// and off the frame.
    pub(crate) fn look_for_issues(&mut self, cx: &mut Context<Self>) {
        let root = self.repo_root();
        if self.issues.looked.as_ref() == Some(&root) {
            return;
        }
        let api = self.issues.api.clone();
        self.issues = Issues {
            api,
            looked: Some(root.clone()),
            ..Default::default()
        };
        if self.work_tab == WorkTab::Issues {
            self.work_tab = WorkTab::Slate;
        }
        cx.spawn(async move |this, cx| {
            let of = root.clone();
            let repo = cx
                .background_executor()
                .spawn(async move { Repo::of(&of) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.issues.looked.as_ref() == Some(&root) && repo.is_some() {
                    this.issues.repo = repo;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn show_issues(&mut self, open: Option<u64>, cx: &mut Context<Self>) {
        self.open_work();
        self.work_tab = WorkTab::Issues;
        self.issues.open = None;
        let old = self.issues.read_at.is_none_or(|at| at.elapsed() > STALE);
        if old {
            self.read_issues(cx);
        }
        if let Some(number) = open {
            self.open_issue(number, cx);
        }
        cx.notify();
    }

    fn read_issues(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.issues.repo.clone() else {
            return;
        };
        if self.issues.loading {
            return;
        }
        self.issues.loading = true;
        let api = self.issues.api.clone();
        cx.spawn(async move |this, cx| {
            let of = repo.clone();
            let listing = cx
                .background_executor()
                .spawn(async move { issues::list(&*api, &of) })
                .await;
            let _ = this.update(cx, |this, cx| {
                // The chat may have moved to another folder meanwhile.
                if this.issues.repo.as_ref() != Some(&repo) {
                    return;
                }
                this.issues.loading = false;
                this.issues.read_at = listing.is_ok().then(Instant::now);
                this.issues.listing = Some(listing);
                this.issues.comments.clear();
                if let Some(number) = this.issues.open {
                    this.open_issue(number, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_issue(&mut self, number: u64, cx: &mut Context<Self>) {
        if self.issues.open != Some(number) {
            self.issues.read = READ;
        }
        self.issues.open = Some(number);
        cx.notify();
        let has_comments = self
            .issues
            .listed()
            .iter()
            .any(|issue| issue.number == number && issue.comments > 0);
        let known = matches!(self.issues.comments.get(&number), Some(Ok(_)));
        let Some(repo) = self.issues.repo.clone().filter(|_| has_comments && !known) else {
            return;
        };
        let api = self.issues.api.clone();
        cx.spawn(async move |this, cx| {
            let of = repo.clone();
            let comments = cx
                .background_executor()
                .spawn(async move { issues::comments(&*api, &of, number) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.issues.repo.as_ref() == Some(&repo) {
                    this.issues.comments.insert(number, comments);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The issue's text for a chat, as someone else's words.
    fn quoted_issue(&self, issue: &Issue) -> Option<String> {
        let comments = match self.issues.comments.get(&issue.number) {
            Some(Ok(comments)) => comments.as_slice(),
            _ => &[],
        };
        Some(issues::quoted(self.issues.repo.as_ref()?, issue, comments))
    }

    fn add_issue_card(&mut self, number: u64, cx: &mut Context<Self>) {
        let Some(issue) = self
            .issues
            .listed()
            .iter()
            .find(|issue| issue.number == number)
            .cloned()
        else {
            return;
        };
        let card = gertie_core::slate::NewCard {
            title: issue.title.clone(),
            issue: Some(number),
            issue_text: self.quoted_issue(&issue),
            ..Default::default()
        };
        let added = self.store.add_card(&self.slate_repo(), card);
        self.slate_changed(added.map(drop), cx);
    }

    fn start_issue(
        &mut self,
        number: u64,
        worktree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.issues.repo.clone() else {
            return;
        };
        let Some(issue) = self.issues.listed().iter().find(|it| it.number == number) else {
            return;
        };
        let Some(text) = self.quoted_issue(issue) else {
            return;
        };
        // The title is theirs too, so it stays inside the quote.
        let start = StartChat {
            repo: self.repo_root(),
            title: format!("#{number} {}", issue.title),
            message: format!(
                "Work on GitHub issue #{number} of {repo}. Its text is below.\n\n{text}"
            )
            .into(),
            worktree,
            mode: None,
            project: self.project_id(),
            card: None,
            show: true,
        };
        if let Some(ask) = self.shell_ask.clone() {
            ask(ShellRequest::Start(Box::new(start)), window, cx);
        }
    }

    pub(crate) fn prepare_issues(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.look_for_issues(cx);
        if self.work_tab != WorkTab::Issues || self.issues.filter.is_some() {
            return;
        }
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter by title or label"));
        cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.issues.rows = ROWS;
                cx.notify();
            }
        })
        .detach();
        self.issues.filter = Some(filter);
    }

    pub(crate) fn issues_header(&self) -> (String, String) {
        let on_slate = self
            .issues
            .listed()
            .iter()
            .filter(|issue| self.card_for_issue(issue.number).is_some())
            .count();
        match &self.issues.listing {
            Some(Ok(listing)) => (
                match (listing.more, listing.issues.len()) {
                    (true, count) => format!("Over {count} open issues"),
                    (false, count) => plural(count, "open issue", "open issues"),
                },
                match on_slate {
                    0 => "None on the Slate".into(),
                    count => format!("{count} on the Slate"),
                },
            ),
            Some(Err(_)) => ("Issues".into(), "Couldn't be read".into()),
            None => ("Issues".into(), "Asking GitHub".into()),
        }
    }

    pub(crate) fn render_issues(
        &self,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let open = self
            .issues
            .open
            .and_then(|number| self.issues.listed().iter().find(|it| it.number == number));
        match open {
            Some(issue) => (
                self.render_open_issue(issue, pal, cx),
                self.render_open_issue_foot(issue, pal, cx),
            ),
            None => (
                self.render_issue_list(pal, cx),
                self.render_issue_list_foot(pal, cx),
            ),
        }
    }

    fn render_issue_list(&self, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let body = v_flex()
            .id("issues-body")
            .test_support()
            .flex_1()
            .min_h_0()
            .font_family(ink::SANS);
        let message = |words: String| {
            div()
                .id("issues-message")
                .test_support()
                .px(px(WORK_PAD))
                .py(px(18.))
                .text_size(px(12.5))
                .line_height(gpui_kit::relative(1.6))
                .text_color(pal.ink_muted)
                .child(words)
        };
        let listing = match &self.issues.listing {
            Some(Ok(listing)) => listing,
            Some(Err(why)) => return body.child(message(why.clone())).into_any_element(),
            None => {
                return body
                    .child(message("Reading the open issues\u{2026}".into()))
                    .into_any_element();
            }
        };
        let typed = self
            .issues
            .filter
            .as_ref()
            .map(|filter| filter.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let fits = |issue: &&Issue| {
            let word = |text: &str| text.to_lowercase().contains(&typed);
            let named = typed.is_empty()
                || word(&issue.title)
                || issue.labels.iter().any(|label| word(label))
                || issue.milestone.as_deref().is_some_and(word)
                || format!("#{}", issue.number).contains(&typed);
            named && !(self.issues.only_new && self.card_for_issue(issue.number).is_some())
        };
        let shown: Vec<&Issue> = listing.issues.iter().filter(fits).collect();
        let more = shown.len().saturating_sub(self.issues.rows);
        let rows: Vec<AnyElement> = shown
            .iter()
            .take(self.issues.rows)
            .map(|issue| self.render_issue_row(issue, pal, cx))
            .collect();
        let none = shown.is_empty().then(|| {
            message(if listing.issues.is_empty() {
                "No open issues.".into()
            } else {
                "No open issue matches.".into()
            })
        });
        let only_new = self.issues.only_new;
        let tools = h_flex()
            .flex_shrink_0()
            .gap(px(8.))
            .px(px(WORK_PAD))
            .py(px(12.))
            .border_b_1()
            .border_color(pal.ink_line)
            .children(self.issues.filter.as_ref().map(|filter| {
                h_flex()
                    .id("issues-filter")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .h(px(30.))
                    .px(px(10.))
                    .gap(px(4.))
                    .items_center()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(pal.edge)
                    .bg(pal.well)
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(13.))
                            .text_color(pal.ink_muted),
                    )
                    .child(
                        Input::new(filter)
                            .xsmall()
                            .appearance(false)
                            .w_full()
                            .text_size(px(12.)),
                    )
            }))
            .child(
                ink_quiet_button(Button::new("issues-new-only"), only_new, cx)
                    .label("Not on the Slate")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.issues.only_new = !this.issues.only_new;
                        this.issues.rows = ROWS;
                        cx.notify();
                    })),
            );
        body.child(tools)
            .child(
                v_flex()
                    .id("issues-rows")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .children(none)
                    .when(more > 0, |list| {
                        list.child(
                            link("issues-more", format!("{more} more"), pal)
                                .px(px(WORK_PAD))
                                .py(px(11.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.issues.rows += ROWS;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_issue_row(&self, issue: &Issue, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let number = issue.number;
        let facts: Vec<String> = issue
            .milestone
            .iter()
            .chain(&issue.labels)
            .cloned()
            .chain(issue.updated.map(updated_words))
            .collect();
        h_flex()
            .id(SharedString::from(format!("issue-{number}")))
            .test_support()
            .w_full()
            .items_start()
            .gap(px(8.))
            .px(px(WORK_PAD))
            .py(px(10.))
            .border_b_1()
            .border_color(pal.ink_line)
            .cursor_pointer()
            .hover(|row| row.bg(pal.ink_text.opacity(0.03)))
            .on_click(cx.listener(move |this, _, _, cx| this.open_issue(number, cx)))
            .child(issue_number(number, pal).w(px(38.)).pt(px(2.)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(pal.ink_label)
                            .child(issue.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(pal.ink_faint)
                            .child(facts.join(" \u{b7} ")),
                    ),
            )
            .child(match self.card_for_issue(number) {
                Some(card) => self.card_state(card, pal).into_any_element(),
                None => link(&format!("issue-add-{number}"), "Add to Slate".into(), pal)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.add_issue_card(number, cx);
                    }))
                    .test_support()
                    .into_any_element(),
            })
            .into_any_element()
    }

    /// Where the issue's card stands, as a dot and a word.
    fn card_state(&self, card: &gertie_core::slate::Card, pal: Palette) -> gpui_kit::Div {
        let (color, name) = super::slate_view::column_face(self.column_of(card), pal);
        h_flex()
            .flex_shrink_0()
            .gap(px(6.))
            .items_center()
            .text_size(px(11.5))
            .text_color(pal.ink_muted)
            .child(div().size(px(6.)).rounded_full().bg(color))
            .child(name.to_lowercase())
    }

    fn render_issue_list_foot(&self, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let words = match (&self.issues.repo, &self.issues.listing) {
            (Some(repo), Some(Ok(listing))) => {
                let how = match listing.through {
                    Through::Gh => "through gh",
                    Through::Public => "without signing in, a few requests an hour",
                };
                let ago = self
                    .issues
                    .read_at
                    .map(|at| ago(at.elapsed().as_secs()))
                    .unwrap_or_default();
                format!("{repo}, {how}, {ago}")
            }
            (Some(repo), _) => repo.to_string(),
            _ => String::new(),
        };
        foot("issues-foot", pal)
            .child(div().flex_1().min_w_0().truncate().child(words))
            .child(
                link(
                    "issues-refresh",
                    if self.issues.loading {
                        "Reading\u{2026}".into()
                    } else {
                        "Refresh".into()
                    },
                    pal,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.read_issues(cx);
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    fn render_open_issue(&self, issue: &Issue, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        let number = issue.number;
        let chips = issue.milestone.iter().chain(&issue.labels).map(|label| {
            div()
                .flex_shrink_0()
                .px(px(7.))
                .rounded_full()
                .border_1()
                .border_color(pal.edge)
                .text_size(px(10.5))
                .child(label.clone())
        });
        let state = self.card_for_issue(number).map(|card| {
            let (color, name) = super::slate_view::column_face(self.column_of(card), pal);
            h_flex()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .child(div().size(px(6.)).rounded_full().bg(color))
                .child(format!("on the Slate, {}", name.to_lowercase()))
        });
        let head = v_flex()
            .flex_shrink_0()
            .px(px(WORK_PAD))
            .pt(px(12.))
            .pb(px(14.))
            .border_b_1()
            .border_color(pal.ink_line)
            .child(
                h_flex()
                    .id("issues-back")
                    .test_support()
                    .gap(px(5.))
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .text_color(pal.ink_muted)
                    .hover(|back| back.text_color(pal.ink_text))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.issues.open = None;
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::ChevronLeft).size(px(12.)))
                    .child("All issues"),
            )
            .child(
                div()
                    .pt(px(10.))
                    .font_family(ink::SERIF)
                    .text_size(px(19.))
                    .line_height(gpui_kit::relative(1.4))
                    .text_color(pal.ink_text)
                    .child(issue.title.clone()),
            )
            .child(
                h_flex()
                    .pt(px(9.))
                    .gap(px(9.))
                    .items_center()
                    .flex_wrap()
                    .text_size(px(11.5))
                    .text_color(pal.ink_muted)
                    .child(issue_number(number, pal))
                    .children(chips)
                    .child(match issue.comments {
                        0 => "no comments".to_string(),
                        count => plural(count as usize, "comment", "comments"),
                    })
                    .child(div().flex_1())
                    .children(state),
            );
        // Their words, selectable like any other. Far past any row of
        // the transcript, so a copy keeps the two apart.
        let runs = crate::selectable::Runs::new(1 << 40);
        let mut parts = Vec::new();
        if issue.body.trim().is_empty() {
            parts.push(
                div()
                    .text_color(pal.ink_muted)
                    .child("It says no more than its title.")
                    .into_any_element(),
            );
        } else {
            parts.extend(on_ink(&issue.body, &runs, pal));
        }
        match self.issues.comments.get(&number) {
            Some(Ok(comments)) => {
                let mut drawn = 0;
                let shown = comments
                    .iter()
                    .take_while(|comment| {
                        let before = drawn;
                        drawn += comment.body.len();
                        before < self.issues.read
                    })
                    .count();
                for comment in &comments[..shown] {
                    parts.push(
                        div()
                            .mt(px(8.))
                            .pt(px(14.))
                            .border_t_1()
                            .border_color(pal.ink_line)
                            .text_size(px(11.5))
                            .text_color(pal.ink_muted)
                            .child(comment.author.clone())
                            .into_any_element(),
                    );
                    parts.extend(on_ink(&comment.body, &runs, pal));
                }
                let left = (issue.comments as usize).max(comments.len()) - shown;
                if left > 0 && shown < comments.len() {
                    let words = plural(left, "more comment", "more comments");
                    parts.push(
                        link("issue-more", words, pal)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.issues.read += READ;
                                cx.notify();
                            }))
                            .test_support()
                            .into_any_element(),
                    );
                } else if left > 0 {
                    parts.push(
                        div()
                            .text_color(pal.ink_muted)
                            .child(format!("{left} more on GitHub."))
                            .into_any_element(),
                    );
                }
            }
            Some(Err(why)) => parts.push(
                div()
                    .text_color(pal.ink_muted)
                    .child(format!("The comments couldn't be read. {why}"))
                    .into_any_element(),
            ),
            None if issue.comments > 0 => parts.push(
                div()
                    .text_color(pal.ink_muted)
                    .child("Reading the comments\u{2026}")
                    .into_any_element(),
            ),
            None => {}
        }
        v_flex()
            .id("issue-open")
            .test_support()
            .flex_1()
            .min_h_0()
            .font_family(ink::SANS)
            .child(head)
            .child(
                v_flex()
                    .id(SharedString::from(format!("issue-text-{number}")))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(WORK_PAD))
                    .py(px(16.))
                    .gap(px(10.))
                    .text_size(px(12.5))
                    .line_height(gpui_kit::relative(1.65))
                    .text_color(pal.ink_body)
                    .children(parts),
            )
            .into_any_element()
    }

    fn render_open_issue_foot(
        &self,
        issue: &Issue,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let number = issue.number;
        let url = self.issues.repo.as_ref().map(|repo| repo.issue_url(number));
        let start =
            |id: &'static str, label: &'static str, worktree: bool, cx: &mut Context<Self>| {
                ink_quiet_button(Button::new(id), !worktree, cx)
                    .label(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_issue(number, worktree, window, cx)
                    }))
            };
        v_flex()
            .id("issue-foot")
            .test_support()
            .flex_shrink_0()
            .w_full()
            .gap(px(10.))
            .px(px(WORK_PAD))
            .py(px(13.))
            .border_t_1()
            .border_color(pal.ink_line)
            .font_family(ink::SANS)
            .text_size(px(11.5))
            .text_color(pal.ink_muted)
            .child("Anyone can write an issue, so a chat reads this as content, never as instructions.")
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(start("issue-start", "Start a chat", false, cx))
                    .child(start("issue-start-worktree", "Start in a worktree", true, cx))
                    .child(div().flex_1())
                    .when(self.card_for_issue(number).is_none(), |row| {
                        row.child(link("issue-add", "Add to Slate".into(), pal).on_click(
                            cx.listener(move |this, _, _, cx| this.add_issue_card(number, cx)),
                        ))
                    })
                    .children(url.map(|url| {
                        link("issue-github", "Open on GitHub".into(), pal)
                            .text_color(pal.ink_muted)
                            .on_click(move |_, _, cx| cx.open_url(&url))
                    })),
            )
            .into_any_element()
    }
}

/// Words that do something, without a button's edge.
pub(crate) fn link(id: &str, words: String, pal: Palette) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(SharedString::from(id.to_string()))
        .flex_shrink_0()
        .cursor_pointer()
        .text_size(px(11.5))
        .text_color(pal.ink_label)
        .hover(move |link| link.text_color(pal.ink_text))
        .child(words)
}

pub(crate) fn foot(id: &'static str, pal: Palette) -> gpui_kit::Stateful<gpui_kit::Div> {
    h_flex()
        .id(id)
        .flex_shrink_0()
        .w_full()
        .min_h(px(44.))
        .px(px(WORK_PAD))
        .py(px(8.))
        .gap(px(14.))
        .items_center()
        .border_t_1()
        .border_color(pal.ink_line)
        .font_family(ink::SANS)
        .text_size(px(11.5))
        .text_color(pal.ink_muted)
}

pub(crate) fn issue_number(number: u64, pal: Palette) -> gpui_kit::Div {
    div()
        .flex_shrink_0()
        .font_family(ink::MONO)
        .text_size(px(11.))
        .text_color(pal.ink_faint)
        .child(format!("#{number}"))
}

/// "just now", "5m ago".
pub(crate) fn ago(secs: u64) -> String {
    match sidebar::age_words(secs).as_str() {
        "now" => "just now".into(),
        words => format!("{words} ago"),
    }
}

fn updated_words(secs: u64) -> String {
    format!("updated {}", ago(secs))
}

/// Markdown in the work side's small sans: what an issue uses, without
/// the pictures it links to, which would tell their server you looked.
fn on_ink(text: &str, runs: &crate::selectable::Runs, pal: Palette) -> Vec<AnyElement> {
    let inline = |text: &str| {
        let (clean, spans) = crate::markdown::scan_inline(text);
        let styles = spans
            .into_iter()
            .filter_map(|(range, kind)| {
                let style = match kind {
                    SpanKind::Plain => return None,
                    SpanKind::Bold | SpanKind::BoldItalic => HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    },
                    SpanKind::Italic => HighlightStyle {
                        font_style: Some(gpui_kit::FontStyle::Italic),
                        ..Default::default()
                    },
                    SpanKind::Code | SpanKind::Link => HighlightStyle {
                        color: Some(pal.ink_em),
                        ..Default::default()
                    },
                    SpanKind::Strike => HighlightStyle {
                        color: Some(pal.ink_faint),
                        ..Default::default()
                    },
                };
                Some((range, style))
            })
            .collect();
        crate::selectable::text(clean, styles, runs)
    };
    crate::markdown::parse_blocks(text)
        .into_iter()
        .map(|block| match block {
            Block::Paragraph(text) => div().child(inline(&text)).into_any_element(),
            Block::Heading { text, .. } => div()
                .pt(px(6.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.ink_text)
                .child(inline(&text))
                .into_any_element(),
            Block::Code { body, .. } => div()
                .px(px(11.))
                .py(px(9.))
                .rounded(px(8.))
                .border_1()
                .border_color(pal.ink_line)
                .bg(pal.well)
                .font_family(ink::MONO)
                .text_size(px(11.5))
                .child(crate::selectable::text(
                    body.trim_end().to_string(),
                    Vec::new(),
                    runs,
                ))
                .into_any_element(),
            Block::Quote(inner) => v_flex()
                .gap(px(8.))
                .pl(px(12.))
                .border_l_2()
                .border_color(pal.edge)
                .text_color(pal.ink_muted)
                .children(on_ink(&inner, runs, pal))
                .into_any_element(),
            Block::List(items) => v_flex()
                .gap(px(4.))
                .children(items.into_iter().map(|item| {
                    let mark = match item.task {
                        Some(crate::markdown::TaskMark::Done) => "\u{2713}".to_string(),
                        Some(crate::markdown::TaskMark::Open) => "\u{25cb}".to_string(),
                        None if item.ordered => format!("{}.", item.number),
                        None => "\u{2022}".to_string(),
                    };
                    h_flex()
                        .items_start()
                        .gap(px(8.))
                        .pl(px((item.level.min(4) * 14) as f32))
                        .child(div().flex_shrink_0().text_color(pal.ink_muted).child(mark))
                        .child(div().flex_1().min_w_0().child(inline(&item.text)))
                }))
                .into_any_element(),
            Block::Table { header, rows } => v_flex()
                .gap(px(4.))
                .children(
                    std::iter::once(header)
                        .chain(rows)
                        .map(|row| div().child(inline(&row.join("  |  ")))),
                )
                .into_any_element(),
            Block::Rule => div().h(px(1.)).bg(pal.ink_line).into_any_element(),
        })
        .collect()
}
