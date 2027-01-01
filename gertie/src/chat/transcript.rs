//! The transcript rows and their cards as their own module: the
//! turn renderer (user bubbles, assistant rows, notices), message
//! shaping, the tool card renderer with its faces (ask, diff,
//! previews), and the diff element builder. One impl ChatView block
//! plus the free helper fns (issue #16 step 6, the last).

use super::*;

impl ChatView {
    pub(crate) fn render_turn(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The transcript row that isn't a turn: while the model thinks
        // and nothing else is on screen, a sentinel item past the last
        // turn keeps the conversation visibly alive.
        if index >= self.turns.len() {
            return div()
                .w_full()
                .px(px(super::panes::WORDS_PAD))
                .pt_1()
                .pb_2()
                .child(self.render_activity_row(cx))
                .into_any_element();
        }
        // The words pane holds words (#54): a call's work lives on the
        // work side, numbered; here a consulted memory becomes a seal
        // note, an approval a pointer to its card, and an ask stays a
        // card (it is a question in the conversation). While the work is
        // folded, a run of steps leaves one quiet line of counts where
        // it happened. Everything else renders nothing, the list's
        // index space is the turns'.
        if let Turn::Message {
            role: Role::User,
            text,
            ..
        } = &self.turns[index]
            && let Some(words) = gertie_core::plan::edit_words(text)
        {
            return words_row(super::plan_view::edit_row(words, cx));
        }
        // A proposed skill is its own card (#119).
        if let Some(id) = self.skill_change_at(index) {
            return words_row(self.render_skill_card(index, id, cx));
        }
        if let Turn::Tool { call, status, .. } = &self.turns[index] {
            match self.kind_of_call(call) {
                super::shape::Kind::Ask => {}
                // A plan is on the work side; here it only asks (#69).
                super::shape::Kind::Plan => {
                    if !matches!(status, ToolStatus::Pending(_)) {
                        return div().w_full().into_any_element();
                    }
                    self.approval_reply_for(index, window, cx);
                    return words_row(self.render_plan_card(index, cx));
                }
                super::shape::Kind::Memory if call.name == "memory_proposal" => {
                    return match self.render_proposal_seal(index, cx) {
                        Some(seal) => words_row(seal),
                        None => div().w_full().into_any_element(),
                    };
                }
                super::shape::Kind::Memory => {
                    return match self.render_memory_seals(index, cx) {
                        Some(seals) => words_row(seals),
                        None => div().w_full().into_any_element(),
                    };
                }
                _ if matches!(status, ToolStatus::Pending(_)) => {
                    let (call, worker) = match &self.turns[index] {
                        Turn::Tool { call, worker, .. } => (call.clone(), *worker),
                        _ => return div().w_full().into_any_element(),
                    };
                    self.approval_reply_for(index, window, cx);
                    return words_row(self.render_approval(index, &call, worker, cx));
                }
                _ => {
                    // A call that made something to see shows it here,
                    // in the conversation, under its line (or alone
                    // where the run folds to one).
                    let media = self.shown_media(index);
                    let line = self.render_work_line(index, cx);
                    return match (line, media.is_empty()) {
                        (Some(line), true) => words_row(line),
                        (None, true) => div().w_full().into_any_element(),
                        (line, false) => words_row(
                            v_flex()
                                .w_full()
                                .children(line)
                                .child(self.render_media_strip(index, &media, false, cx))
                                .into_any_element(),
                        ),
                    };
                }
            }
        }
        // The reply input for a pending permission card must exist
        // before the turn is borrowed below: creating it takes &mut
        // self (and a window handle, which only render has), the match
        // takes &self for the whole arm. An ask_user card with custom
        // answers allowed gets the same treatment, so the "type your
        // own" field is visible on the card instead of appearing only
        // after some earlier focus.
        if let Some(Turn::Tool {
            status: ToolStatus::Pending(_),
            call,
            ..
        }) = self.turns.get(index)
        {
            let wants_reply =
                call.name == "ask_user" && ask_face(call).is_some_and(|face| face.allow_custom);
            if wants_reply {
                self.approval_reply_for(index, window, cx);
            }
        }
        // An empty assistant row (a reasoning-only reply, a turn that
        // went straight to tools) holds no words: no row, no margin.
        if let Turn::Message {
            role: Role::Assistant,
            text,
            ..
        } = &self.turns[index]
            && text.trim().is_empty()
            && self.streaming_assistant != Some(index)
        {
            return div().w_full().into_any_element();
        }
        let inner = match &self.turns[index] {
            Turn::Message { role, text, .. } => {
                // The riding card (#34) is not here: it is the
                // activity row at the transcript's end, which is the
                // latest turn by construction and leaves with the run.
                // A step's number ends the paragraph that announced it,
                // like a footnote (#99).
                let footnotes = (*role == Role::Assistant)
                    .then(|| self.footnotes_for(index, cx))
                    .flatten();
                // A reply's local image links draw as pictures, out of
                // the prose; your attachments sit under your bubble.
                let text = match role {
                    Role::Assistant => super::media::reply_images(text, &self.workspace_root).0,
                    _ => text.clone(),
                };
                let media = self.shown_media(index);
                let role = *role;
                // The pictures say what was attached: the bubble drops
                // its "[attached: …]" note, and a picture sent alone has
                // no bubble.
                let text = if role == Role::User && !media.is_empty() {
                    match text.rfind("[attached: ") {
                        Some(at) if text.ends_with(']') => text[..at].trim_end().to_string(),
                        _ => text,
                    }
                } else {
                    text
                };
                let message = if role == Role::User && text.is_empty() {
                    div().into_any_element()
                } else {
                    self.render_message(&role, &text, index as u64, footnotes, cx)
                };
                if media.is_empty() {
                    message
                } else {
                    v_flex()
                        .w_full()
                        .child(message)
                        .child(self.render_media_strip(index, &media, role == Role::User, cx))
                        .into_any_element()
                }
            }
            Turn::Tool {
                call,
                status,
                auto_approved,
                worker,
                ..
            } => self.render_tool(index, call, status, *auto_approved, *worker, window, cx),
            Turn::LoadEarlier => {
                // The pagination row: one quiet button, centered,
                // clearly furniture, not a turn. The handler gates on
                // streaming; mid-turn the index space is shifting.
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .py_1()
                    .child(
                        Button::new("load-earlier")
                            .label("load earlier")
                            .xsmall()
                            .ghost()
                            .tooltip("Page in older messages from the archive")
                            .on_click(cx.listener(|this, _, _, cx| this.load_earlier(cx))),
                    )
                    .into_any_element()
            }
        };
        // A mark in the work log lights the paragraph that announced
        // its step for a moment (#54); the step's own number is a
        // footnote in the text (#99).
        let inner = if self.paragraph_flashing(index) {
            let pal = crate::ink::palette(cx);
            div()
                .w_full()
                .pl_3()
                .border_l_2()
                .border_color(pal.live)
                .child(inner)
                .into_any_element()
        } else {
            inner
        };
        // Fork affordance: persisted user turns only, "branch from this
        // question" is the mental model that survives contact with use.
        let fork_button = match &self.turns[index] {
            Turn::Message {
                role: Role::User,
                db_id: Some(db_id),
                ..
            } => {
                let db_id = *db_id;
                Some(
                    Button::new(format!("fork-{index}"))
                        .icon(IconName::GitFork)
                        .xsmall()
                        .ghost()
                        .tooltip("Branch a new session from here")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.fork_from(db_id, window, cx);
                        })),
                )
            }
            _ => None,
        };
        // The rewind affordance: the same persisted user turns,
        // "edit from here" truncates this conversation back to the
        // question, which returns to the composer as a draft.
        let rewind_button = match &self.turns[index] {
            Turn::Message {
                role: Role::User,
                db_id: Some(_),
                ..
            } => Some(
                Button::new(format!("rewind-{index}"))
                    .icon(IconName::Undo2)
                    .xsmall()
                    .ghost()
                    .tooltip(
                        "Edit from here, the conversation after this message leaves the transcript",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.begin_rewind(index, cx);
                    })),
            ),
            _ => None,
        };
        // The quote affordance: an assistant turn worth commenting on,
        // dropped into the composer as a blockquote (the citation is
        // exact, the agent reads back the same words you sent).
        let quote_button = match &self.turns[index] {
            Turn::Message {
                role: Role::Assistant,
                text,
                ..
            } if !text.trim().is_empty() => {
                let text: std::sync::Arc<str> = text.as_str().into();
                let copy_text = text.clone();
                Some(
                    v_flex()
                        .child(
                            Button::new(format!("copy-{index}"))
                                .icon(IconName::Copy)
                                .xsmall()
                                .ghost()
                                .tooltip("Copy the raw markdown of this turn")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_turn_to_clipboard(copy_text.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new(format!("quote-{index}"))
                                .icon(IconName::TextQuote)
                                .xsmall()
                                .ghost()
                                .tooltip(
                                    "Quote this into the composer, comment under it, send it back",
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.quote_into_composer(text.clone(), window, cx);
                                })),
                        ),
                )
            }
            _ => None,
        };
        // A turn's actions wait in the right margin and show on hover:
        // the words keep their rhythm, and nothing at rest asks for a
        // look. Opacity, not visibility: they stay present and clickable.
        let asked = fork_button.is_some();
        let mut buttons: Vec<AnyElement> = Vec::new();
        if let Some(button) = fork_button {
            buttons.push(button.into_any_element());
        }
        if let Some(button) = rewind_button {
            buttons.push(button.into_any_element());
        }
        if let Some(button) = quote_button {
            buttons.push(button.into_any_element());
        }
        let inner = if buttons.is_empty() {
            inner
        } else {
            div()
                .id(format!("turn-{index}"))
                .test_support()
                .group(format!("turn-{index}"))
                .relative()
                // Into the margin, so the way to the buttons is still
                // the turn.
                .mr(px(-30.))
                .pr(px(30.))
                .child(inner)
                .child(
                    v_flex()
                        .absolute()
                        .right(px(2.))
                        // A long reply is read to its end: that is
                        // where its buttons are.
                        .map(|column| {
                            if asked {
                                column.top(px(2.))
                            } else {
                                column.bottom(px(2.))
                            }
                        })
                        .opacity(0.)
                        .group_hover(format!("turn-{index}"), |style| style.opacity(1.0))
                        .children(buttons),
                )
                .into_any_element()
        };
        // Horizontal padding lives on each item, not the list: gpui's
        // `list` paints items at the container's left edge and ignores
        // `px_*` on the list element, so without this the transcript
        // butts against the window border. The find bar's current
        // match marks its row: which row "3/7" refers to is the
        // highlight's whole job (a span-level marker inside the
        // markdown is the deferred bigger version).
        let current_match = self
            .find
            .as_ref()
            .and_then(|(query, position)| {
                let matches = self.find_matches(query);
                matches.get(*position).copied()
            })
            .map(|row| row == index)
            .unwrap_or(false);
        let inner = if current_match {
            // The types differ (Div vs AnyElement); going through
            // any_element makes both arms one type.
            div()
                .w_full()
                .rounded_sm()
                .bg(cx.theme().secondary)
                .child(inner)
                .into_any_element()
        } else {
            inner.into_any_element()
        };
        let inner = match self.render_retry(index, cx) {
            Some(link) => v_flex()
                .w_full()
                .child(inner)
                .child(link)
                .into_any_element(),
            None => inner,
        };
        // Turn rhythm: the boundary between turns must read stronger
        // than the paragraph gaps inside a turn, or the transcript
        // reads as one continuous column (the screenshot showed the
        // inversion). Markdown paragraphs carry mt_2; a turn carries
        // the turn's own bottom padding plus this margin.
        words_row(inner)
    }

    pub(crate) fn render_message(
        &self,
        role: &Role,
        text: &str,
        key: u64,
        footnotes: Option<crate::markdown::Footnotes>,
        cx: &App,
    ) -> AnyElement {
        match role {
            // The human's words, in a bubble at the right: who is
            // speaking reads from the shape, with no label to parse.
            Role::User => {
                let pal = crate::ink::palette(cx);
                h_flex()
                    .w_full()
                    .pt_1()
                    .pb_1()
                    .justify_end()
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(BUBBLE_WIDTH))
                            .px(px(13.))
                            .py(px(9.))
                            .rounded(px(11.))
                            .border_1()
                            .border_color(pal.bubble_line)
                            .bg(pal.bubble)
                            .font_family(crate::ink::SANS)
                            .text_size(px(13.))
                            .line_height(gpui_kit::relative(1.55))
                            .text_color(pal.bubble_text)
                            // What the row shows (cleaned of invisible
                            // tricks) is what a selection copies.
                            .child(crate::selectable::text(
                                crate::issues::folded(&display_text(text)),
                                Vec::new(),
                                &crate::selectable::Runs::new(key),
                            )),
                    )
                    .into_any_element()
            }
            Role::System => {
                // Loop notices (compaction): quiet, left on the same
                // margin as everything else, not a chat message from
                // anyone and not a billboard either.
                div()
                    .pb_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(cx.theme().muted_foreground)
                            .child(crate::selectable::text(
                                gertie_core::strip_invisible(text),
                                Vec::new(),
                                &crate::selectable::Runs::new(key),
                            )),
                    )
                    .into_any_element()
            }
            Role::Assistant => {
                let is_error = text.contains("[error]");
                // Full-width prose: the reading cap shipped once and
                // didn't survive contact with the workbench (the
                // article measure cramped wide windows); a prior
                // "reverted" claim was never actually shipped.
                // The prose face: serif, large, unhurried (#54).
                div()
                    .w_full()
                    .font_family(crate::ink::SERIF)
                    .text_size(px(15.5))
                    .line_height(gpui_kit::relative(1.72))
                    .text_color(if is_error {
                        cx.theme().danger
                    } else {
                        crate::ink::palette(cx).prose
                    })
                    .when(is_error, |row| {
                        // Error text is for the human, verbatim, don't
                        // run it through the markdown parser.
                        row.child(crate::selectable::text(
                            gertie_core::strip_invisible(text),
                            Vec::new(),
                            &crate::selectable::Runs::new(key),
                        ))
                    })
                    .when(!is_error, |row| {
                        // The memoized parse: settled rows parse once,
                        // the streaming row once per throttled frame.
                        row.child(
                            self.markdown_cache
                                .borrow_mut()
                                .render_with(key, text, footnotes, cx),
                        )
                    })
                    .into_any_element()
            }
            Role::Tool => div().into_any_element(),
        }
    }

    /// One tool row: a friendly statement of what the model is doing
    /// (not the wire name), the diff for file changes, a one-line
    /// outcome when finished, and approve/deny while pending. The raw
    /// tool output is one click away; it's the exception, not the face.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_tool(
        &self,
        index: usize,
        call: &ToolCall,
        status: &ToolStatus,
        _auto_approved: bool,
        worker: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = matches!(status, ToolStatus::Running);
        // Label and diff data parse once per card (see ToolFace); the
        // elements rebuild per frame from the memoized data.
        let (label_running, label_done, diff) = self.tool_face_for(index, call);
        // A call waiting for its OK has not run: "Running", never "Ran".
        let label = if matches!(status, ToolStatus::Done(_)) {
            label_done
        } else {
            label_running
        };

        let mut inner = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(cx.theme().foreground)
                        // Labels carry `code` spans (paths, commands),
                        // through the inline renderer they become chips
                        // instead of literal backticks.
                        .child(crate::markdown::inline_element(&label, cx)),
                )
                // The running tag carries the doctrine's one carve-out
                // too: a spinner stepping on the working tick and the
                // call's own clock, a two-minute test run says how
                // long it has been saying nothing.
                .when(running, |row| {
                    let step = self
                        .tool_starts
                        .get(&call.id)
                        .map(|clock_at| clock_at.elapsed().as_millis() as usize / 500)
                        .unwrap_or(0);
                    let frame = SPINNER_FRAMES[step % SPINNER_FRAMES.len()];
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{frame} {}", self.running_clock_words(&call.id))),
                    )
                })
                .when(worker, |row| {
                    // A worker run's own elapsed time, next to the
                    // badge: the run clock answers "how long has the
                    // worker's work taken", distinct from the leader's
                    // turn clock and the tool's own card clock.
                    let worker_clock = self
                        .tool_starts
                        .get(&call.id)
                        .map(|started| clock(started.elapsed()))
                        .unwrap_or_default();
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(if worker_clock.is_empty() {
                                "worker".to_string()
                            } else {
                                format!("worker · {worker_clock}")
                            }),
                    )
                })
                // Provenance: the answer came from another chat
                // (issue #33), not a click here.
                .when(self.answered_from_column.contains(&call.id), |row| {
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child("answered from another chat"),
                    )
                }),
        );

        // The structured question: the face is the question text, the
        // pending actions are the options themselves (clicking one
        // answers the ask; Deny dismisses; the reply field is the
        // free-text path when the options miss). The options are the
        // model's words, sanitized at the loop's parse, before the
        // card ever sees them.
        if call.name == "ask_user"
            && let Some(ask) = ask_face(call)
        {
            inner = inner.child(
                div()
                    .text_size(px(13.))
                    .child(SharedString::from(ask.question)),
            );
            // The option chips wrap their full text (Button clips at
            // one line, and a choice you cannot read is not a
            // choice) and stack full width, so the card reads as a
            // form, one decision per row.
            for (option_index, option) in ask.options.iter().cloned().enumerate() {
                let answer = option.clone();
                let chip = div()
                    .id(SharedString::from(format!("ask-{index}-{option_index}")))
                    .test_support()
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_size(px(12.))
                    .text_color(cx.theme().foreground)
                    .cursor_pointer()
                    .hover(|style| {
                        style
                            .text_color(cx.theme().blue)
                            .border_color(cx.theme().blue)
                    })
                    .child(SharedString::from(option));
                inner = inner.child(chip.on_click(cx.listener(move |this, _, _, cx| {
                    this.decide_tool(
                        index,
                        PermissionDecision::Deny {
                            feedback: Some(answer.clone()),
                        },
                        cx,
                    )
                })));
            }
            if ask.allow_custom {
                // The input exists only if the user focused the
                // field once; an ask answered by its buttons never
                // needs it. The render pass creates it on the
                // next frame after focus via the same map the
                // mutating cards use (see approval_reply_for).
                let reply = self.approval_replies.get(&index);
                inner = inner.children(reply.map(|reply| {
                    h_flex()
                        .gap_2()
                        .child(Input::new(reply).small().flex_1())
                        .child(
                            crate::ink::quiet_button(
                                Button::new(SharedString::from(format!("ask-send-{index}"))),
                                true,
                                cx,
                            )
                            .label("Send")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.reply_tool(index, cx)),
                            ),
                        )
                }));
            }
            inner = inner.child(
                Button::new(SharedString::from(format!("deny-{index}")))
                    .label("Dismiss")
                    .xsmall()
                    .ghost()
                    // Approve is the ask's "closed unanswered" (answers
                    // ride Deny's feedback); the loop words it as a
                    // refusal. Changing this variant changes that
                    // meaning: see the ask arm in agent_loop.rs.
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.decide_tool(index, PermissionDecision::Approve, cx)
                    })),
            );
            return v_flex()
                .w_full()
                .pr_8()
                .pb_2()
                .child(ask_group(inner, cx))
                .into_any_element();
        }

        let face = match status {
            ToolStatus::Pending(_) => {
                return self.render_approval(index, call, worker, cx);
            }
            ToolStatus::Running => {
                // The label and the spinner say it all; a second
                // "running" line says nothing new, and the old
                // "read-only, so it runs without asking" was worse
                // than noise, it lied for an auto-approved write.
                inner.into_any_element()
            }
            ToolStatus::Done(result) => {
                let failed = result.starts_with("error:")
                    || result.starts_with("exit ")
                    || result.starts_with("blocked by policy")
                    || result.ends_with("denied by user");
                // The diff tells the story for file changes, but never
                // for a call that didn't happen (denied or failed).
                if !failed && let Some(diff) = &diff {
                    inner = inner.child(diff_element(
                        diff,
                        cx.theme().muted_foreground,
                        crate::ink::palette(cx),
                        cx,
                    ));
                }
                let summary = crate::tools_ui::result_summary(&call.name, result);
                let line_count = result.lines().count();
                let expanded = self.expanded_tools.contains(&index);

                // Default face: the one-line outcome. The raw result,
                // file contents, match dumps, exit noise, is what the
                // model eats, not what the human asked to read.
                inner = inner.child(
                    div()
                        .text_size(px(12.))
                        .text_color(if failed {
                            cx.theme().danger
                        } else {
                            cx.theme().muted_foreground
                        })
                        .child(summary),
                );
                if expanded && line_count > 1 {
                    inner = inner.child(
                        div()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_2()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(cx.theme().mono_font_size)
                            .text_color(cx.theme().muted_foreground)
                            .child(result.to_string()),
                    );
                }
                // The affordances share one quiet row: both are
                // furniture, not content, and a centered pill per
                // link made the card read as chrome.
                let mut affordances = h_flex().gap_2();
                if line_count > 1 {
                    let (label, tooltip) = if expanded {
                        (
                            "hide raw output".to_string(),
                            "Collapse the raw tool output".to_string(),
                        )
                    } else {
                        (
                            format!("show raw output ({} lines)", line_count),
                            "What the model actually received".to_string(),
                        )
                    };
                    affordances = affordances.child(
                        Button::new(SharedString::from(format!("tool-toggle-{index}")))
                            .label(label)
                            .xsmall()
                            .ghost()
                            .tooltip(tooltip)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.expanded_tools.remove(&index) {
                                    this.expanded_tools.insert(index);
                                }
                                cx.notify();
                            })),
                    );
                }
                // The turn's own diff, from any done card in the turn:
                // the ledger answers "what did the tools do", the
                // agent's work, not git's.
                if self.snapshots.is_some() {
                    affordances = affordances.child(
                        Button::new(SharedString::from(format!("turn-diff-{index}")))
                            .label("turn diff")
                            .xsmall()
                            .ghost()
                            .tooltip("What this turn changed in the workspace")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_turn_diff(index, window, cx)
                            })),
                    );
                }
                inner = inner.child(affordances);
                inner.into_any_element()
            }
        };

        v_flex()
            .w_full()
            .pr_8()
            .pb_2()
            .child(face)
            .into_any_element()
    }
}

