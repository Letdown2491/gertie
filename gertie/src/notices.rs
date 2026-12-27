//! Desktop notifications (#57): a chat that waits on you, or a long
//! turn that ends, says so outside the window, but only while Gertie
//! is not the focused window. Inside it, the face, the sidebar marks
//! and the status column already say it; a notification there is
//! noise.
//!
//! The rules are a pure state machine ([`Notices`]) fed what each open
//! chat shows; what it decides goes to a [`Desk`], the desktop's
//! notification server in the app and a recorder in tests. `gertie
//! run` (headless) has no window and no shell, so it never notifies.

use gertie_core::SessionId;
use std::collections::HashMap;
use std::time::Duration;

/// A turn shorter than this ends without a notification: you were
/// probably still looking.
pub const LONG_TURN: Duration = Duration::from_secs(30);

/// Which notifications go out, the Settings › Chat choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotifyChoice {
    /// Waiting on you, and long turns that end.
    #[default]
    All,
    /// Only a chat waiting on you.
    Waiting,
    Off,
}

impl NotifyChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            NotifyChoice::All => "all",
            NotifyChoice::Waiting => "waiting",
            NotifyChoice::Off => "off",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "all" => Some(NotifyChoice::All),
            "waiting" => Some(NotifyChoice::Waiting),
            "off" => Some(NotifyChoice::Off),
            _ => None,
        }
    }
}

/// The choice in force, process-wide: Settings changes it, every
/// window reads it.
static CHOICE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn choice() -> NotifyChoice {
    match CHOICE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => NotifyChoice::Waiting,
        2 => NotifyChoice::Off,
        _ => NotifyChoice::All,
    }
}

pub fn set_choice(choice: NotifyChoice) {
    let value = match choice {
        NotifyChoice::All => 0,
        NotifyChoice::Waiting => 1,
        NotifyChoice::Off => 2,
    };
    CHOICE.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// What one open chat shows right now, as far as notifications care.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatSignal {
    pub session: SessionId,
    pub title: String,
    pub streaming: bool,
    /// The first card waiting on you: its question or action.
    pub waiting: Option<String>,
    /// The face's settled word ("done", "check failed", "stopped"…).
    pub verb: &'static str,
    /// How long the run took, read when it ends.
    pub elapsed: Duration,
}

/// What the desk is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// Post, or replace this chat's earlier notification.
    Show {
        session: SessionId,
        title: String,
        body: String,
    },
    /// Take this chat's notification back.
    Withdraw { session: SessionId },
}

/// Where notices go.
pub trait Desk {
    fn tell(&mut self, notice: Notice);
}

/// A desk that drops everything: the default until the app installs
/// the real one, so tests never reach the desktop.
pub struct Quiet;

impl Desk for Quiet {
    fn tell(&mut self, _notice: Notice) {}
}

#[derive(Default)]
struct Seen {
    streaming: bool,
    waiting: bool,
    /// A notification for this chat is up.
    posted: bool,
}

/// The rules. Edges, not levels: a chat that stays waiting posts once,
/// and a state that began while Gertie was focused never posts later.
#[derive(Default)]
pub struct Notices {
    chats: HashMap<SessionId, Seen>,
}

impl Notices {
    /// One chat's latest state. `focused` is whether Gertie's window
    /// has focus now.
    pub fn observe(
        &mut self,
        chat: &ChatSignal,
        focused: bool,
        choice: NotifyChoice,
    ) -> Vec<Notice> {
        let seen = self.chats.entry(chat.session).or_default();
        let began_waiting = chat.waiting.is_some() && !seen.waiting;
        let stopped_waiting = chat.waiting.is_none() && seen.waiting;
        let finished = seen.streaming && !chat.streaming;
        seen.streaming = chat.streaming;
        seen.waiting = chat.waiting.is_some();

        let mut notices = Vec::new();
        let quiet = focused || choice == NotifyChoice::Off;
        if let Some(what) = chat.waiting.as_ref().filter(|_| began_waiting && !quiet) {
            seen.posted = true;
            notices.push(Notice::Show {
                session: chat.session,
                title: chat.title.clone(),
                body: format!("Waiting on you: {what}"),
            });
        } else if finished
            && !quiet
            && choice == NotifyChoice::All
            && chat.elapsed >= LONG_TURN
            && chat.waiting.is_none()
        {
            // Replaces a waiting notification the turn left up.
            seen.posted = true;
            notices.push(Notice::Show {
                session: chat.session,
                title: chat.title.clone(),
                body: ended(chat.verb).to_string(),
            });
        } else if stopped_waiting && seen.posted {
            // Answered or stopped some other way: what it asked is no
            // longer true.
            seen.posted = false;
            notices.push(Notice::Withdraw {
                session: chat.session,
            });
        }
        notices
    }

