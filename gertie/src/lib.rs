pub mod app;
pub mod chat;
pub mod cli;
pub mod config;
pub mod diff;
pub mod doctor;
pub mod eval;
pub mod eval_agents;
pub mod eval_design;
pub mod eval_handoff;
pub mod eval_nav;
pub mod eval_nostr;
pub mod eval_state;
pub mod headless;
pub mod ink;
pub mod issues;
pub mod keymap;
pub mod markdown;
pub mod notices;
pub mod palette;
pub mod qr;
pub mod remote;
pub mod selectable;
pub mod settings;
pub mod settings_edit;
pub mod shell_words;
pub mod tabs;
pub mod tools_ui;
pub mod upright;
pub mod voice;
pub mod worktree;

pub mod bootstrap;

pub fn run() {
    app::run();
}