/// The widest a person's message runs before it wraps.
pub(crate) const BUBBLE_WIDTH: f32 = 430.;

/// A row of the words pane: its margins (#54), and all the room between
/// them. A reading cap has been tried twice and cramped wide windows.
pub(crate) fn words_row(inner: AnyElement) -> AnyElement {
    div()
        .w_full()
        .px(px(super::panes::WORDS_PAD))
        // Padding, not a margin: the list drops its rows' outer margins.
        .pt(px(14.))
        .child(inner)
        .into_any_element()
}

/// The waiting-on-you group's face: a left accent edge, not a box.
/// An approval is the transcript's landmark while it waits, and the
/// mark should say "this needs you", not "here is a panel". The
/// content stays uncrated: the row, the diff, the buttons.
pub(crate) fn ask_group(inner: impl IntoElement, cx: &App) -> AnyElement {
    v_flex()
        .gap_2()
        .mt_1()
        .pl_3()
        .border_l_2()
        .border_color(cx.theme().warning)
        .child(inner)
        .into_any_element()
}

/// Where a stored tool path lives on disk: absolute as-is, relative
/// against the workspace root, the same rule the loop's checkpoint
/// hook applies before snapshotting.
pub(crate) fn resolve_tool_path(
    root: &std::path::Path,
    path: &std::path::Path,
) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

