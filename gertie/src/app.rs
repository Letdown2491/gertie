//! The desktop front: gpui application + window over the shared bootstrap.

use gpui_kit::{
    App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, application, open_window,
    prelude::*, px, size,
};
use std::sync::Arc;

/// The Wayland app_id / X11 WM_CLASS, matching the desktop entry.
const APP_IDENTITY: &str = "io.github.Letdown2491.gertie";

pub fn run() {
    run_with(None);
}

/// `run`, with the `--config` override from the CLI.
pub fn run_with(config_path: Option<std::path::PathBuf>) {
    // The bootstrap carries config errors in its label; a GUI user
    // never sees stderr, so the window reports them.
    // The app's nostr login (#108), before the tools are built: only
    // the desktop app has one, never headless runs or evals.
    let nostr = match config_path.as_deref() {
        Some(path) => crate::config::Config::load_from(path).ok(),
        None => crate::config::Config::load().ok(),
    }
    .and_then(|config| config.nostr)
    .map(|section| section.to_config())
    .unwrap_or_default();
    gertie_tools::nostr::Nostr::install(nostr);
    let boot = Arc::new(crate::bootstrap::Bootstrap::load(
        config_path.as_deref(),
        false,
    ));

    // The whole Lucide catalog (under 1 MB of SVG): the default source
    // carries only the component set, and the sidebar and tab bar use
    // icons outside it.
    let app = application().with_assets(gpui_kit::assets::AllAssets);
    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        // The user-editable keymap: gertie's own bindings (the
        // palette trigger, recall, the focus cycle, …) come from
        // keymap.toml, created with the defaults on first run; new
        // defaults appended on upgrade, user rules never replaced.
        // The kit's own component keys bind themselves in init.
        crate::keymap::load_and_bind(cx);
        // The persisted theme choice (dark unless the user said
        // otherwise; UI state, not config-file material).
        let theme = crate::settings::load_theme().unwrap_or(gpui_kit::component::ThemeMode::Dark);
        crate::ink::install(theme, cx);
        crate::notices::set_choice(crate::settings::load_notify());
        // Background jobs (#177) end with the app that reports on them.
        cx.on_app_quit(|_| async { gertie_tools::jobs::stop_all() })
            .detach();
        {
            let controller = crate::remote::ensure_global_controller(cx, boot.store.clone());
            controller.update(cx, |c, _| {
                c.set_tools(boot.tools.clone());
                c.set_skill_changes(boot.skill_changes.clone());
            });
            let cfg = boot.live_config();
            let config_path = boot.config_path.clone();
            let initial_views: Vec<(String, gpui_kit::Entity<crate::chat::ChatView>)> = Vec::new();
            controller.update(cx, |c, cx| {
                c.config_path = config_path;
                c.reconcile_config(
                    cfg.remote.enabled,
                    cfg.remote.port,
                    cfg.remote.device_name.as_deref(),
                    cx,
                );
            });
            let _ = initial_views;
        }
        open_chat_window(boot.clone(), cx);
        cx.activate(true);
    });
}

fn open_chat_window(boot: Arc<crate::bootstrap::Bootstrap>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1080.), px(760.)), cx);
    let opened = open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.), px(480.))),
            app_id: Some(APP_IDENTITY.into()),
            titlebar: Some(TitlebarOptions {
                title: Some("Gertie".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        cx,
        |window, cx| {
            cx.new(|cx| {
                let mut shell = crate::tabs::WorkspaceView::new(boot, window, cx);
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                shell.notify_the_desktop(window, cx);
                shell
            })
        },
    );
    if let Err(error) = opened {
        eprintln!("could not open the gertie window: {error}");
    }
}
