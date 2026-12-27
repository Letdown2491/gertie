//! The Slate's two tools (#71). `slate` reads and rearranges the cards,
//! which starts nothing and touches no file. `start_cards` opens chats,
//! so it asks every time, whatever the permission level.

use crate::blocking;
use gertie_core::slate::{Card, CardEdit, NewCard, Start};
use gertie_core::{SessionStore, Tool, ToolResult};
use serde_json::json;
use std::sync::Arc;

pub const SLATE: &str = "slate";
pub const START_CARDS: &str = "start_cards";

pub struct Slate {
    store: Arc<SessionStore>,
    repo: String,
}

impl Slate {
    pub fn new(store: Arc<SessionStore>, repo: String) -> Self {
        Self { store, repo }
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct AddArgs {
    title: String,
    brief: String,
    issue: Option<u64>,
    after: Vec<i64>,
}

#[derive(serde::Deserialize)]
struct EditArgs {
    id: i64,
    title: Option<String>,
    brief: Option<String>,
    issue: Option<u64>,
    after: Option<Vec<i64>>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct SlateArgs {
    add: Vec<AddArgs>,
    edit: Vec<EditArgs>,
    remove: Vec<i64>,
    order: Vec<i64>,
}

/// The cards as the model reads them.
fn describe(cards: &[Card]) -> String {
    if cards.is_empty() {
        return "The slate is empty.".into();
    }
    let mut lines = Vec::new();
    for card in cards {
        let mut facts = Vec::new();
        if let Some(issue) = card.issue {
            facts.push(format!("issue #{issue}"));
        }
        facts.push(match (card.session, card.outcome) {
            _ if card.done() => "done".into(),
            (Some(session), Some(_)) => format!(
                "chat {} ended: {}",
                session.0,
                card.said.as_deref().unwrap_or("not done")
            ),
            (Some(session), None) => format!("started, chat {}", session.0),
            (None, _) => "to do".into(),
        });
        if !card.after.is_empty() {
            let after: Vec<String> = card.after.iter().map(i64::to_string).collect();
            facts.push(format!("after {}", after.join(", ")));
        }
        lines.push(format!(
            "{}. {} ({})",
            card.id,
            card.title,
            facts.join("; ")
        ));
        if !card.brief.is_empty() {
            lines.push(format!("   {}", card.brief.replace('\n', "\n   ")));
        }
    }
    lines.join("\n")
}

impl Tool for Slate {
    fn name(&self) -> &'static str {
        SLATE
    }

    fn description(&self) -> String {
        "The project's Slate: its tasks as cards the user sees beside the chat. Call it with no \
         arguments to read the cards. Change them when the user asks you to plan, add, split or \
         reorder work: `add` new cards, `edit` a card's title, brief or what it waits for, \
         `remove` cards, `order` puts the named ones first. Each card starts a chat of its own \
         that knows only the card, so its brief must say all it needs. The user starts cards; \
         nothing here does. When the user asks for cards, make them in the same turn, and say \
         with the result what you left out or would do differently: a card is easy to change or \
         remove. Asked for a milestone or a list of issues, read those issues first and order \
         them with `after`. The steps of this chat's own job go in the plan, not here."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        let after = json!({"type": "array", "items": {"type": "integer"},
            "description": "ids of the cards that must be done first"});
        json!({
            "type": "object",
            "properties": {
                "add": {"type": "array", "items": {"type": "object", "properties": {
                    "title": {"type": "string", "description": "a few words, no issue number"},
                    "brief": {"type": "string", "description": "what to do, where, and what done means"},
                    "issue": {"type": "integer", "description": "the GitHub issue it is for"},
                    "after": after
                }, "required": ["title"]}},
                "edit": {"type": "array", "items": {"type": "object", "properties": {
                    "id": {"type": "integer"},
                    "title": {"type": "string"},
                    "brief": {"type": "string"},
                    "issue": {"type": "integer"},
                    "after": after
                }, "required": ["id"]}},
                "remove": {"type": "array", "items": {"type": "integer"}},
                "order": {"type": "array", "items": {"type": "integer"},
                    "description": "card ids, the first first"}
            }
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let (store, repo) = (self.store.clone(), self.repo.clone());
        let arguments = arguments.to_string();
        blocking(move || {
            let args: SlateArgs = crate::parse(&arguments, SLATE)?;
            // One wrong id doesn't lose the rest: each change stands on
            // its own, and what was refused is said.
            let mut refused = Vec::new();
            let mut note = |what: &str, done: Result<(), String>| {
                if let Err(why) = done {
                    refused.push(format!("{what}: {why}"));
                }
            };
            for card in args.add {
                let card = NewCard {
                    title: card.title,
                    brief: card.brief,
                    issue: card.issue,
                    issue_text: None,
                    after: card.after,
                };
                note("add", store.add_card(&repo, card).map(drop));
            }
            for change in args.edit {
                let edit = CardEdit {
                    title: change.title,
                    brief: change.brief,
                    issue: change.issue,
                    after: change.after,
                };
                note("edit", store.edit_card(&repo, change.id, edit, true));
            }
            for id in args.remove {
                note("remove", store.remove_card(&repo, id));
            }
            if !args.order.is_empty() {
                note("order", store.order_cards(&repo, &args.order));
            }
            let cards = describe(&store.slate(&repo));
            if refused.is_empty() {
                Ok(cards)
            } else {
                Ok(format!("Not done: {}.\n\n{cards}", refused.join("; ")))
            }
        })
    }
}

pub struct StartCards {
    store: Arc<SessionStore>,
    repo: String,
}

impl StartCards {
    pub fn new(store: Arc<SessionStore>, repo: String) -> Self {
        Self { store, repo }
    }
}

#[derive(serde::Deserialize)]
pub struct StartArgs {
    pub ids: Vec<i64>,
    #[serde(default)]
    pub worktree: bool,
}

/// What the card asking to start them says: the titles, never the bare
/// ids the model sent.
pub fn start_question(store: &SessionStore, repo: &str, arguments: &str) -> Option<String> {
    let args: StartArgs = serde_json::from_str(arguments).ok()?;
    let cards = store.slate(repo);
    let names: Vec<String> = args
        .ids
        .iter()
        .map(|id| match cards.iter().find(|card| card.id == *id) {
            Some(card) => card.title.clone(),
            None => format!("card {id}, which isn't there"),
        })
        .collect();
    let place = match (args.worktree, names.len()) {
        (false, _) => "",
        (true, 1) => " in a worktree",
        (true, _) => " in worktrees of their own",
    };
    Some(format!("Start {}{place}", names.join(", ")))
}

impl Tool for StartCards {
    fn name(&self) -> &'static str {
        START_CARDS
    }

    fn description(&self) -> String {
        "Start cards of the Slate, each as a chat of its own, when the user asks for it. The user \
         confirms every time. Use worktree: true when several run at once or this chat is \
         changing files too."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "ids": {"type": "array", "items": {"type": "integer"}},
                "worktree": {"type": "boolean", "description": "each in its own git worktree"}
            },
            "required": ["ids"]
        })
    }