impl ChatView {
    /// A card's label and diff data, parsed once per card and memoized
    /// by row (see ToolFace); the elements rebuild per frame from it.
    pub(crate) fn tool_face_for(
        &self,
        index: usize,
        call: &ToolCall,
    ) -> (String, String, Option<crate::diff::Patch>) {
        let mut cache = self.tool_face.borrow_mut();
        let face = cache.entry(index).or_insert_with(|| {
            // The write's before-content, three sources in honesty
            // order: the pre-run capture when this session saw the
            // request land, the checkpoint the loop recorded when the
            // call was approved (a reloaded card's exact source), else
            // the file as it sits now.
            let before = if call.name == "write_file" {
                self.before_contents
                    .get(&call.id)
                    .cloned()
                    .or_else(|| self.checkpointed_before(call))
                    .or_else(|| self.current_file_content(call))
            } else {
                None
            };
            ToolFace {
                label_running: crate::tools_ui::action_label(&call.name, &call.arguments, true),
                label_done: crate::tools_ui::action_label(&call.name, &call.arguments, false),
                diff: diff_data(call, before.as_deref()),
            }
        });
        (
            face.label_running.clone(),
            face.label_done.clone(),
            face.diff.clone(),
        )
    }

    /// What the workspace file holds right now, for a write card's
    /// before-content. The exact sources are the pre-run capture taken
    /// when the call arrived (`before_contents`) and, for a reloaded
    /// card, the checkpoint the loop recorded for the call; this disk
    /// read is the last fallback, for a card with neither, and it can
    /// only guess: the file has usually moved on.
    pub(crate) fn current_file_content(&self, call: &ToolCall) -> Option<String> {
        if call.name != "write_file" {
            return None;
        }
        let value: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
        let path = value.get("path")?.as_str()?;
        // The tools' own rules: inside the workspace, a regular file,
        // under the read cap. The model names this path before anyone
        // approves anything.
        gertie_tools::read_workspace_file(&self.workspace_root, path).ok()
    }

