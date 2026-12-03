//! The Nostr page (#108): log in through a remote signer, see who
//! you're logged in as, log out. Gertie never holds the key: the page
//! pairs with the user's signer app, by a link it shows (and its QR
//! code) or a bunker link pasted in.

use super::*;
use gertie_tools::nostr::{Nostr, Status};

/// A QR module's size on screen, and the quiet margin around the code,
/// in modules.
const MODULE: f32 = 4.;
const QUIET: usize = 3;

impl SettingsPanelView {
    /// Follows the login's status, so the page changes as the signer
    /// answers. Started once, on the page's first draw.
    fn watch_nostr(&mut self, nostr: &Nostr, cx: &mut Context<Self>) {
        if self.nostr_watching {
            return;
        }
        self.nostr_watching = true;
        let mut changes = nostr.watch();
        cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn render_nostr(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(nostr) = Nostr::installed() else {
            return settings_card("Nostr", cx)
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.muted_foreground)
                        .child("Nostr is only available in the desktop app."),
                )
                .into_any_element();
        };
        self.watch_nostr(&nostr, cx);
        let note = |text: String| {
            div()
                .text_size(px(12.))
                .line_height(gpui_kit::relative(1.5))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let status = nostr.status();
        let mut card = settings_card("Nostr", cx).gap_2();
        match &status {
            Status::In { npub, name } => {
                let who = match name {
                    Some(name) => format!("{name} · {npub}"),
                    None => npub.clone(),
                };
                card = card
                    .child(
                        div()
                            .id("nostr-account")
                            .test_support()
                            .text_size(px(13.))
                            .child(format!("Logged in as {who}")),
                    )
                    .child(note(
                        "Gertie can read and search nostr for you, and post when you ask. Every post shows you the exact text first and goes out only when you click Post, in every permission mode. Your signer signs it."
                            .to_string(),
                    ))
                    .child(
                        h_flex().child(
                            Button::new("nostr-log-out")
                                .label("Log out")
                                .small()
                                .on_click(cx.listener(|_, _, _, cx| {
                                    if let Some(nostr) = Nostr::installed() {
                                        nostr.log_out();
                                    }
                                    cx.notify();
                                })),
                        ),
                    );
            }
            Status::Loading => {
                card = card.child(note("Checking the keyring for a saved login…".to_string()));
            }
            Status::Pairing { link } => {
                let copied = link.clone();
                card = card
                    .child(note(
                        "Scan this with your signer app, or copy the link into it. On kumaOS, paste it into the signer panel, or run kuma-nostr connect with the link."
                            .to_string(),
                    ))
                    .child(qr_code(link))
                    .child(
                        div()
                            .id("nostr-pairing-link")
                            .test_support()
                            .max_w(px(420.))
                            .truncate()
                            .font_family(crate::ink::MONO)
                            .text_size(px(11.))
                            .text_color(theme.muted_foreground)
                            .child(link.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("nostr-copy-link")
                                    .label("Copy link")
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            copied.clone(),
                                        ));
                                    }),
                            )
                            .child(cancel_button(cx)),
                    )
                    .child(note("Waiting for your signer to answer…".to_string()));
            }
            Status::Connecting => {
                card = card
                    .child(note(
                        "Waiting for your signer to answer. It may ask you to approve Gertie."
                            .to_string(),
                    ))
                    .child(h_flex().child(cancel_button(cx)));
            }
            Status::Out | Status::Failed(_) => {
                if let Status::Failed(reason) = &status {
                    card = card.child(
                        div()
                            .id("nostr-failed")
                            .test_support()
                            .text_size(px(12.))
                            .text_color(theme.danger)
                            .child(reason.clone()),
                    );
                }
                let input = self
                    .nostr_bunker_input
                    .get_or_insert_with(|| {
                        cx.new(|cx| InputState::new(window, cx).placeholder("bunker://…"))
                    })
                    .clone();
                card = card
                    .child(note(
                        "Log in to let Gertie read your feed and mentions, and post for you. Gertie never holds your key: it pairs with your signer app (the kumaOS signer, Amber, nsec.app or any NIP-46 signer), which signs each post you approve. You can revoke it there at any time."
                            .to_string(),
                    ))
                    .child(
                        h_flex().child(
                            Button::new("nostr-pair")
                                .label("Pair with my signer")
                                .small()
                                .primary()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(nostr) = Nostr::installed() {
                                        this.nostr_error = nostr.pair().err();
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(note("Or paste a bunker link from your signer:".to_string()))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&input).small()))
                            .child(
                                Button::new("nostr-use-bunker")
                                    .label("Connect")
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let link = input.read(cx).value().to_string();
                                        if let Some(nostr) = Nostr::installed() {
                                            this.nostr_error = nostr.use_bunker(&link).err();
                                        }
                                        cx.notify();
                                    })),
                            ),
                    );
            }
        }
        if let Some(error) = &self.nostr_error {
            card = card.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        }
        card.into_any_element()
    }
}

/// Stops a pairing that's waiting.
fn cancel_button(cx: &mut Context<SettingsPanelView>) -> Button {
    Button::new("nostr-cancel")
        .label("Cancel")
        .small()
        .ghost()
        .on_click(cx.listener(|_, _, _, cx| {
            if let Some(nostr) = Nostr::installed() {
                nostr.log_out();
            }
            cx.notify();
        }))
}

/// The pairing link as a QR code: dark modules on white whatever the
/// theme, since scanners want that, each row's dark runs one element.
fn qr_code(link: &str) -> AnyElement {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(link, qrcode::EcLevel::L) else {
        return div().into_any_element();
    };
    let width = code.width();
    let colors = code.to_colors();
    let rows = (0..width).map(|y| {
        let mut row = h_flex().h(px(MODULE));
        let mut x = 0;
        while x < width {
            let dark = colors[y * width + x] == qrcode::Color::Dark;
            let start = x;
            while x < width && (colors[y * width + x] == qrcode::Color::Dark) == dark {
                x += 1;
            }
            let run = div()
                .w(px(MODULE * (x - start) as f32))
                .h_full()
                .when(dark, |run| run.bg(gpui_kit::black()));
            row = row.child(run);
        }
        row
    });
    div()
        .id("nostr-qr")
        .test_support()
        .p(px(MODULE * QUIET as f32))
        .bg(gpui_kit::white())
        .rounded(px(6.))
        .child(v_flex().children(rows))
        .into_any_element()
}