    fn asks(&self) -> bool {
        true
    }

    fn always_asks(&self) -> bool {
        true
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let (store, repo) = (self.store.clone(), self.repo.clone());
        let arguments = arguments.to_string();
        blocking(move || {
            let args: StartArgs = crate::parse(&arguments, START_CARDS)?;
            let start = if args.worktree {
                Start::Worktree
            } else {
                Start::Here
            };
            store.want_cards(&repo, &args.ids, start)?;
            Ok("Starting. They run on their own from here; the slate shows how they go.".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "/home/me/app";

    fn call(tool: &dyn Tool, arguments: serde_json::Value) -> ToolResult {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(tool.run(&arguments.to_string()))
    }

    #[test]
    fn a_model_lays_out_the_slate_and_hears_what_was_refused() {
        let store = Arc::new(SessionStore::open(std::path::Path::new(":memory:")).unwrap());
        let slate = Slate::new(store.clone(), REPO.into());
        assert!(!slate.mutates() && !slate.asks());
        assert_eq!(call(&slate, json!({})).unwrap(), "The slate is empty.");
        call(
            &slate,
            json!({"add": [{"title": "One", "issue": 7}, {"title": "Two"}]}),
        )
        .unwrap();
        let said = call(
            &slate,
            json!({"edit": [{"id": 1, "after": [2]}, {"id": 2, "after": [1]}],
                   "remove": [9], "order": [2]}),
        )
        .unwrap();
        assert!(
            said.starts_with("Not done: edit: card 2 would wait for itself; remove: no card 9."),
            "{said}"
        );
        assert!(
            said.ends_with("2. Two (to do)\n1. One (issue #7; to do; after 2)"),
            "{said}"
        );
    }

    /// Starting asks at every level, by title, and only notes the wish:
    /// the window opens the chats.
    #[test]
    fn starting_always_asks() {
        let store = Arc::new(SessionStore::open(std::path::Path::new(":memory:")).unwrap());
        let start = StartCards::new(store.clone(), REPO.into());
        assert!(start.always_asks());
        let card = NewCard {
            title: "Fix the wall".into(),
            ..Default::default()
        };
        let id = store.add_card(REPO, card).unwrap();
        let asked = start_question(&store, REPO, r#"{"ids": [1, 5], "worktree": true}"#).unwrap();
        assert_eq!(
            asked,
            "Start Fix the wall, card 5, which isn't there in worktrees of their own"
        );
        assert!(call(&start, json!({"ids": [5]})).is_err());
        call(&start, json!({"ids": [id], "worktree": true})).unwrap();
        assert_eq!(store.wanted_cards().len(), 1);
    }
}