    /// The ledger's before-content for a write card: the checkpoint
    /// the loop recorded the moment this very call was approved,
    /// keyed by the call's own id. The exact source for a reloaded
    /// card, where the live capture is long gone and the file has
    /// usually moved on. Legacy ledgers (rows older than call ids)
    /// and calls that never ran answer None, the disk fallback
    /// follows.
    pub(crate) fn checkpointed_before(&self, call: &ToolCall) -> Option<String> {
        let store = self.snapshots.as_ref()?;
        let session_id = self.session_id?;
        let bytes = store.before_content_of_call(session_id, &call.id).ok()??;
        String::from_utf8(bytes).ok()
    }
}

/// The structured question's card data, unpacked from the synthetic
/// call the loop built. The loop already sanitized every string; this
/// only unpacks. Pure: the card cache holds it, elements rebuild per
/// frame.
pub(crate) fn ask_face(call: &ToolCall) -> Option<AskFace> {
    let value: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let question = value.get("question")?.as_str()?.to_string();
    let options = value
        .get("options")
        .and_then(|options| options.as_array())
        .map(|options| {
            options
                .iter()
                .filter_map(|option| option.as_str().map(str::to_string))
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();
    Some(AskFace {
        question,
        options,
        allow_custom: value
            .get("allow_custom")
            .and_then(|flag| flag.as_bool())
            .unwrap_or(false),
    })
}

pub(crate) struct AskFace {
    pub(crate) question: String,
    pub(crate) options: Vec<String>,
    pub(crate) allow_custom: bool,
}

/// Context lines a card's diff keeps on each side of a change when it
/// trims long stretches of unchanged lines.
const HUNK_CONTEXT: usize = 3;

/// One display row of a card's diff: a line, or an elision where a run
/// of unchanged lines was trimmed.
#[derive(Debug)]
pub(crate) enum DiffRow<'a> {
    Line(&'a crate::diff::Line),
    Elided,
}

/// Trims runs of unchanged lines to [`HUNK_CONTEXT`] beside each
/// change. Every added or removed line stays; only context collapses,
/// and the counts above the diff were whole before this ran, so the
/// trim costs nothing honest.
pub(crate) fn hunk_rows(lines: &[crate::diff::Line]) -> Vec<DiffRow<'_>> {
    let kept: Vec<bool> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if !matches!(line, crate::diff::Line::Same(_)) {
                return true;
            }
            let window = &lines
                [index.saturating_sub(HUNK_CONTEXT)..(index + HUNK_CONTEXT + 1).min(lines.len())];
            window
                .iter()
                .any(|neighbor| !matches!(neighbor, crate::diff::Line::Same(_)))
        })
        .collect();
    let mut rows = Vec::new();
    let mut eliding = false;
    for (index, line) in lines.iter().enumerate() {
        if kept[index] {
            eliding = false;
            rows.push(DiffRow::Line(line));
        } else if !eliding {
            eliding = true;
            rows.push(DiffRow::Elided);
        }
    }
    rows
}