    /// Gertie got the focus back: every notification it posted is
    /// withdrawn, you are looking now.
    pub fn focused(&mut self) -> Vec<Notice> {
        let mut notices: Vec<Notice> = self
            .chats
            .iter_mut()
            .filter(|(_, seen)| seen.posted)
            .map(|(session, seen)| {
                seen.posted = false;
                Notice::Withdraw { session: *session }
            })
            .collect();
        notices.sort_by_key(|notice| match notice {
            Notice::Withdraw { session } | Notice::Show { session, .. } => *session,
        });
        notices
    }

    /// The chat was closed or settled: forget it.
    pub fn forget(&mut self, session: SessionId) {
        self.chats.remove(&session);
    }
}

/// The chat that just ended left the way free for a card of the Slate
/// (#71). It replaces that chat's own "done".
pub fn ready(session: SessionId, card: &str, choice: NotifyChoice) -> Option<Notice> {
    (choice == NotifyChoice::All).then(|| Notice::Show {
        session,
        title: card.to_string(),
        body: "Ready to start: what it waited for is done.".into(),
    })
}

/// The body of a finished turn's notification: the face's words.
fn ended(verb: &str) -> &'static str {
    match verb {
        "stopped" => "Stopped short.",
        "cut off" => "Cut off before the reply finished.",
        "stuck" => "Stuck: the same failure five times.",
        "check failed" => "Done, but the check failed.",
        _ => "Done.",
    }
}

