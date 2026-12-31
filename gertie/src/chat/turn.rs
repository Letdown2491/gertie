//! Turn orchestration as its own module: driving the loop's event
//! stream (streaming, tool cards, compaction, steering, limits),
//! stop/resume/snooze, worker-ask bubbling. One impl ChatView block
//! (issue #16 step 5); the methods it calls stay on ChatView.

use super::*;

impl ChatView {
    /// Hands the turn to the agent loop and renders its event stream:
    /// deltas stream into an assistant row, tool calls become cards, and
    /// results persist as tool rows the model also sees on reload.
    /// `user_text` None means *resume*, continue from history as it
    /// stands, no new user row.
    pub(crate) fn drive_turn(
        &mut self,
        user_text: Option<String>,
        user_attachments: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        // A new message goes back to the chat's own model; a resume
        // carries on with whichever was answering.
        if user_text.is_some() {
            self.retry = None;
        }
        let Some(provider) = self.turn_provider() else {
            self.turns.push(Turn::Message {
                role: Role::Assistant,
                text: NO_ENDPOINT_NOTICE.into(),
                db_id: None,
            });
            self.sync_list(cx);
            return;
        };

        self.turn_spend = (0, 0);
        let context_window =
            gertie_core::agent_loop::compaction_window(provider.context_window(), self.compact_at);
        self.context_window = context_window;
        // A stale detection (#68) is checked again for the next turn.
        self.refresh_window(cx);
        let provider: Arc<dyn gertie_core::Provider> = provider;
        // Subagent dispatch reads this to link its runs to this chat.
        self.session_scope.set(self.session_id);
        // The turn's routing token (issue #15): minted before the
        // spec, it rides the spec (worker asks stamp with it) and the
        // view's subscription filter (this view receives only its own
        // worker's asks).
        let turn_token = self.broker.next_turn_token();
        // The mode and settings as they are now: the turn reads both
        // live, so the chip and a settings save reach it mid-turn.
        let mode = self.turn_mode();
        self.mode_scope.set(mode);
        self.turn_root = Some(self.workspace_root.clone());
        self.publish_live();
        // Steering: the channel lives exactly as long as the turn,
        // Enter while streaming lands here; at the turn's end the
        // sender drops and Enter queues instead.
        let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let repo_map = self.repo_map_for_turn();
        let resume_calls = std::mem::take(&mut self.resume_calls);
        let stream = run_turn(TurnSpec {
            provider,
            tools: self.tools.clone(),
            history: self.history.clone(),
            user_message: user_text,
            resume_calls,
            user_attachments,
            max_tool_rounds: self.max_tool_rounds,
            grace_rounds: self.grace_rounds,
            max_tokens: self.max_turn_tokens,
            snapshots: self.snapshots.clone(),
            checkpoint_session: self.session_id,
            workspace_root: Some(self.workspace_root.clone()),
            context_window,
            steer: Some(steer_rx),
            permission_broker: Some(self.broker.clone()),
            permission_mode: mode,
            sandbox_bash: self.sandbox_bash,
            mode_live: Some(self.mode_scope.clone()),
            live: Some(self.live.clone()),
            worker_progress: self.worker_progress.clone(),
            prompt_source: gertie_core::PromptSource::Leader,
            turn_token: Some(turn_token),
            system_prompt: {
                self.refresh_voice_rules();
                self.system_prompt.clone()
            },
            instructions: self.instructions.clone(),
            memory_index: self.memory_index.clone(),
            repo_map,
            memory: self.memory_store.clone().filter(|_| self.memory_enabled),
            verify: self.verify.clone(),
            design: self.design.settings.clone(),
            tool_guidance: self.tool_guidance,
            workspace_state: self.workspace_state_source(),
            plan: self.plan.clone(),
            plan_waits: true,
        });
        self.streaming = true;
        // A new turn stops any turn-boundary pass (#124), and a
        // session's first turn offers what others left waiting.
        self.cancel_turn_extract();
        self.surface_stale_proposals(cx);
        self.last_event_at = Instant::now();
        self.streaming_assistant = None;
        // A new turn: no verdict yet. A work side laid over the words
        // folds so the reply can be read; one beside them stays as set.
        self.turn_checked = None;
        self.stopped_by_hand = false;
        if self.work_over_words {
            self.work_open = false;
        }
        // Turn start: fresh narration is not yet available (the model
        // has not spoken this round), so the plain label until its
        // first words stream or a tool runs.
        self.set_activity("Thinking…");
        // Subagent asks arrive here, not on the leader's stream: a
        // worker's loop runs inside a tool, so nobody drains its
        // events. The filter keeps other turns' worker asks away.
        let mut worker_asks = self
            .broker
            .subscribe(gertie_core::AskFilter::Turn(turn_token));
        self.steer_tx = Some(steer_tx);
        self.stop_tx = Some(stop_tx);
        // The composer's ghost text names the steer/queue verbs while
        // the turn runs.
        self.sync_composer_placeholder(cx);
        self.sync_list(cx);

        // The working tick: half a second, only while this turn runs.
        // Deltas repaint by themselves; the quiet stretches, a model
        // thinking, a two-minute test run, are what the tick serves,
        // stepping the spinner and rolling the status line's clock.
        // It dies with the turn, so nothing animates at rest.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WORKING_TICK).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if !this.streaming {
                            return false;
                        }
                        // A worker's steps surface in the leader's line:
                        // the leader's stream parks inside the agent
                        // tool, so nothing else speaks while the worker
                        // runs. Each new step restarts the step clock
                        // with it; a pending ask keeps the line it has.
                        let step = match &this.active_worker_call {
                            Some(id) if !this.waiting_on_human() => this.worker_progress.get(id),
                            _ => None,
                        };
                        // The words' live row comes and goes with the
                        // turn's shape (a first think, a memory seal):
                        // the list's count follows it here, between
                        // the transitions that reset it.
                        let want = this.item_count();
                        let have = this.list_state.item_count();
                        if want > have {
                            this.list_state.splice(have..have, want - have);
                        } else if want < have {
                            this.list_state.splice(want..have, 0);
                        }
                        if let Some(step) = step {
                            let label = format!(
                                "worker: {}",
                                crate::tools_ui::action_label(
                                    &step.name,
                                    &step.arguments,
                                    step.running,
                                )
                            );
                            if this.activity != label {
                                this.set_activity(label);
                            }
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let mut stream = stream;
            let mut stopped = false;
            // The leader stream parks inside agent tools while a worker
            // runs, its asks would be invisible. Selecting over both
            // keeps every ask answerable, whoever asked.
            loop {
                tokio::select! {
                    event = stream.next() => {
                        let Some(event) = event else { break };
                        // Anything from the turn is a sign of life (#91).
                        let _ = this.update(cx, |this, _| this.last_event_at = Instant::now());
                        match event {
                    LoopEvent::Heard => {}
                    LoopEvent::Thinking { chars } => {
                        let _ = this.update(cx, |this, _| this.on_thinking(chars));
                    }
                    // A rate limit's wait (#132): the status line says
                    // why the turn is quiet, then goes back to thinking.
                    LoopEvent::Waiting { message } => {
                        let _ = this.update(cx, |this, cx| {
                            this.set_activity(message.unwrap_or_else(|| "Thinking…".into()));
                            cx.notify();
                        });
                    }
                    LoopEvent::CallWriting {
                        index,
                        name,
                        detail,
                        chars,
                    } => {
                        let _ = this.update(cx, |this, cx| {
                            this.on_call_writing(index, name, detail, chars, cx)
                        });
                    }
                    LoopEvent::WritingDropped => {
                        let _ = this.update(cx, |this, cx| {
                            this.writing.clear();
                            cx.notify();
                        });
                    }
                    LoopEvent::Delta { delta } => {
                        let _ = this.update(cx, |this, cx| this.on_delta(&delta, cx));
                    }
                    LoopEvent::ToolCallRequested { id, call } => {
                        let _ = this.update(cx, |this, cx| {
                            this.on_tool_requested(id, call, cx)
                        });
                    }
                    LoopEvent::ToolCallStarted { call } => {
                        let _ = this.update(cx, |this, cx| this.on_tool_started(call, cx));
                    }
                    LoopEvent::ToolsCalled { calls } => {
                        let _ = this.update(cx, |this, cx| this.on_tools_called(calls, cx));
                    }
                    LoopEvent::ToolResult {
                        call_id,
                        name,
                        arguments,
                        result,
                        images,
                    } => {
                        let _ = this.update(cx, |this, cx| {
                            this.on_tool_result(&call_id, &name, &arguments, &result, &images, cx)
                        });
                    }
                    LoopEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cached_input_tokens,
                    } => {
                        let _ = this.update(cx, |this, cx| {
                            // A round boundary landed: the quiet gauge
                            // restarts even though the activity string
                            // may not change.
                            this.last_event_at = Instant::now();
                            this.on_sent_usage(input_tokens, cached_input_tokens);
                            this.usage.0 += input_tokens;
                            this.usage.1 += output_tokens;
                            this.turn_spend.0 += 1;
                            this.turn_spend.1 += input_tokens + output_tokens;
                            // The last request's prompt + completion is
                            // the context the next request carries, the
                            // live number the compaction check watches.
                            this.context_used = input_tokens + output_tokens;
                            // The ledger outlives the view: persist per
                            // request so a resumed session shows its
                            // whole spend, not just since reopen.
                            if let Some(session) = this.session_id {
                                let _ = this
                                    .store
                                    .add_usage(session, input_tokens, output_tokens, cached_input_tokens);
                            }
                            cx.notify();
                        });
                    }
                    LoopEvent::Compacted { kept, total } => {
                        let _ = this.update(cx, |this, cx| this.on_compacted(kept, total, cx));
                    }
                    // The model's view shrank; the transcript keeps
                    // every read whole, so there is nothing to redraw.
                    LoopEvent::Pruned { .. } => {}
                    LoopEvent::Overflowed { .. } => {
                        let _ = this.update(cx, |this, cx| {
                            this.push_notice(
                                "The request was too big for this model. Compacted it and asked \
                                 again.",
                                cx,
                            )
                        });
                    }
                    LoopEvent::Sent { request } => {
                        let _ = this.update(cx, |this, _| {
                            // A new request: whatever the last round
                            // wrote and never ran is gone (#97).
                            this.writing.clear();
                            this.on_sent(request)
                        });
                    }
                    // The check's bash card and result are already in
                    // the transcript; the verdict needs no extra row.
                    LoopEvent::Procedure {
                        check,
                        commands,
                        files,
                    } => {
                        let _ = this.update(cx, |this, cx| {
                            this.on_procedure(&check, &commands, &files, cx)
                        });
                    }
                    LoopEvent::Checked { passed } => {
                        let _ = this.update(cx, |this, cx| {
                            this.turn_checked = Some(passed);
                            this.last_check = Some((passed, std::time::Instant::now()));
                            cx.notify();
                        });
                    }
                    LoopEvent::Critiqued { outcome } => {
                        let _ = this.update(cx, |this, cx| this.on_critiqued(&outcome, cx));
                    }
                    LoopEvent::CritiqueUnavailable { reason } => {
                        let _ = this.update(cx, |this, cx| {
                            if !std::mem::replace(&mut this.critique_warned, true) {
                                this.push_notice(reason, cx);
                            }
                        });
                    }
                    LoopEvent::Steered { text } => {
                        let _ = this.update(cx, |this, cx| this.on_steered(&text, cx));
                    }
                    LoopEvent::Error { message } => {
                        let _ = this.update(cx, |this, cx| this.on_error(&message, cx));
                    }
                    LoopEvent::CutOff { reason } => {
                        let _ = this.update(cx, |this, cx| this.on_cut_off(&reason, cx));
                    }
                    LoopEvent::Limited { message } => {
                        let _ = this.update(cx, |this, cx| this.on_limited(&message, cx));
                    }
                    LoopEvent::Nudged { notice } => {
                        // The nudge entered history; the human hears it
                        // too, quietly, local notice only.
                        let _ = this.update(cx, |this, cx| this.push_notice(notice, cx));
                    }
                    LoopEvent::Budgeted { message } => {
                        let _ = this.update(cx, |this, cx| this.on_budgeted(&message, cx));
                    }
                    LoopEvent::Done => break,
                        }
                    }
                    // Stop: leaving the loop drops the stream, and the
                    // turn's future with it (cancellation by
                    // construction).
                    Some(()) = stop_rx.recv() => {
                        stopped = true;
                        break;
                    }
                    ask = worker_asks.recv() => {
                        if let Some(ask) = ask {
                            let _ = this.update(cx, |this, cx| {
                                this.on_worker_ask_for_turn(
                                    ask.id,
                                    ask.call,
                                    ask.turn,
                                    cx,
                                )
                            });
                        }
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_millis(1))
                    .await;
            }
            drop(stream);
            let _ = this.update(cx, |this, cx| {
                // A stop closes model cards first; then the sweep
                // settles broker asks and any leftover model cards.
                if stopped {
                    this.on_stopped(cx);
                }
                this.sweep_turn_end_cards(turn_token, stopped, cx);
                this.flush_stream(cx);
                this.streaming = false;
                this.writing.clear();
                this.stop_tx = None;
                // The turn ended while the app was up: no round is
                // left to resume (#58).
                this.close_open_round();
                // Its last request is the one the chat keeps (#59).
                this.keep_last_sent();
                this.streaming_assistant = None;
                // The run's clock closes here. A queued follow-up
                // reopens it (accumulated); a plain completion leaves
                // the total showing until the next send starts fresh.
                this.end_run();
                // The turn is over: steering closes, the queue takes
                // over. The queued follow-ups run as one turn, right
                // now, the composer keeps whatever was typed meanwhile.
                this.steer_tx = None;
                // Steers the loop never read (sent in the instant
                // after its last look) aren't lost: they lead the next
                // message, or join the held queue after a stop.
                // An edit to the plan is not a request: it waits in the
                // plan for the next one (#69).
                let mut unread = std::mem::take(&mut this.steers_in_flight);
                unread.retain(|text| gertie_core::plan::edit_words(text).is_none());
                this.save_plan();
                // No running cards survive the turn, and the composer's
                // ghost text goes back to inviting a message, unless a
                // queued follow-up re-opens the turn below, which swaps
                // it again.
                this.tool_starts.clear();
                this.sync_composer_placeholder(cx);
                this.sessions = this.store.list_sessions().unwrap_or_default();
                this.sync_list(cx);
                // A stopped turn starts nothing: the queue is held
                // (the composer area says so) until the human sends it,
                // clears it, or sends a new message, which carries it.
                if stopped {
                    if let Some(session_id) = this.session_id {
                        for text in &unread {
                            let _ = this.store.enqueue_followup(session_id, text);
                        }
                    }
                    this.sync_queue();
                    cx.notify();
                } else {
                    this.send_queue(unread, cx);
                }
                // A finished turn, nothing queued behind it: memory may
                // learn from it once the chat goes quiet (#124).
                if !stopped && !this.streaming {
                    this.schedule_turn_extract(cx);
                }
            });
        })
        .detach();
    }

    /// Streams a delta into the round's assistant turn, creating its row
    /// (and database row) on the first delta.
    /// The model is reasoning (#174): the live line counts it, in
    /// place, so the clock keeps timing the whole think. No repaint
    /// here: reasoning streams fast, and the working tick repaints
    /// twice a second.
    pub(crate) fn on_thinking(&mut self, chars: usize) {
        let tokens = thinking_tokens(chars);
        if self.thinking.is_none() {
            // A think after a tool or a rate-limit wait: a new activity,
            // its own clock.
            self.set_activity("Thinking…");
        }
        self.thinking = Some(tokens);
        self.activity = format!("Thinking… {} tokens", crate::chat::grouped(tokens));
    }

    pub(crate) fn on_delta(&mut self, delta: &str, cx: &mut Context<Self>) {
        self.set_activity("Writing a reply…");
        let index = match self.streaming_assistant {
            Some(index) => index,
            None => {
                let db_id = self.session_id.and_then(|session_id| {
                    self.store
                        .append_message(session_id, self.last_db_id, Role::Assistant, "")
                        .ok()
                });
                if db_id.is_some() {
                    self.last_db_id = db_id;
                }
                self.turns.push(Turn::Message {
                    role: Role::Assistant,
                    text: String::new(),
                    db_id,
                });
                let index = self.turns.len() - 1;
                self.streaming_assistant = Some(index);
                self.stream_persisted = 0;
                // The list's item count is stale the moment a turn is
                // added, without a reset, scroll_to_end targets the old
                // end and the new turn renders below the viewport (the
                // "reply appeared only after I typed again" bug).
                self.list_state.reset(self.item_count());
                index
            }
        };

        // Tail mode handles following (no per-delta scroll_to_end, it
        // used to yank the viewport on every token). Persistence is
        // throttled: a SQLite write per delta would dominate streaming.
        if let Some(Turn::Message { text, db_id, .. }) = self.turns.get_mut(index) {
            text.push_str(delta);
            if text.len() - self.stream_persisted >= 2048
                && let Some(db_id) = *db_id
            {
                let _ = self.store.update_message(db_id, text);
                self.stream_persisted = text.len();
            }
        }
        // Repaints coalesce to the frame cadence: the growing row's
        // parse is real work, and deltas arrive in bursts. The turn's
        // transitions flush and notify regardless, so nothing sits
        // stale.
        let now = std::time::Instant::now();
        let due = match self.stream_notify {
            Some(last) => now.duration_since(last) >= STREAM_NOTIFY_CADENCE,
            None => true,
        };
        if due {
            self.stream_notify = Some(now);
            cx.notify();
        }
    }

    /// Writes the streaming row's unsaved tail to the store. Called when
    /// the stream changes shape, a tool starts, a prompt appears, the
    /// turn ends, so a reload always sees the full text.
    pub(crate) fn flush_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.streaming_assistant
            && let Some(Turn::Message { text, db_id, .. }) = self.turns.get_mut(index)
        {
            if text.len() > self.stream_persisted
                && let Some(db_id) = *db_id
            {
                let _ = self.store.update_message(db_id, text);
            }
            self.stream_persisted = text.len();
        }
        cx.notify();
    }

    /// A read-only tool started executing: give it a running card so the
    /// quiet parts of a turn still look alive.
    /// The round ended in tool calls. A round that wrote text already
    /// has its assistant row; one that wrote none gets an empty row
    /// in the store (no transcript bubble), so its results answer an
    /// assistant on reload instead of dropping out of the history.
    /// A call the model is still writing (#97): shown on the work side
    /// at once, numbered as its card will be, and spoken on the seam so
    /// a long edit doesn't read as "thinking".
    pub(crate) fn on_call_writing(
        &mut self,
        index: usize,
        name: String,
        detail: Option<(String, String)>,
        chars: usize,
        cx: &mut Context<Self>,
    ) {
        match self.writing.iter_mut().find(|call| call.index == index) {
            Some(call) => {
                call.name = name;
                call.detail = detail.or(call.detail.take());
                call.chars = chars;
            }
            None => self.writing.push(Writing {
                index,
                name,
                detail,
                chars,
                written: false,
            }),
        }
        if let Some(call) = self.writing.iter().find(|call| call.index == index) {
            self.set_activity(call.label());
        }
        cx.notify();
    }

    /// The call `name` started or asked to: its writing row (the
    /// earliest of that name, calls run in the order they were written)
    /// gives way to the real card.
    fn settle_writing(&mut self, name: &str) {
        if let Some(at) = self.writing.iter().position(|call| call.name == name) {
            self.writing.remove(at);
        }
    }

    pub(crate) fn on_tools_called(&mut self, calls: Vec<ToolCall>, cx: &mut Context<Self>) {
        // The reply is whole: what is still listed is written and
        // waits its turn to run (#97).
        for call in &mut self.writing {
            call.written = true;
        }
        // The round is on record before any of its calls run (#58).
        self.open_round = Some(gertie_core::OpenRound {
            calls,
            fingerprints: Vec::new(),
        });
        self.save_open_round();
        self.flush_stream(cx);
        if self.streaming_assistant.is_some() {
            return;
        }
        if let Some(session_id) = self.session_id
            && let Ok(db_id) =
                self.store
                    .append_message(session_id, self.last_db_id, Role::Assistant, "")
        {
            self.last_db_id = Some(db_id);
        }
    }

    pub(crate) fn on_tool_started(&mut self, call: ToolCall, cx: &mut Context<Self>) {
        self.set_activity(crate::tools_ui::step_words(
            &call.name,
            &call.arguments,
            true,
        ));
        // The write's before-content: captured here, before the tool
        // can run, so the card's diff is the real change however many
        // frames later it renders.
        if call.name == "write_file"
            && let Some(content) = self.current_file_content(&call)
        {
            self.before_contents.insert(call.id.clone(), content);
        }
        self.settle_writing(&call.name);
        // The card's clock starts here: read-only tools never prompt,
        // so their whole visible life is this card.
        self.tool_starts.insert(call.id.clone(), Instant::now());
        if call.name.starts_with("agent_") {
            // The leader's stream parks inside this call while its
            // worker runs; the tick reads the worker's steps from the
            // progress handle and speaks them on the line.
            self.active_worker_call = Some(call.id.clone());
        }
        // The label just set is this new card's own: the echo flag
        // makes the row yield to the card (while the user is pinned
        // to the bottom), until a worker step or a delta speaks.
        self.activity_echoes_card = true;
        self.flush_stream(cx);
        self.streaming_assistant = None;
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Running,
            auto_approved: true,
            worker: false,
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// A mutating tool wants to run: park the request id on the card
    /// until the human answers through the broker. The status names
    /// what it waits on (a pending card must never read as a stall),
    /// and the write's before-content is captured now, the file
    /// untouched, so the review diff is the real change.
    pub(crate) fn on_tool_requested(&mut self, id: u64, call: ToolCall, cx: &mut Context<Self>) {
        self.settle_writing(&call.name);
        // What the call's file looks like as its card is shown, kept
        // with the round: a reopen compares against it (#58). A
        // resumed card keeps the fingerprint from before the quit.
        if let Some(round) = self.open_round.as_mut()
            && !round
                .fingerprints
                .iter()
                .any(|(known, _)| *known == call.id)
            && let Some(print) = gertie_core::target_fingerprint(&call, &self.workspace_root)
        {
            round.fingerprints.push((call.id.clone(), print));
            self.save_open_round();
        }
        let label = crate::tools_ui::action_label(&call.name, &call.arguments, true);
        if call.name == "ask_user" {
            // The ask's card is the question itself; "waiting on you"
            // on top would read "waiting on you: asking you".
            self.set_activity(label);
        } else if call.name == gertie_core::PLAN_TOOL {
            self.set_activity("Waiting for your go".to_string());
            self.note_plan_written(cx);
            self.work_tab = super::plan_view::WorkTab::Plan;
        } else {
            self.set_activity(format!("Waiting on you: {label}"));
        }
        if call.name.starts_with("agent_") {
            // Once approved, the worker's steps surface through the
            // tick; while the ask pends, waiting_on_human keeps the
            // ask's own line up.
            self.active_worker_call = Some(call.id.clone());
        }
        if call.name == "write_file"
            && let Some(content) = self.current_file_content(&call)
        {
            self.before_contents.insert(call.id.clone(), content);
        }
        self.flush_stream(cx);
        self.streaming_assistant = None;
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Pending(id),
            auto_approved: false,
            worker: false,
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// A subagent's ask, arriving via the broker subscription, same
    /// card, labeled.
    /// Same as `on_worker_ask`, tagging which turn token owns the ask so
    /// turn-end cleanup never touches another chat's or another turn's ask.
    pub(crate) fn on_worker_ask_for_turn(
        &mut self,
        id: u64,
        call: ToolCall,
        owner_turn: Option<gertie_core::TurnToken>,
        cx: &mut Context<Self>,
    ) {
        if let Some(owner_turn) = owner_turn {
            self.worker_ask_owners.insert(id, owner_turn);
        }
        // Dedupe: an id already shown as a Pending card never gets a twin.
        if self.turns.iter().any(|t| {
            matches!(
                t,
                Turn::Tool {
                    worker: true,
                    status: ToolStatus::Pending(existing),
                    ..
                } if *existing == id
            )
        }) {
            return;
        }
        let label = crate::tools_ui::action_label(&call.name, &call.arguments, true);
        self.set_activity(format!("A worker needs you: {label}"));
        if call.name == "write_file"
            && let Some(content) = self.current_file_content(&call)
        {
            self.before_contents.insert(call.id.clone(), content);
        }
        self.flush_stream(cx);
        self.streaming_assistant = None;
        self.turns.push(Turn::Tool {
            call,
            status: ToolStatus::Pending(id),
            auto_approved: false,
            worker: true,
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// The tool finished; show the outcome and persist the row so reloads
    /// and the next request see the same thing the model did.
    pub(crate) fn on_tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &str,
        result: &str,
        images: &[String],
        cx: &mut Context<Self>,
    ) {
        // The tool is done: the status says what was done, in the
        // card's own words. The arguments ride the event (the loop
        // owns the call when it emits), so the label is always
        // specific, never the bare verb a transcript scrape degrades
        // to when it misses. The row holds the done label while the
        // model chews on the result; the model's narration, when it
        // comes, lives in the transcript where prose belongs.
        self.set_activity(crate::tools_ui::step_words(name, arguments, false));
        if name.starts_with("agent_") {
            // The worker's run is over: its steps leave the progress
            // map, the line belongs to the leader again.
            self.active_worker_call = None;
            let spent = self.worker_progress.usage(call_id);
            self.turn_spend.1 += spent.input + spent.output;
            self.worker_progress.clear(call_id);
        }
        // The card's clock retires with the card.
        if let Some(started) = self.tool_starts.remove(call_id) {
            self.tool_times
                .insert(call_id.to_string(), started.elapsed());
        }
        self.before_contents.remove(call_id);
        self.streaming_assistant = None;

        // Mark the card done, remembering which one it is, the
        // persisted row's id lands on it below, so a palette hit on
        // this result can find the card after a reload too.
        let mut done_index: Option<usize> = None;
        for (index, turn) in self.turns.iter_mut().enumerate() {
            if let Turn::Tool { call, status, .. } = turn
                && call.id == call_id
            {
                *status = ToolStatus::Done(result.to_string());
                done_index = Some(index);
            }
        }
        // The status column's facts: touched files, consulted memory,
        // the model's stated goal and next step. The fold bumps the
        // facts version; without a notify the column keeps its
        // last-rendered state until some other repaint happens (the
        // live-update bug the hand test caught).
        self.fold_status_tool(name, arguments, result);
        if name == gertie_core::PLAN_TOOL {
            self.note_plan_written(cx);
        } else if self.plan.exists() {
            // The call joined the step it was made for.
            self.save_plan();
        }
        cx.notify();

        // A tool's images (#50) land beside the user's attachments;
        // the row keeps their paths. One that can't be written lives
        // for this turn only.
        let saved: Vec<std::path::PathBuf> = self
            .attachments_dir
            .as_deref()
            .map(|dir| {
                images
                    .iter()
                    .filter_map(|image| gertie_core::save_data_url(dir, image))
                    .collect()
            })
            .unwrap_or_default();
        // What the conversation shows of it: those images, a `show`
        // call's file, an SVG it wrote.
        self.note_tool_media(call_id, name, arguments, result, &saved, None);
        self.refresh_pictures(cx);
        let mut row = None;
        if let Some(session_id) = self.session_id
            && let Ok(db_id) = self.store.append_tool_result_with_images(
                session_id,
                self.last_db_id,
                call_id,
                name,
                arguments,
                result,
                &saved,
            )
        {
            self.last_db_id = Some(db_id);
            row = Some(db_id);
            if let Some(index) = done_index
                && let Turn::Tool {
                    db_id: turn_db_id, ..
                } = &mut self.turns[index]
            {
                *turn_db_id = Some(db_id);
            }
        }
        // A page the model created (or one on screen it changed)
        // renders as a mockup, in the background.
        self.render_written_page(call_id, name, arguments, result, row, cx);
        // The thinking row appears here (item count grew by one), so a
        // reset, not just a scroll, keeps the tail pinned.
        self.sync_list(cx);
    }

    /// The critique came back (#172). Its step holds the report; the
    /// smaller findings are said in the conversation too, since nobody
    /// acts on them unless the user asks. The critic's requests are a
    /// worker's, so its spend joins the session's here.
    fn on_critiqued(&mut self, outcome: &gertie_core::CritiqueOutcome, cx: &mut Context<Self>) {
        let spent = outcome.usage;
        self.usage.0 += spent.input;
        self.usage.1 += spent.output;
        if let Some(session) = self.session_id {
            let _ = self
                .store
                .add_usage(session, spent.input, spent.output, spent.cached);
        }
        if let Some(notice) = outcome.notice() {
            self.push_notice(notice, cx);
        }
        cx.notify();
    }

    /// Loop-level failures (provider exhausted retries, round budget hit)
    /// surface in the transcript like any other turn.
    /// History shrank mid-turn: tell the user honestly, a muted notice
    /// card, not hidden magic. Not persisted: DB rows stay whole, the
    /// compaction is the in-memory view (a reload restores full history
    /// and the loop re-compacts if the threshold trips again).
    /// The session's repo map (#41): one per session and root, so a new
    /// chat or a re-rooted tab renders a fresh one, and every later turn
    /// of the session, after any switch away and back, reuses the frozen
    /// text. None when the map is off.
    /// What the turn's workspace state is gathered from (#55): the
    /// folder, and the last check as of now. None when it's off.
    pub(crate) fn workspace_state_source(&self) -> Option<gertie_core::WorkspaceStateSource> {
        if !self.workspace_state {
            return None;
        }
        let root = self.workspace_root.clone();
        let last_check =
            self.last_check
                .map(|(passed, at)| gertie_tools::workspace_state::LastCheck {
                    passed,
                    ago: at.elapsed(),
                });
        Some(Arc::new(move || {
            gertie_tools::workspace_state::gather(&root, last_check)
        }))
    }

    pub(crate) fn repo_map_for_turn(&mut self) -> Option<gertie_core::repo_map::SessionMap> {
        let budget = self.repo_map_budget?;
        let fresh = || {
            gertie_core::repo_map::SessionMap::new(
                gertie_tools::repo_map::RepoMap::for_root(&self.workspace_root),
                budget,
            )
        };
        Some(match self.session_id {
            Some(session) => self
                .session_maps
                .entry((session, self.workspace_root.clone()))
                .or_insert_with(fresh)
                .clone(),
            None => fresh(),
        })
    }

    pub(crate) fn on_compacted(&mut self, kept: usize, total: usize, cx: &mut Context<Self>) {
        let session_id = self.session_id;
        if let Some(session_id) = session_id
            && let Some(pass) = self.maybe_extract(session_id, "compaction", cx)
        {
            pass.detach();
        }
        // Mid-run (the loop's own compaction) the activity row says so;
        // an idle /compact must not start the run clock, nothing runs.
        if self.streaming {
            self.set_activity("Context compacted");
        }
        self.turns.push(Turn::Message {
            role: Role::System,
            text: format!(
                "⟳ context compacted, {kept} of {total} messages kept: the original \
                 request, prefix lines of the omitted turns, and the live tail. \
                 read_session retrieves any omitted message in full."
            ),
            db_id: None,
        });
        self.sync_list(cx);
    }

    /// A steered message joined the running turn at a round boundary:
    /// persist and bubble it exactly like a send-time row, the loop
    /// owns the in-memory history, the DB row is ours.
    pub(crate) fn on_steered(&mut self, text: &str, cx: &mut Context<Self>) {
        // It joined: no longer in flight.
        if let Some(index) = self.steers_in_flight.iter().position(|sent| sent == text) {
            self.steers_in_flight.remove(index);
        }
        // No activity change, a steer doesn't alter what's happening,
        // but the quiet gauge restarts all the same: something happened.
        self.last_event_at = Instant::now();
        if gertie_core::plan::edit_words(text).is_some() {
            self.save_plan();
        } else {
            self.fold_status_user(text);
        }
        cx.notify();
        let db_id = match self.session_id {
            Some(session_id) => {
                let db_id = self
                    .store
                    .append_message(session_id, self.last_db_id, Role::User, text)
                    .ok();
                if db_id.is_some() {
                    self.last_db_id = db_id;
                }
                db_id
            }
            None => None,
        };
        // A steer joins the running turn; it never starts one.
        if let Some(id) = db_id {
            self.steer_rows.insert(id);
        }
        self.turns.push(Turn::Message {
            role: Role::User,
            text: text.to_string(),
            db_id,
        });
        self.sync_list(cx);
    }

    /// A steer landing in the running turn, for tests.
    pub fn steer_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        self.on_steered(text, cx);
    }

    /// Asks the running turn to stop; the turn's loop does the rest.
    pub fn stop_turn(&mut self, cx: &mut Context<Self>) {
        if let Some(stop) = &self.stop_tx {
            let _ = stop.send(());
            self.set_activity("Stopping…");
            cx.notify();
        } else if let Some((_, first)) = self.after_setup.take() {
            // Its worktree is still being set up: the message never
            // went, so it comes back.
            self.stopped_by_hand = true;
            let text = self.restore_marker_chips(&first.stored, cx);
            self.hand_back(&text, cx);
            self.push_notice(
                "Stopped before the message went out. The setup command runs to its end.",
                cx,
            );
        }
    }

    /// The turn was stopped: every card still waiting or running
    /// closes as stopped (persisted like any result), and the model's
    /// history gets an answer for each call it made, so the next
    /// request is a legal one.
    pub(crate) fn on_stopped(&mut self, cx: &mut Context<Self>) {
        const STOPPED: &str = "error: stopped by the user";
        self.flush_stream(cx);
        let open: Vec<usize> = self
            .turns
            .iter()
            .enumerate()
            .filter_map(|(index, turn)| match turn {
                Turn::Tool {
                    call,
                    status: ToolStatus::Pending(_) | ToolStatus::Running,
                    worker: false,
                    ..
                } if !Self::is_ui_only_card(call) => Some(index),
                _ => None,
            })
            .collect();
        for index in open {
            self.close_model_card_at_turn_end(index, STOPPED, cx);
        }
        // Worker cards are settled by `sweep_turn_end_cards` (real broker
        // outcomes, never fabricated tool rows). UI-only cards such as
        // `mode_confirm` and `memory_proposal` stay Pending and clickable.
        gertie_core::close_unanswered_calls(&mut self.history.blocking_lock(), STOPPED);
        self.approval_replies.clear();
        self.active_worker_call = None;
        self.stopped_by_hand = true;
        self.push_notice("Stopped.", cx);
    }

    pub(crate) fn on_error(&mut self, message: &str, cx: &mut Context<Self>) {
        self.flush_stream(cx);
        self.set_activity("Something went wrong");
        self.persist_stream_note(format!("[error] {message}"));
        self.list_state.reset(self.item_count());
        self.list_state.scroll_to_end();
        cx.notify();
    }

    /// The reply was cut off before it finished (#66): its text stays,
    /// and a note under it says why. None of its tool calls ran, so
    /// there is nothing to undo; the next message starts a fresh turn.
    pub(crate) fn on_cut_off(&mut self, reason: &gertie_core::CutOff, cx: &mut Context<Self>) {
        self.flush_stream(cx);
        // Calls the cut-off reply was writing never run (#66, #97); the
        // note below says so, and their rows go.
        self.writing.clear();
        self.set_activity("The reply was cut off");
        self.persist_stream_note(reason.note());
        self.list_state.reset(self.item_count());
        self.list_state.scroll_to_end();
        cx.notify();
    }

    /// The turn ended on the provider's rate limit: like an error, but
    /// the state persists, the ask is "wait, then continue", so the
    /// session goes Limited (badge on the row, Resume affordance) and
    /// comes back clear on resume or the next send.
    pub(crate) fn on_limited(&mut self, message: &str, cx: &mut Context<Self>) {
        self.flush_stream(cx);
        self.set_activity("Rate limited, pick it up when you're ready");
        // A fresh limit is a fresh decision: no stale snooze from the
        // round before survives it.
        self.snoozed = None;
        self.persist_stream_note(format!("[limited] {message}"));
        if let Some(session_id) = self.session_id {
            let _ = self.store.set_session_limited(session_id, true);
            self.sessions = self.store.list_sessions().unwrap_or_default();
        }
        self.list_state.reset(self.item_count());
        self.list_state.scroll_to_end();
        cx.notify();
    }

    /// The turn ended on the round budget's grace window closing:
    /// identical shape to a rate limit (pause, persist, resume bar),
    /// different words. Like the limit, a fresh budget pause clears any
    /// stale snooze; if the model wraps up in the grace window instead,
    /// the turn ends Done and nothing here ever runs.
    fn on_budgeted(&mut self, message: &str, cx: &mut Context<Self>) {
        self.flush_stream(cx);
        self.set_activity(
            if message.starts_with(gertie_core::failures::STUCK_OPENING) {
                "Gertie is stuck, pick it up when you're ready"
            } else if message.starts_with(gertie_core::agent_loop::LIMIT_OPENING) {
                "Token limit reached, pick it up when you're ready"
            } else {
                "Round budget reached, pick it up when you're ready"
            },
        );
        self.snoozed = None;
        self.persist_stream_note(format!("[paused] {message}"));
        if let Some(session_id) = self.session_id {
            let _ = self.store.set_session_limited(session_id, true);
            self.sessions = self.store.list_sessions().unwrap_or_default();
        }
        self.list_state.reset(self.item_count());
        self.list_state.scroll_to_end();
        cx.notify();
    }

    /// Appends a terminal note (`[error] …` / `[limited] …`) to the
    /// assistant message in flight, or opens a fresh assistant row with
    /// it when nothing streamed.
    fn persist_stream_note(&mut self, rendered: String) {
        match self.streaming_assistant {
            Some(index) => {
                let persisted =
                    if let Some(Turn::Message { text, db_id, .. }) = self.turns.get_mut(index) {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(&rendered);
                        db_id.map(|db_id| (db_id, text.clone()))
                    } else {
                        None
                    };
                if let Some((db_id, text)) = persisted {
                    let _ = self.store.update_message(db_id, &text);
                }
            }
            None => self.turns.push(Turn::Message {
                role: Role::Assistant,
                text: rendered,
                db_id: None,
            }),
        }
    }

    /// Resume on a limited or budget-paused session: a new turn with no
    /// new user message, history already ends with what the model
    /// should continue from (the user's ask, the tool result of the
    /// round that got rate-limited, or the budget's wrap-up nudge). The
    /// flag clears up front; if the resume hits the limit again, the
    /// turn ends limited once more.
    pub(crate) fn resume_clicked(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            return;
        };
        if self.streaming {
            return;
        }
        // Resuming by hand supersedes any snooze; the pending timer
        // finds the field cleared and no-ops.
        self.snoozed = None;
        let _ = self.store.set_session_limited(session_id, false);
        self.sessions = self.store.list_sessions().unwrap_or_default();
        self.drive_turn(None, Vec::new(), cx);
    }

    fn save_open_round(&self) {
        if let (Some(session_id), Some(round)) = (self.session_id, &self.open_round) {
            let _ = self.store.save_open_round(session_id, round);
        }
    }

    fn close_open_round(&mut self) {
        self.open_round = None;
        self.stale_calls.clear();
        if let Some(session_id) = self.session_id {
            let _ = self.store.clear_open_round(session_id);
        }
    }

    /// A chat opened with a round its last turn never finished (#58):
    /// the app closed while a card waited, or mid-call. The turn picks
    /// up from that round: its unanswered calls run first, each that
    /// asks showing its card again, then the model continues. A card
    /// whose file changed meanwhile says so.
    pub(crate) fn resume_open_round(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        if self.streaming || self.session_id != Some(session_id) {
            return;
        }
        let Some(round) = self.store.open_round(session_id) else {
            return;
        };
        let answered: std::collections::HashSet<String> = self
            .history
            .blocking_lock()
            .iter()
            .filter_map(|message| message.tool_call_id.clone())
            .collect();
        let calls = round.unanswered(&answered);
        if calls.is_empty() {
            // Every call had its answer: the turn ended after its
            // last result, with nothing left to wait on.
            let _ = self.store.clear_open_round(session_id);
            return;
        }
        self.stale_calls = calls
            .iter()
            .filter(|call| {
                round.fingerprints.iter().any(|(id, print)| {
                    *id == call.id
                        && gertie_core::target_fingerprint(call, &self.workspace_root).as_ref()
                            != Some(print)
                })
            })
            .map(|call| call.id.clone())
            .collect();
        self.open_round = Some(round);
        self.resume_calls = calls;
        self.push_notice(
            "Picking up where this chat left off: Gertie closed while a step was waiting.",
            cx,
        );
        self.drive_turn(None, Vec::new(), cx);
    }

    /// Snooze on the limited bar: the human asks for the resume later,
    /// [`SNOOZE_MINUTES`] out, one shot, this app run. A deferred
    /// click, not an auto-resume: nothing here re-arms itself, so every
    /// cycle still starts with a human.
    pub(crate) fn snooze_clicked(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id else {
            return;
        };
        if self.streaming {
            return;
        }
        self.snoozed = Some(session_id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(SNOOZE_MINUTES * 60))
                .await;
            let _ = this.update(cx, |this, cx| this.snooze_fired(session_id, cx));
        })
        .detach();
    }
}