/// The diff's data, a real line patch: longest-common-subsequence
/// with context, capped, the counts whole regardless of the cap.
/// `before` is the file's pre-write content for write cards (edit
/// cards carry both sides in their arguments). Pure: the card cache
/// holds this; element construction (`diff_element`) rebuilds per
/// frame from it.
pub(crate) fn diff_data(call: &ToolCall, before: Option<&str>) -> Option<crate::diff::Patch> {
    let value: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    match call.name.as_str() {
        "edit_file" => {
            let old = value.get("old_text")?.as_str()?;
            let new = value
                .get("new_text")
                .and_then(|text| text.as_str())
                .unwrap_or("");
            Some(crate::diff::lines(old, new))
        }
        "write_file" => Some(crate::diff::lines(
            before.unwrap_or(""),
            value.get("content")?.as_str()?,
        )),
        _ => None,
    }
}

/// The card's diff face, reading exactly like the turn-diff modal's
/// rows (same marks, same colors, mono): the counts lead, the hunks
/// follow with context trimmed around the changes, and a tail note
/// names what the display cap dropped. No box: the diff hangs under
/// its row, indented, the way a diff belongs to the line that
/// caused it.
/// `quiet` is the text color for unchanged lines on this ground.
pub(crate) fn diff_element(
    patch: &crate::diff::Patch,
    quiet: gpui_kit::Hsla,
    pal: crate::ink::Palette,
    cx: &App,
) -> AnyElement {
    let mut container = v_flex().w_full().overflow_hidden();

    // The counts lead: what changed, before any line of it.
    container = container.child(
        h_flex()
            .gap_2()
            .text_size(px(11.))
            .child(div().text_color(pal.live).child(format!("+{}", patch.adds)))
            .child(
                div()
                    .text_color(pal.danger)
                    .child(format!("\u{2212}{}", patch.removes)),
            ),
    );

    if patch.adds + patch.removes == 0 {
        return container
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(quiet)
                    .child("unchanged"),
            )
            .into_any_element();
    }

    for row in hunk_rows(&patch.lines) {
        let element = match row {
            DiffRow::Elided => div()
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(px(11.))
                .text_color(quiet)
                .child("\u{22ef}")
                .into_any_element(),
            DiffRow::Line(line) => diff_line(line, 0., quiet, pal),
        };
        container = container.child(element);
    }

    if patch.omitted > 0 {
        container = container.child(
            div()
                .text_size(px(11.))
                .text_color(quiet)
                .child(format!("\u{2026} {} more lines", patch.omitted)),
        );
    }
    container.into_any_element()
}

