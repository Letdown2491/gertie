//! Regression tests for cross-view actions triggered while a `ChatView`
//! is leased by its own click handler (the `entity_map.rs` "cannot read
//! ChatView while it is already being updated" crash).

use gpui_kit::component::Root;
use gpui_kit::{AppContext, HeadlessAppContext, NoopTextSystem, px, size};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn boot_in(config_dir: &std::path::Path) -> Arc<gertie::bootstrap::Bootstrap> {
    let config_path = config_dir.join("config.toml");
    std::fs::write(&config_path, "").expect("empty config");
    Arc::new(gertie::bootstrap::Bootstrap::load(Some(&config_path), true))
}

fn shell_window(
    boot: Arc<gertie::bootstrap::Bootstrap>,
    cx: &mut HeadlessAppContext,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<gertie::tabs::WorkspaceView>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        gertie::chat::bind_chat_keys(cx);
        gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
    });
    let shell: Arc<Mutex<Option<gpui_kit::Entity<gertie::tabs::WorkspaceView>>>> =
        Arc::new(Mutex::new(None));
    let slot = shell.clone();
    let window = cx
        .open_window(size(px(1200.), px(800.)), move |window, cx| {
            let view = cx.new(|cx| gertie::tabs::WorkspaceView::new(boot, window, cx));
            *slot.lock().unwrap() = Some(view.clone());
            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("window");
    cx.update_window(window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .expect("draw");
    let shell_entity = shell.lock().unwrap().clone().unwrap();
    (window.into(), shell_entity)
}

/// Clicking a rail ask option from a leased `ChatView` must defer the
/// cross-tab walk in `ShellAsk` until after every lease unwinds.
#[test]
fn rail_ask_answer_from_leased_chat_does_not_double_lease() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let boot = boot_in(config_dir.path());
    let s1 = boot.store.create_session("first").expect("s1");
    let s2 = boot.store.create_session("second").expect("s2");
    for s in [s1, s2] {
        boot.store
            .append_message(s, None, gertie_core::Role::User, "hi")
            .expect("row");
        boot.store.set_session_workspace(s, Path::new("/tmp"));
    }

    let mut cx = HeadlessAppContext::with_asset_source(
        Arc::new(NoopTextSystem),
        Arc::new(gpui_kit::assets::AllAssets),
    );
    let (window_handle, shell) = shell_window(boot, &mut cx);

    let tab0 = cx
        .update_window(window_handle, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.add_tab_for_test(window, cx);
                let views = shell.views_for_test();
                assert!(views.len() >= 2, "two tabs open");
                views[0].update(cx, |v, cx| v.switch_to_session(s1, window, cx));
                views[1].update(cx, |v, cx| v.switch_to_session(s2, window, cx));
                views[0].clone()
            })
        })
        .expect("seed tabs");

    for (session, ask) in [(s1, 101_u64), (s2, 102_u64)] {
        cx.update_window(window_handle, |_, window, cx| {
            tab0.update(cx, |view, cx| {
                let ask_hook = view.shell_ask_for_test().expect("shell_ask wired");
                ask_hook(
                    gertie::chat::ShellRequest::AnswerAsk {
                        session,
                        ask,
                        answer: "ok".into(),
                    },
                    window,
                    cx,
                );
            });
        })
        .expect("AnswerAsk from a leased ChatView must not read it re-entrantly");
    }
    cx.run_until_parked();
}

/// Opening a sidebar session row from a non-active tab (leased) must not
/// read the clicker in `route_session`'s off-screen scans.
#[test]
fn open_chat_from_non_active_tab_does_not_read_clicker() {
    let config_dir = tempfile::tempdir().expect("config dir");
    let root_a = tempfile::tempdir().expect("root a");
    let root_b = tempfile::tempdir().expect("root b");
    let boot = boot_in(config_dir.path());

    let mut cx = HeadlessAppContext::with_asset_source(
        Arc::new(NoopTextSystem),
        Arc::new(gpui_kit::assets::AllAssets),
    );
    let (window_handle, shell) = shell_window(boot.clone(), &mut cx);
    let s_existing = boot.store.create_session("existing").unwrap();
    let s_target = boot.store.create_session("target").unwrap();
    boot.store.set_session_workspace(s_existing, root_b.path());
    boot.store.set_session_workspace(s_target, root_b.path());

    let tab0 = cx
        .update_window(window_handle, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.add_tab_for_test(window, cx);
                shell.add_tab_for_test(window, cx);
                let views = shell.views_for_test();
                assert!(views.len() >= 3, "three tabs open");
                views[0].update(cx, |v, cx| {
                    v.switch_workspace_for_test(root_a.path(), cx);
                });
                views[1].update(cx, |v, cx| {
                    v.switch_workspace_for_test(root_b.path(), cx);
                    v.switch_to_session(s_existing, window, cx);
                });
                views[0].clone()
            })
        })
        .expect("seed tabs");

    // `add_tab` left tab 2 active, so tab 0 is non-active. Opening a session
    // rooted at root_b from tab 0 (leased) must skip tab 0 in rule 2's scan.
    cx.update_window(window_handle, |_, window, cx| {
        tab0.update(cx, |view, cx| {
            view.open_chat_for_test(
                s_target,
                Some(root_b.path().to_string_lossy().into_owned()),
                window,
                cx,
            );
        });
    })
    .expect("open_chat from a leased non-active tab must not read the clicker");
    cx.run_until_parked();
}