/// A call the model is still writing (#97), as the work side shows it.
/// Never persisted: it becomes a card when the call starts, and goes
/// when the round or the turn ends without it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Writing {
    /// Its place among the reply's calls.
    pub index: usize,
    pub name: String,
    /// What it's about (the path, the command, the search) once its
    /// arguments say: the argument's key and value.
    pub detail: Option<(String, String)>,
    pub chars: usize,
    /// The reply is complete and the call waits its turn to run.
    pub written: bool,
}

impl Writing {
    /// The file it's about, when its detail is a path.
    pub fn path(&self) -> Option<&str> {
        self.detail
            .as_ref()
            .filter(|(key, _)| key == "path" || key == "file_path")
            .map(|(_, value)| value.as_str())
    }

    /// The arguments a label reads the call from: just its detail.
    pub fn arguments(&self) -> String {
        match &self.detail {
            Some((key, value)) => serde_json::json!({ key: value }).to_string(),
            None => "{}".into(),
        }
    }

    /// What the call will do, in words, before it has run: the tool's
    /// own label once its detail is known, a plain placeholder until
    /// then, never the tool's name.
    pub fn doing(&self) -> String {
        if self.detail.is_some() {
            return crate::tools_ui::step_words(&self.name, &self.arguments(), true)
                .replace('`', "")
                .trim_end_matches('…')
                .to_string();
        }
        let thing = match self.name.as_str() {
            "bash" => "a command".to_string(),
            "edit_file" => "an edit".to_string(),
            "write_file" => "a file".to_string(),
            "read_file" => "a read".to_string(),
            "grep" | "glob" | "search_history" | "search_memory" | "repo_map" => {
                "a search".to_string()
            }
            "web_fetch" => "a page to fetch".to_string(),
            "nostr_post" => "a nostr post".to_string(),
            "nostr_read" => "a nostr read".to_string(),
            "web_search" => "a web search".to_string(),
            name => match name.strip_prefix("agent_") {
                Some(agent) => format!("the {agent} agent"),
                None => "the next step".to_string(),
            },
        };
        format!("Preparing {thing}")
    }