/// One line of a diff: added on blue, removed on red, the rest quiet.
pub(crate) fn diff_line(
    line: &crate::diff::Line,
    inset: f32,
    quiet: gpui_kit::Hsla,
    pal: crate::ink::Palette,
) -> AnyElement {
    let (sign, text, color, ground) = match line {
        crate::diff::Line::Same(text) => (" ", text, quiet, None),
        crate::diff::Line::Add(text) => ("+", text, pal.added, Some(pal.live)),
        crate::diff::Line::Remove(text) => ("\u{2212}", text, pal.removed, Some(pal.danger)),
    };
    h_flex()
        .w_full()
        .items_start()
        .pl(px(inset))
        .pr(px(inset.min(16.)))
        .font_family(crate::ink::MONO)
        .text_size(px(11.5))
        .line_height(gpui_kit::relative(1.65))
        .text_color(color)
        .when_some(ground, |row, ground| row.bg(ground.opacity(0.1)))
        .child(div().w(px(21.)).flex_shrink_0().child(sign))
        .child(div().flex_1().min_w_0().child(text.clone()))
        .into_any_element()
}

/// A nostr post's card body (#108): the exact text, what it answers,
/// and where it goes, so the OK is for this post and nothing else.
pub(crate) fn nostr_preview(index: usize, call: &ToolCall, cx: &App) -> Option<AnyElement> {
    let (what, text) = nostr_post_words(call)?;
    let pal = crate::ink::palette(cx);
    let relays = gertie_tools::nostr::Nostr::installed()
        .map(|nostr| nostr.post_relays())
        .unwrap_or_default();
    Some(
        v_flex()
            .id(SharedString::from(format!("nostr-preview-{index}")))
            .test_support()
            .gap_1p5()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(pal.text_muted)
                    .child(what),
            )
            .children(text.map(|text| {
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(pal.line)
                    .bg(pal.paper_raised)
                    .font_family(crate::ink::SERIF)
                    .text_size(px(15.))
                    .line_height(gpui_kit::relative(1.5))
                    .text_color(pal.text)
                    .child(text)
            }))
            .when(!relays.is_empty(), |preview| {
                preview.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(pal.text_muted)
                        .child(format!("Goes to {}", relays.join(", "))),
                )
            })
            .into_any_element(),
    )
}

