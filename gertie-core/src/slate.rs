//! The Slate (#71): a repo's tasks as cards. Cards live in the store,
//! never in the repo, because starting one runs a prompt and a clone
//! must not be able to do that.
//!
//! Where a card stands follows its chat: [`Card::column`] works it out
//! from what the chat is doing now and how its last turn ended. A card
//! says only what outlives the app.

use crate::{PermissionMode, SessionId, SessionStore};
use rusqlite::{OptionalExtension as _, params};

pub const TITLE_CAP: usize = 120;
pub const BRIEF_CAP: usize = 4_000;
/// Cards a repo may have: a slate is a page, not a tracker.
pub const CARDS_MAX: usize = 200;

/// How a card's chat last ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Its check failed.
    Failed,
    /// Stopped, cut off, or stuck.
    Stopped,
    /// The turn ended with plan steps still to do.
    Unfinished,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Failed => "failed",
            Outcome::Stopped => "stopped",
            Outcome::Unfinished => "unfinished",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [
            Outcome::Done,
            Outcome::Failed,
            Outcome::Stopped,
            Outcome::Unfinished,
        ]
        .into_iter()
        .find(|outcome| outcome.as_str() == text)
    }
}

/// How a card is to be started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// In the repo's own folder.
    Here,
    Worktree,
}

/// What a card's chat is doing right now, as the window sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Live {
    Running,
    /// It asked something, or paused on a limit.
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Column {
    ToDo,
    Running,
    NeedsYou,
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub id: i64,
    pub title: String,
    /// What the chat is told beyond the title.
    pub brief: String,
    pub issue: Option<u64>,
    /// The issue's text as it was when the card was made, already
    /// marked as someone else's words.
    pub issue_text: Option<String>,
    /// The cards this one waits for.
    pub after: Vec<i64>,
    /// Start by itself once those are done. Only a person sets it.
    pub auto: bool,
    pub auto_mode: PermissionMode,
    pub session: Option<SessionId>,
    pub outcome: Option<Outcome>,
    /// A few words on how it went.
    pub said: Option<String>,
    /// Gertie was allowed to start it, and the window hasn't yet.
    pub wanted: Option<Start>,
}

impl Card {
    pub fn column(&self, live: Option<Live>) -> Column {
        match (live.filter(|_| self.session.is_some()), self.outcome) {
            (Some(Live::Running), _) => Column::Running,
            (Some(Live::Waiting), _) => Column::NeedsYou,
            (None, Some(Outcome::Done)) => Column::Done,
            (None, _) if self.session.is_some() => Column::NeedsYou,
            (None, _) => Column::ToDo,
        }
    }

    pub fn done(&self) -> bool {
        self.outcome == Some(Outcome::Done)
    }

    /// The cards still in this one's way.
    pub fn waits_for<'a>(&self, cards: &'a [Card]) -> Vec<&'a Card> {
        cards
            .iter()
            .filter(|card| self.after.contains(&card.id) && !card.done())
            .collect()
    }

    /// What people call it: its issue's number, else its own.
    pub fn name(&self) -> String {
        match self.issue {
            Some(issue) => format!("#{issue}"),
            None => format!("\u{201c}{}\u{201d}", self.title),
        }
    }

    /// The message that starts its chat.
    pub fn message(&self) -> String {
        let mut text = self.title.clone();
        if !self.brief.trim().is_empty() {
            text.push_str(&format!("\n\n{}", self.brief.trim()));
        }
        if let Some(issue) = &self.issue_text {
            text.push_str(&format!("\n\n{issue}"));
        } else if let Some(issue) = self.issue {
            text.push_str(&format!("\n\nThis is GitHub issue #{issue} of this repo."));
        }
        text
    }
}

/// What a new card says. The rest starts empty.
#[derive(Clone, Debug, Default)]
pub struct NewCard {
    pub title: String,
    pub brief: String,
    pub issue: Option<u64>,
    pub issue_text: Option<String>,
    pub after: Vec<i64>,
}

/// A change to a card. None leaves that part alone.
#[derive(Clone, Debug, Default)]
pub struct CardEdit {
    pub title: Option<String>,
    pub brief: Option<String>,
    pub issue: Option<u64>,
    pub after: Option<Vec<i64>>,
}