    pub fn label(&self) -> String {
        if self.written {
            return format!("Next: {}", self.doing());
        }
        let size = if self.chars >= 1000 {
            format!("{:.1}k characters", self.chars as f64 / 1000.)
        } else {
            format!("{} characters", self.chars)
        };
        format!("{}, {size} so far", self.doing())
    }
}

/// Reasoning characters as tokens: about four to a token, the same
/// estimate the loop uses for its own budget. Providers send no count
/// until the reply ends, so the live line estimates.
pub(crate) fn thinking_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

#[cfg(test)]
mod writing_tests {
    use super::Writing;

    fn writing(name: &str, detail: Option<(&str, &str)>) -> Writing {
        Writing {
            index: 0,
            name: name.into(),
            detail: detail.map(|(key, value)| (key.into(), value.into())),
            chars: 40,
            written: false,
        }
    }

    /// #97: a call says what it will do in words, never its tool's name:
    /// a placeholder until its detail arrives, then the tool's label.
    #[test]
    fn a_call_being_written_is_named_in_words() {
        assert_eq!(writing("bash", None).doing(), "Preparing a command");
        assert_eq!(writing("edit_file", None).doing(), "Preparing an edit");
        assert_eq!(
            writing("agent_explore", None).doing(),
            "Preparing the explore agent"
        );
        assert_eq!(
            writing("mystery_tool", None).doing(),
            "Preparing the next step"
        );
        let command = writing("bash", Some(("command", "cargo test")));
        // A command reads as what it does (#141).
        assert_eq!(command.doing(), "Running the tests");
        assert!(!command.doing().contains("bash"), "{}", command.doing());
        let edit = writing("edit_file", Some(("path", "src/chat.rs")));
        assert_eq!(edit.path(), Some("src/chat.rs"));
        assert_eq!(command.path(), None, "a command is not a file");
        assert!(
            edit.label().ends_with("40 characters so far"),
            "{}",
            edit.label()
        );
    }
}