/// What a post's card says above its OK (#108).
pub(crate) const NOSTR_WARNING: &str =
    "This posts publicly in your name. Nostr can't take a post back.";

/// A post's card in words: what it is, and its exact text.
pub(super) fn nostr_post_words(call: &ToolCall) -> Option<(String, Option<String>)> {
    if call.name != "nostr_post" {
        return None;
    }
    let args = gertie_tools::nostr::PostArgs::parse(&call.arguments)?;
    let what = match args.action.as_str() {
        "note" => "A new note".to_string(),
        "reply" => format!("A reply to {}", args.to.clone().unwrap_or_default()),
        "react" => format!(
            "A reaction ({}) to {}",
            args.reaction.clone().unwrap_or_else(|| "+".into()),
            args.to.clone().unwrap_or_default()
        ),
        "repost" => format!("A repost of {}", args.to.clone().unwrap_or_default()),
        other => format!("An unknown action: {other}"),
    };
    Some((what, args.text.filter(|text| !text.trim().is_empty())))
}

impl ChatView {
    /// A pending post card's words (#108): the warning, what it is,
    /// and its exact text.
    pub fn pending_card_words_for_test(&self, index: usize) -> String {
        let Some(Turn::Tool { call, .. }) = self.turns.get(index) else {
            return String::new();
        };
        match nostr_post_words(call) {
            Some((what, text)) => format!("{NOSTR_WARNING}\n{what}\n{}", text.unwrap_or_default()),
            None => String::new(),
        }
    }
}