/// The body as plain text for the notification server, which reads a
/// body as markup (links, and `<img>` that loads a local file): the
/// waiting step's words come from the model (a file name, a command).
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
fn markup_escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The desktop's notification server (freedesktop notifications over
/// D-Bus). Posting and withdrawing talk to the session bus, so both
/// run on one thread of their own; a click comes back as the chat's
/// session on `clicked`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub struct SystemDesk {
    orders: std::sync::mpsc::Sender<Notice>,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl SystemDesk {
    pub fn start(clicked: futures_channel::mpsc::UnboundedSender<SessionId>) -> Option<Self> {
        let (orders, inbox) = std::sync::mpsc::channel::<Notice>();
        std::thread::Builder::new()
            .name("notices".into())
            .spawn(move || {
                let mut up: HashMap<SessionId, notify_rust::NotificationHandle> = HashMap::new();
                for notice in inbox {
                    match notice {
                        Notice::Show {
                            session,
                            title,
                            body,
                        } => {
                            let replaces = up.remove(&session).map(|handle| handle.id());
                            let mut note = notify_rust::Notification::new();
                            note.appname("Gertie")
                                .summary(&title)
                                .body(&markup_escaped(&body))
                                .icon("io.github.Letdown2491.gertie")
                                .action("default", "Open");
                            if let Some(id) = replaces {
                                note.id(id);
                            }
                            let handle = match note.show() {
                                Ok(handle) => handle,
                                Err(error) => {
                                    eprintln!("warning: could not post a notification: {error}");
                                    continue;
                                }
                            };
                            // One listener per notification id: a
                            // replacement keeps its id, and the
                            // listener already waiting hears it.
                            if replaces != Some(handle.id()) {
                                let id = handle.id();
                                let clicked = clicked.clone();
                                let _ = std::thread::Builder::new()
                                    .name("notice-click".into())
                                    .spawn(move || {
                                        let _ = notify_rust::handle_action(
                                            id,
                                            move |action: &notify_rust::ActionResponse| {
                                                // The body or its one button: both
                                                // open the chat.
                                                if let notify_rust::ActionResponse::Custom(_) =
                                                    action
                                                {
                                                    let _ = clicked.unbounded_send(session);
                                                }
                                            },
                                        );
                                    });
                            }
                            up.insert(session, handle);
                        }
                        Notice::Withdraw { session } => {
                            if let Some(handle) = up.remove(&session) {
                                handle.close();
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Self { orders })
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl Desk for SystemDesk {
    fn tell(&mut self, notice: Notice) {
        let _ = self.orders.send(notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_reaches_the_desktop_as_plain_text() {
        assert_eq!(
            markup_escaped("Running cat <a> & <img src=\"/x.png\">"),
            "Running cat &lt;a&gt; &amp; &lt;img src=\"/x.png\"&gt;"
        );
    }

    fn chat(streaming: bool, waiting: Option<&str>) -> ChatSignal {
        ChatSignal {
            session: SessionId(7),
            title: "Fix the parser".into(),
            streaming,
            waiting: waiting.map(str::to_string),
            verb: "done",
            elapsed: Duration::from_secs(90),
        }
    }

    const AWAY: bool = false;
    const HERE: bool = true;

    #[test]
    fn an_ask_while_away_posts_once() {
        let mut notices = Notices::default();
        assert!(
            notices
                .observe(&chat(true, None), AWAY, NotifyChoice::All)
                .is_empty()
        );
        let posted = notices.observe(
            &chat(true, Some("Writing CHANGELOG.md")),
            AWAY,
            NotifyChoice::All,
        );
        assert_eq!(
            posted,
            [Notice::Show {
                session: SessionId(7),
                title: "Fix the parser".into(),
                body: "Waiting on you: Writing CHANGELOG.md".into(),
            }]
        );
        assert!(
            notices
                .observe(
                    &chat(true, Some("Writing CHANGELOG.md")),
                    AWAY,
                    NotifyChoice::All
                )
                .is_empty(),
            "a chat that stays waiting does not repeat"
        );
    }

    #[test]
    fn an_ask_while_focused_never_posts() {
        let mut notices = Notices::default();
        assert!(
            notices
                .observe(&chat(true, Some("Writing a")), HERE, NotifyChoice::All)
                .is_empty()
        );
        assert!(
            notices
                .observe(&chat(true, Some("Writing a")), AWAY, NotifyChoice::All)
                .is_empty(),
            "an ask you saw arrive does not post once you look away"
        );
    }

    #[test]
    fn focus_withdraws_what_was_posted() {
        let mut notices = Notices::default();
        notices.observe(&chat(true, Some("Writing a")), AWAY, NotifyChoice::All);
        assert_eq!(
            notices.focused(),
            [Notice::Withdraw {
                session: SessionId(7)
            }]
        );
        assert!(notices.focused().is_empty(), "withdrawn once");
    }

    #[test]
    fn a_long_turn_ending_away_posts_its_outcome() {
        let mut notices = Notices::default();
        notices.observe(&chat(true, None), AWAY, NotifyChoice::All);
        let ended = ChatSignal {
            verb: "check failed",
            ..chat(false, None)
        };
        assert_eq!(
            notices.observe(&ended, AWAY, NotifyChoice::All),
            [Notice::Show {
                session: SessionId(7),
                title: "Fix the parser".into(),
                body: "Done, but the check failed.".into(),
            }]
        );
    }

    #[test]
    fn a_short_turn_or_the_waiting_only_choice_stays_quiet_at_the_end() {
        let mut notices = Notices::default();
        notices.observe(&chat(true, None), AWAY, NotifyChoice::All);
        let quick = ChatSignal {
            elapsed: Duration::from_secs(5),
            ..chat(false, None)
        };
        assert!(notices.observe(&quick, AWAY, NotifyChoice::All).is_empty());

        let mut notices = Notices::default();
        notices.observe(&chat(true, None), AWAY, NotifyChoice::Waiting);
        assert!(
            notices
                .observe(&chat(false, None), AWAY, NotifyChoice::Waiting)
                .is_empty()
        );
        assert_eq!(
            notices
                .observe(
                    &chat(false, Some("Keep this?")),
                    AWAY,
                    NotifyChoice::Waiting
                )
                .len(),
            1,
            "waiting still posts"
        );
    }

    #[test]
    fn off_posts_nothing() {
        let mut notices = Notices::default();
        notices.observe(&chat(true, None), AWAY, NotifyChoice::Off);
        assert!(
            notices
                .observe(&chat(true, Some("Writing a")), AWAY, NotifyChoice::Off)
                .is_empty()
        );
        assert!(
            notices
                .observe(&chat(false, None), AWAY, NotifyChoice::Off)
                .is_empty()
        );
    }

    #[test]
    fn an_answered_ask_is_withdrawn_and_the_end_replaces_it() {
        let mut notices = Notices::default();
        notices.observe(&chat(true, Some("Writing a")), AWAY, NotifyChoice::All);
        // Answered from elsewhere, the turn goes on.
        assert_eq!(
            notices.observe(&chat(true, None), AWAY, NotifyChoice::All),
            [Notice::Withdraw {
                session: SessionId(7)
            }]
        );
        // Asked again, then the turn ends with the ask answered: the
        // end's notice replaces the ask's.
        notices.observe(&chat(true, Some("Writing b")), AWAY, NotifyChoice::All);
        let end = notices.observe(&chat(false, None), AWAY, NotifyChoice::All);
        assert!(
            matches!(&end[..], [Notice::Show { body, .. }] if body == "Done."),
            "{end:?}"
        );
    }

    #[test]
    fn the_choice_round_trips_its_words() {
        for choice in [NotifyChoice::All, NotifyChoice::Waiting, NotifyChoice::Off] {
            assert_eq!(NotifyChoice::parse(choice.as_str()), Some(choice));
        }
        assert_eq!(NotifyChoice::parse("loud"), None);
    }
}