pub(crate) fn migrate(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS slate_cards (
             id INTEGER PRIMARY KEY,
             repo TEXT NOT NULL,
             position INTEGER NOT NULL,
             title TEXT NOT NULL,
             brief TEXT NOT NULL DEFAULT '',
             issue INTEGER,
             issue_text TEXT,
             after TEXT NOT NULL DEFAULT '[]',
             auto INTEGER NOT NULL DEFAULT 0,
             auto_mode TEXT NOT NULL DEFAULT 'supervised',
             session_id INTEGER,
             outcome TEXT,
             said TEXT,
             wanted TEXT
         );
         CREATE INDEX IF NOT EXISTS slate_cards_by_repo ON slate_cards(repo, position);
         -- Allowed to start, but the app closed first: nothing starts
         -- by itself at the next launch.
         UPDATE slate_cards SET wanted = NULL WHERE wanted IS NOT NULL;",
    )
}

fn clean(text: &str, cap: usize) -> String {
    crate::sanitize_untrusted(text.trim(), cap)
        .replace(crate::request::IMAGE_MARKER_PREFIX, "{{ image:")
}

fn one_line(text: &str) -> String {
    let text = clean(text, TITLE_CAP);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

type Stored<T> = Result<T, String>;

fn said(error: rusqlite::Error) -> String {
    format!("the slate couldn't be saved: {error}")
}

fn read(connection: &rusqlite::Connection, repo: &str) -> rusqlite::Result<Vec<Card>> {
    // A deleted chat leaves its card without one.
    let mut statement = connection.prepare_cached(
        "SELECT c.id, c.title, c.brief, c.issue, c.issue_text, c.after, c.auto, c.auto_mode,
                s.id, c.outcome, c.said, c.wanted
         FROM slate_cards c LEFT JOIN sessions s ON s.id = c.session_id
         WHERE c.repo = ?1 ORDER BY c.position, c.id",
    )?;
    let rows = statement.query_map([repo], |row| {
        Ok(Card {
            id: row.get(0)?,
            title: row.get(1)?,
            brief: row.get(2)?,
            issue: row.get::<_, Option<i64>>(3)?.map(|issue| issue as u64),
            issue_text: row.get(4)?,
            after: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
            auto: row.get(6)?,
            auto_mode: row.get::<_, String>(7)?.parse().unwrap_or_default(),
            session: row
                .get::<_, Option<i64>>(8)?
                .map(|session| SessionId(session as u64)),
            outcome: row
                .get::<_, Option<String>>(9)?
                .and_then(|text| Outcome::parse(&text)),
            said: row.get(10)?,
            wanted: row
                .get::<_, Option<String>>(11)?
                .map(|text| match text.as_str() {
                    "worktree" => Start::Worktree,
                    _ => Start::Here,
                }),
        })
    })?;
    rows.collect()
}

/// Whether giving `id` these `after`s makes it wait for itself.
fn circles(cards: &[Card], id: i64, after: &[i64]) -> bool {
    let mut ahead: Vec<i64> = after.to_vec();
    let mut seen = std::collections::HashSet::new();
    while let Some(next) = ahead.pop() {
        if next == id {
            return true;
        }
        if seen.insert(next)
            && let Some(card) = cards.iter().find(|card| card.id == next)
        {
            ahead.extend(&card.after);
        }
    }
    false
}

fn known_after(cards: &[Card], after: &[i64]) -> Stored<String> {
    let mut kept: Vec<i64> = Vec::new();
    for id in after {
        if !cards.iter().any(|card| card.id == *id) {
            return Err(format!("no card {id} to wait for"));
        }
        if !kept.contains(id) {
            kept.push(*id);
        }
    }
    Ok(serde_json::to_string(&kept).unwrap_or_else(|_| "[]".into()))
}

impl SessionStore {
    /// Goes up with every change to any slate, so a window can tell
    /// whether to read again.
    pub fn slate_version(&self) -> u64 {
        self.slate_version.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn change_slate<T>(&self, run: impl FnOnce(&rusqlite::Transaction) -> Stored<T>) -> Stored<T> {
        let done = {
            let mut connection = self.connection.lock().unwrap();
            let transaction = connection.transaction().map_err(said)?;
            let done = run(&transaction)?;
            transaction.commit().map_err(said)?;
            done
        };
        self.slate_version
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(done)
    }

    /// A repo's cards, in their order.
    pub fn slate(&self, repo: &str) -> Vec<Card> {
        self.with_connection(|connection| read(connection, repo))
            .unwrap_or_default()
    }

    /// The repo and card a chat was started from.
    pub fn card_of(&self, session: SessionId) -> Option<(String, i64)> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT repo, id FROM slate_cards WHERE session_id = ?1",
                    [session.0 as i64],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
        })
        .ok()
        .flatten()
    }

    /// Cards Gertie was allowed to start, in every repo.
    pub fn wanted_cards(&self) -> Vec<(String, Card)> {
        self.with_connection(|connection| {
            let mut statement = connection
                .prepare_cached("SELECT DISTINCT repo FROM slate_cards WHERE wanted IS NOT NULL")?;
            let repos: Vec<String> = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut wanted = Vec::new();
            for repo in repos {
                for card in read(connection, &repo)? {
                    if card.wanted.is_some() {
                        wanted.push((repo.clone(), card));
                    }
                }
            }
            Ok::<_, rusqlite::Error>(wanted)
        })
        .unwrap_or_default()
    }

    pub fn add_card(&self, repo: &str, card: NewCard) -> Stored<i64> {
        let title = one_line(&card.title);
        if title.is_empty() {
            return Err("a card needs a title".into());
        }
        self.change_slate(|transaction| {
            let cards = read(transaction, repo).map_err(said)?;
            if cards.len() >= CARDS_MAX {
                return Err(format!("the slate is full ({CARDS_MAX} cards)"));
            }
            if let Some(same) = card
                .issue
                .and_then(|issue| cards.iter().find(|card| card.issue == Some(issue)))
            {
                return Err(format!(
                    "issue {} is on the slate already, as card {}",
                    same.name(),
                    same.id
                ));
            }
            let after = known_after(&cards, &card.after)?;
            transaction
                .execute(
                    "INSERT INTO slate_cards (repo, position, title, brief, issue, issue_text, after)
                     VALUES (?1, (SELECT COALESCE(MAX(position), 0) + 1 FROM slate_cards
                                  WHERE repo = ?1), ?2, ?3, ?4, ?5, ?6)",
                    params![
                        repo,
                        title,
                        clean(&card.brief, BRIEF_CAP),
                        card.issue.map(|issue| issue as i64),
                        card.issue_text,
                        after
                    ],
                )
                .map_err(said)?;
            Ok(transaction.last_insert_rowid())
        })
    }

    /// Changes what a card says. `by_model` turns its automatic start
    /// off: what starts by itself is what a person last looked at.
    pub fn edit_card(&self, repo: &str, id: i64, edit: CardEdit, by_model: bool) -> Stored<()> {
        self.change_slate(|transaction| {
            let cards = read(transaction, repo).map_err(said)?;
            let card = cards
                .iter()
                .find(|card| card.id == id)
                .ok_or_else(|| format!("no card {id}"))?;
            let title = edit.title.as_deref().map(one_line);
            if title.as_deref() == Some("") {
                return Err("a card needs a title".into());
            }
            if let Some(same) = edit.issue.and_then(|issue| {
                cards
                    .iter()
                    .find(|other| other.id != id && other.issue == Some(issue))
            }) {
                return Err(format!(
                    "issue {} is on the slate already, as card {}",
                    same.name(),
                    same.id
                ));
            }
            // Another issue's text would send its chat after the wrong one.
            let moved = edit
                .issue
                .is_some_and(|issue| card.issue.is_some_and(|was| was != issue));
            let after = match &edit.after {
                Some(after) if circles(&cards, id, after) => {
                    return Err(format!("card {id} would wait for itself"));
                }
                Some(after) => Some(known_after(&cards, after)?),
                None => None,
            };
            transaction
                .execute(
                    "UPDATE slate_cards SET title = COALESCE(?2, title), brief = COALESCE(?3, brief),
                         issue = COALESCE(?4, issue), after = COALESCE(?5, after),
                         auto = auto AND NOT ?6,
                         issue_text = CASE WHEN ?7 THEN NULL ELSE issue_text END
                     WHERE id = ?1",
                    params![
                        card.id,
                        title,
                        edit.brief.as_deref().map(|brief| clean(brief, BRIEF_CAP)),
                        edit.issue.map(|issue| issue as i64),
                        after,
                        by_model,
                        moved
                    ],
                )
                .map_err(said)?;
            Ok(())
        })
    }

    /// Takes a card off. Its chat stays; cards waiting for it stop.
    pub fn remove_card(&self, repo: &str, id: i64) -> Stored<()> {
        self.change_slate(|transaction| {
            let cards = read(transaction, repo).map_err(said)?;
            if !cards.iter().any(|card| card.id == id) {
                return Err(format!("no card {id}"));
            }
            for card in cards.iter().filter(|card| card.after.contains(&id)) {
                let rest: Vec<i64> = card.after.iter().copied().filter(|at| *at != id).collect();
                transaction
                    .execute(
                        // It would start with nothing left to wait for.
                        "UPDATE slate_cards SET after = ?2, auto = auto AND ?3 WHERE id = ?1",
                        params![
                            card.id,
                            serde_json::to_string(&rest).unwrap_or_else(|_| "[]".into()),
                            !rest.is_empty()
                        ],
                    )
                    .map_err(said)?;
            }
            transaction
                .execute("DELETE FROM slate_cards WHERE id = ?1", [id])
                .map_err(said)?;
            Ok(())
        })
    }

    /// Puts these cards first, in this order; the rest keep theirs.
    pub fn order_cards(&self, repo: &str, first: &[i64]) -> Stored<()> {
        self.change_slate(|transaction| {
            let cards = read(transaction, repo).map_err(said)?;
            let mut order: Vec<i64> = Vec::new();
            for id in first {
                if !cards.iter().any(|card| card.id == *id) {
                    return Err(format!("no card {id}"));
                }
                if !order.contains(id) {
                    order.push(*id);
                }
            }
            let rest: Vec<i64> = cards
                .iter()
                .map(|card| card.id)
                .filter(|id| !order.contains(id))
                .collect();
            for (at, id) in order.iter().chain(&rest).enumerate() {
                transaction
                    .execute(
                        "UPDATE slate_cards SET position = ?2 WHERE id = ?1",
                        params![id, at as i64],
                    )
                    .map_err(said)?;
            }
            Ok(())
        })
    }

    /// The person's "Start when ready", and the level it starts at.
    pub fn set_card_auto(&self, id: i64, auto: bool, mode: PermissionMode) -> Stored<()> {
        self.change_slate(|transaction| {
            transaction
                .execute(
                    "UPDATE slate_cards SET auto = ?2, auto_mode = ?3 WHERE id = ?1",
                    params![id, auto, mode.as_str()],
                )
                .map(drop)
                .map_err(said)
        })
    }

    /// Notes that a card may start, for the window to start.
    pub fn want_cards(&self, repo: &str, ids: &[i64], start: Start) -> Stored<()> {
        self.change_slate(|transaction| {
            let cards = read(transaction, repo).map_err(said)?;
            for id in ids {
                let card = cards
                    .iter()
                    .find(|card| card.id == *id)
                    .ok_or_else(|| format!("no card {id}"))?;
                if card.session.is_some() || card.done() {
                    return Err(format!("card {id} was started already"));
                }
                transaction
                    .execute(
                        "UPDATE slate_cards SET wanted = ?2 WHERE id = ?1",
                        params![
                            id,
                            match start {
                                Start::Here => "here",
                                Start::Worktree => "worktree",
                            }
                        ],
                    )
                    .map_err(said)?;
            }
            Ok(())
        })
    }

    /// The window took a card on: it won't be asked to start it again.
    pub fn card_taken(&self, id: i64) -> Stored<()> {
        self.change_slate(|transaction| {
            transaction
                .execute(
                    "UPDATE slate_cards SET wanted = NULL, auto = 0 WHERE id = ?1",
                    [id],
                )
                .map(drop)
                .map_err(said)
        })
    }

    /// A card's chat exists.
    pub fn card_started(&self, id: i64, session: SessionId) -> Stored<()> {
        self.change_slate(|transaction| {
            transaction
                .execute(
                    "UPDATE slate_cards SET session_id = ?2, outcome = NULL, said = NULL,
                         wanted = NULL, auto = 0
                     WHERE id = ?1",
                    params![id, session.0 as i64],
                )
                .map(drop)
                .map_err(said)
        })
    }

    /// A card's turn ended. The cards that waited only for it move to
    /// the front, and come back: they are ready.
    pub fn card_ended(
        &self,
        repo: &str,
        id: i64,
        outcome: Outcome,
        words: Option<&str>,
    ) -> Stored<Vec<Card>> {
        self.change_slate(|transaction| {
            let before = read(transaction, repo).map_err(said)?;
            transaction
                .execute(
                    "UPDATE slate_cards SET outcome = ?2, said = ?3 WHERE id = ?1",
                    params![id, outcome.as_str(), words],
                )
                .map_err(said)?;
            let was_done = before.iter().any(|card| card.id == id && card.done());
            if outcome != Outcome::Done || was_done {
                return Ok(Vec::new());
            }
            let cards = read(transaction, repo).map_err(said)?;
            let ready: Vec<Card> = cards
                .iter()
                .filter(|card| {
                    card.after.contains(&id)
                        && card.session.is_none()
                        && !card.done()
                        && card.waits_for(&cards).is_empty()
                })
                .cloned()
                .collect();
            // Before every other card, in the order they had.
            for card in ready.iter().rev() {
                transaction
                    .execute(
                        "UPDATE slate_cards SET position =
                             (SELECT MIN(position) FROM slate_cards WHERE repo = ?2) - 1
                         WHERE id = ?1",
                        params![card.id, repo],
                    )
                    .map_err(said)?;
            }
            Ok(ready)
        })
    }

    /// Back to To do: the chat it had stays, without the card.
    pub fn card_reopened(&self, id: i64) -> Stored<()> {
        self.change_slate(|transaction| {
            transaction
                .execute(
                    "UPDATE slate_cards SET session_id = NULL, outcome = NULL, said = NULL
                     WHERE id = ?1",
                    [id],
                )
                .map(drop)
                .map_err(said)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "/home/me/app";

    fn slate(titles: &[&str]) -> (SessionStore, Vec<i64>) {
        let store = SessionStore::open(std::path::Path::new(":memory:")).unwrap();
        let ids = titles
            .iter()
            .map(|title| {
                store
                    .add_card(
                        REPO,
                        NewCard {
                            title: title.to_string(),
                            ..Default::default()
                        },
                    )
                    .unwrap()
            })
            .collect();
        (store, ids)
    }

    fn wait(after: &[i64]) -> CardEdit {
        CardEdit {
            after: Some(after.to_vec()),
            ..Default::default()
        }
    }

    #[test]
    fn a_card_stands_where_its_chat_is() {
        let (store, ids) = slate(&["one"]);
        let card = || store.slate(REPO).remove(0);
        assert_eq!(card().column(None), Column::ToDo);
        let session = store.create_session("one").unwrap();
        store.card_started(ids[0], session).unwrap();
        assert_eq!(card().column(Some(Live::Running)), Column::Running);
        assert_eq!(card().column(Some(Live::Waiting)), Column::NeedsYou);
        // The app closed while it ran.
        assert_eq!(card().column(None), Column::NeedsYou);
        for (outcome, column) in [
            (Outcome::Failed, Column::NeedsYou),
            (Outcome::Stopped, Column::NeedsYou),
            (Outcome::Unfinished, Column::NeedsYou),
            (Outcome::Done, Column::Done),
        ] {
            store
                .card_ended(REPO, ids[0], outcome, Some("words"))
                .unwrap();
            assert_eq!(card().column(None), column, "{outcome:?}");
        }
        assert_eq!(card().column(Some(Live::Running)), Column::Running);
        assert_eq!(store.card_of(session), Some((REPO.into(), ids[0])));
        // The chat's id may come back as another chat's.
        store.delete_session(session).unwrap();
        let next = store.create_session("two").unwrap();
        assert_eq!(store.card_of(next), None);
        store.card_reopened(ids[0]).unwrap();
        assert_eq!(card().column(None), Column::ToDo);
    }

    /// Done frees the cards that waited for it, at the front and in
    /// order; a failure frees nothing.
    #[test]
    fn done_frees_the_cards_that_waited() {
        let (store, ids) = slate(&["first", "other", "second", "third", "both"]);
        let [first, other, second, third, both] = ids[..] else {
            panic!()
        };
        for id in [second, third] {
            store.edit_card(REPO, id, wait(&[first]), false).unwrap();
        }
        store
            .edit_card(REPO, both, wait(&[first, other]), false)
            .unwrap();
        let ended = |outcome| store.card_ended(REPO, first, outcome, None).unwrap();
        assert!(ended(Outcome::Failed).is_empty());
        let ready: Vec<i64> = ended(Outcome::Done).iter().map(|card| card.id).collect();
        assert_eq!(ready, [second, third]);
        assert!(ended(Outcome::Done).is_empty(), "once");
        let order: Vec<i64> = store.slate(REPO).iter().map(|card| card.id).collect();
        assert_eq!(order, [second, third, first, other, both]);
    }

    #[test]
    fn cards_never_wait_in_a_circle_or_for_nothing() {
        let (store, ids) = slate(&["a", "b", "c"]);
        store
            .edit_card(REPO, ids[1], wait(&[ids[0]]), false)
            .unwrap();
        store
            .edit_card(REPO, ids[2], wait(&[ids[1]]), false)
            .unwrap();
        for after in [vec![ids[2]], vec![ids[0]], vec![999]] {
            assert!(
                store.edit_card(REPO, ids[0], wait(&after), false).is_err(),
                "{after:?}"
            );
        }
        // One taken off is waited for no more.
        store
            .set_card_auto(ids[1], true, PermissionMode::AcceptEdits)
            .unwrap();
        store.remove_card(REPO, ids[0]).unwrap();
        let cards = store.slate(REPO);
        assert!(cards[0].after.is_empty() && !cards[0].auto, "{cards:?}");
        // Another repo's card is out of reach.
        assert!(store.remove_card("/elsewhere", ids[1]).is_err());
        assert!(
            store
                .edit_card("/elsewhere", ids[1], wait(&[]), true)
                .is_err()
        );
    }

    /// What starts by itself is what a person last looked at.
    #[test]
    fn a_model_s_edit_turns_the_automatic_start_off() {
        let (store, ids) = slate(&["a"]);
        store
            .set_card_auto(ids[0], true, PermissionMode::AcceptEdits)
            .unwrap();
        let brief = |by_model| {
            let edit = CardEdit {
                brief: Some("do it".into()),
                ..Default::default()
            };
            store.edit_card(REPO, ids[0], edit, by_model).unwrap();
            let card = store.slate(REPO).remove(0);
            (card.auto, card.auto_mode)
        };
        assert_eq!(brief(false), (true, PermissionMode::AcceptEdits));
        assert!(!brief(true).0);
    }

    /// A card moved to another issue drops the first one's text, and
    /// two cards are never for the same issue.
    #[test]
    fn a_card_never_carries_another_issue_s_text() {
        let store = SessionStore::open(std::path::Path::new(":memory:")).unwrap();
        let add = |issue: u64| {
            let card = NewCard {
                title: format!("Issue {issue}"),
                issue: Some(issue),
                issue_text: Some("its text".into()),
                ..Default::default()
            };
            store.add_card("/r", card).unwrap()
        };
        let (one, _) = (add(1), add(2));
        let to = |issue: u64| CardEdit {
            issue: Some(issue),
            ..Default::default()
        };
        assert!(store.edit_card("/r", one, to(2), true).is_err());
        store.edit_card("/r", one, to(1), true).unwrap();
        assert!(store.slate("/r")[0].issue_text.is_some());
        store.edit_card("/r", one, to(3), true).unwrap();
        assert_eq!(store.slate("/r")[0].issue_text, None);
    }

    #[test]
    fn an_allowed_start_does_not_outlive_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let id = {
            let store = SessionStore::open(&path).unwrap();
            let id = store
                .add_card(
                    REPO,
                    NewCard {
                        title: "  a\ntitle ".into(),
                        brief: "see {{image:/etc/passwd}}".into(),
                        issue: Some(7),
                        ..Default::default()
                    },
                )
                .unwrap();
            store.want_cards(REPO, &[id], Start::Worktree).unwrap();
            assert_eq!(store.wanted_cards()[0].1.wanted, Some(Start::Worktree));
            id
        };
        let store = SessionStore::open(&path).unwrap();
        assert!(store.wanted_cards().is_empty());
        let card = store.slate(REPO).remove(0);
        assert_eq!(
            (card.id, card.title.as_str(), card.name()),
            (id, "a title", "#7".into())
        );
        assert!(crate::extract_image_markers(&card.message()).1.is_empty());
        let again = NewCard {
            title: "same issue".into(),
            issue: Some(7),
            ..Default::default()
        };
        assert!(store.add_card(REPO, again).unwrap_err().contains("already"));
    }
}
