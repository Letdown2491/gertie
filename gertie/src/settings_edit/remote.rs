//! The Remote access page (#65): one switch and port to run the local
//! server, one pairing card with a QR of the plain Noscat address and a
//! 6-digit code to type, and a flat list of paired devices. Every control
//! writes only `[remote]` to `config.toml` and reconciles
//! `RemoteController` straight away.

use super::{
    InputEvent, InputState, SettingsPanelView, section_note, setting_row, settings_card, well,
};
use crate::ink;
use crate::qr::qr_code_element;
use crate::remote::{
    NoscatServiceState, expose_via_noscat, global_controller, local_port_url, noscat_service_url,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, button::Button, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, Entity, SharedString, Window, div, px};
use std::time::Duration;

impl SettingsPanelView {
    /// Writes only `[remote]` (never half-typed endpoint or budget drafts),
    /// then reconciles the running server with the saved settings.
    fn save_remote_only(
        &mut self,
        enabled: bool,
        port: u16,
        device_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let edits = crate::config::RemoteEdits {
            enabled: Some(enabled),
            port: Some(port),
            device_name: Some(device_name.clone()),
        };
        if let Some(path) = &self.summary.config_path
            && let Err(error) = edits.save(path)
        {
            self.remote_status = Some((error, true));
            cx.notify();
            return;
        }
        self.remote_enabled = enabled;
        self.remote_port_draft = port.to_string();
        self.remote_device_draft = device_name.clone().unwrap_or_default();
        self.summary.remote.enabled = enabled;
        self.summary.remote.port = port;
        self.summary.remote.device_name = device_name.clone();

        if let Some(controller) = global_controller(cx) {
            let config_path = self.summary.config_path.clone();
            controller.update(cx, |c, cx| {
                c.config_path = config_path;
                c.reconcile_config(enabled, port, device_name.as_deref(), cx);
                if enabled {
                    c.poll_noscat_proxy(cx);
                }
            });
        }
        let error = global_controller(cx).and_then(|c| c.update(cx, |c, _| c.last_error.clone()));
        if let Some(error) = error {
            self.remote_status = Some((error, true));
        } else {
            self.remote_status = None;
            cx.emit(super::SettingsEvent::Saved);
        }
        cx.notify();
    }

    fn commit_remote_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.remote_port_input {
            self.remote_port_draft = input.read(cx).value().to_string();
        }
        if let Some(input) = &self.remote_device_input {
            self.remote_device_draft = input.read(cx).value().to_string();
        }
        let draft = self.remote_port_draft.trim().to_string();
        let port = if draft.is_empty() {
            self.summary.remote.port
        } else {
            match draft.parse::<u16>().ok().filter(|p| *p != 0) {
                Some(port) => port,
                None => {
                    self.remote_status =
                        Some(("Port must be a number from 1 to 65535.".to_string(), true));
                    cx.notify();
                    return;
                }
            }
        };
        let device = self
            .remote_device_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_else(|| self.remote_device_draft.clone());
        let device_name = if device.trim().is_empty() {
            None
        } else {
            Some(device.trim().to_string())
        };
        let enabled = self.remote_enabled;
        self.save_remote_only(enabled, port, device_name, cx);
        self.reseed_remote_inputs(window, cx);
    }

    fn reseed_remote_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.remote_port_input {
            let value = self.remote_port_draft.clone();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        if let Some(input) = &self.remote_device_input {
            let value = self.remote_device_draft.clone();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn remote_field_event(
        &mut self,
        input: Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        let is_port = self
            .remote_port_input
            .as_ref()
            .is_some_and(|slot| slot.entity_id() == input.entity_id());
        let value = input.read(cx).value().to_string();
        if is_port {
            self.remote_port_draft = value;
        } else {
            self.remote_device_draft = value;
        }
        if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
            let port = self
                .remote_port_draft
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .or(if self.remote_port_draft.trim().is_empty() {
                    Some(self.summary.remote.port)
                } else {
                    None
                });
            let Some(port) = port else {
                self.remote_status =
                    Some(("Port must be a number from 1 to 65535.".to_string(), true));
                cx.notify();
                return;
            };
            if port == self.summary.remote.port
                && self.remote_device_draft.trim()
                    == self.summary.remote.device_name.as_deref().unwrap_or("")
            {
                return;
            }
            let device_name = if self.remote_device_draft.trim().is_empty() {
                None
            } else {
                Some(self.remote_device_draft.trim().to_string())
            };
            let enabled = self.remote_enabled;
            self.save_remote_only(enabled, port, device_name, cx);
        }
    }

    fn remote_input(
        slot: &mut Option<Entity<InputState>>,
        draft: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        slot.get_or_insert_with(|| {
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            cx.subscribe(&state, Self::remote_field_event).detach();
            if !draft.is_empty() {
                let value = draft.to_string();
                state.update(cx, |state, cx| state.set_value(value, window, cx));
            }
            state
        })
        .clone()
    }

    fn watch_remote_panel(&mut self, cx: &mut Context<Self>) {
        if self.remote_watching {
            return;
        }
        self.remote_watching = true;
        if let Some(controller) = global_controller(cx) {
            controller.update(cx, |c, cx| c.poll_noscat_proxy(cx));
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.section == super::SettingsSection::Remote {
                            cx.notify();
                            true
                        } else {
                            this.remote_watching = false;
                            false
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn render_remote(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.watch_remote_panel(cx);
        let theme = cx.theme().clone();
        let pal = ink::palette(cx);
        let enabled = self.remote_enabled;

        // ── Card 1: the switch, the port, the optional name override ──
        let mut card = settings_card("Remote access", cx).gap_2();

        let remote_switch = super::blue_switch("remote-switch", enabled, cx).on_click(cx.listener(
            move |this, checked, window, cx| {
                this.remote_enabled_changed(window, *checked, cx);
            },
        ));
        card = card.child(
            setting_row(
                "Enable remote access",
                Some(
                    "Listens on 127.0.0.1 only. Paired devices can read every chat and its pictures, write to them, answer questions and approve tools."
                        .into(),
                ),
                remote_switch,
                cx,
            )
            .into_any_element(),
        );

        let port_input = Self::remote_input(
            &mut self.remote_port_input,
            &self.remote_port_draft,
            "7171",
            window,
            cx,
        );
        self.remote_port_draft = port_input.read(cx).value().to_string();
        let save_port = ink::quiet_button(Button::new("remote-save-port"), false, cx)
            .label("Save")
            .on_click(cx.listener(|this, _, window, cx| {
                this.commit_remote_fields(window, cx);
            }));
        card = card.child(setting_row(
            "Port",
            None,
            h_flex()
                .gap_2()
                .w(px(200.))
                .child(
                    div()
                        .id("remote-port")
                        .test_support()
                        .flex_1()
                        .child(well(&port_input, cx)),
                )
                .child(save_port),
            cx,
        ));

        let device_input = Self::remote_input(
            &mut self.remote_device_input,
            &self.remote_device_draft,
            "this computer's Noscat name",
            window,
            cx,
        );
        self.remote_device_draft = device_input.read(cx).value().to_string();
        let save_device = ink::quiet_button(Button::new("remote-save-device"), false, cx)
            .label("Save")
            .on_click(cx.listener(|this, _, window, cx| {
                this.commit_remote_fields(window, cx);
            }));
        card = card.child(setting_row(
            "Computer name in the link",
            Some("Only needed if Noscat calls this computer something else.".into()),
            h_flex()
                .gap_2()
                .w(px(260.))
                .child(
                    div()
                        .id("remote-device-name")
                        .test_support()
                        .flex_1()
                        .child(well(&device_input, cx)),
                )
                .child(save_device),
            cx,
        ));

        // ── Card 2: pair a phone (QR of the plain address + 6-digit code) ──
        let mut pair_card = settings_card("Pair a phone", cx).gap_2();
        if !enabled {
            pair_card = pair_card.child(section_note(
                "Turn on Remote access above to pair a phone.",
                cx,
            ));
        } else {
            let remaining =
                global_controller(cx).and_then(|c| c.update(cx, |c, _| c.pair_code_remaining()));
            if self.remote_pair_code.is_none() || remaining.is_none() {
                self.mint_remote_code(cx);
            }
            let remaining =
                global_controller(cx).and_then(|c| c.update(cx, |c, _| c.pair_code_remaining()));
            let device_name = {
                let trimmed = self.remote_device_draft.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            };
            let phone_url = noscat_service_url(device_name.as_deref());
            let local_port = global_controller(cx)
                .and_then(|c| c.update(cx, |c, _| c.running_port()))
                .unwrap_or(self.summary.remote.port);
            let local_url = local_port_url(local_port);
            let noscat_state = global_controller(cx)
                .and_then(|c| c.update(cx, |c, _| c.noscat_probe.map(|(_, s)| s)));

            // Live Noscat status: say plainly when the phone's URL will fail and why.
            match noscat_state {
                Some(NoscatServiceState::Web) => {
                    pair_card = pair_card.child(
                        div()
                            .id("remote-noscat-status")
                            .test_support()
                            .text_size(px(12.))
                            .text_color(pal.pass)
                            .child("Noscat is sharing gertie as a Web service."),
                    );
                }
                Some(NoscatServiceState::Tcp) => {
                    pair_card = pair_card.child(
                        v_flex()
                            .id("remote-noscat-status")
                            .test_support()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(pal.vermilion)
                                    .child("Noscat shares gertie as TCP, so a phone browser says \"Not a web service\"." ),
                            )
                            .child(section_note(
                                format!("To fix it in Noscat Desktop: open Services, click the trash icon on gertie, then click Add service with name gertie, port {local_port}, Web (not TCP), and access set to Everyone (or Chosen devices with your phone ticked). The status here refreshes within five seconds."),
                                cx,
                            )),
                    );
                }
                Some(NoscatServiceState::NotShared) => {
                    pair_card = pair_card.child(
                        v_flex()
                            .id("remote-noscat-status")
                            .test_support()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(pal.vermilion)
                                    .child("Noscat is running on this computer, but gertie is not shared yet."),
                            )
                            .child(section_note(
                                format!("In Noscat Desktop open Services, click Add service, and use name gertie, port {}, Web (not TCP), and access Everyone (or Chosen devices with your phone ticked).", local_port),
                                cx,
                            )),
                    );
                }
                Some(NoscatServiceState::ProxyOffline) | None => {
                    pair_card = pair_card.child(section_note(
                        "Noscat's service proxy isn't answering on 127.0.0.1:7080 yet. Open Noscat Desktop (or start your Noscat node) to reach Gertie from a phone by name.",
                        cx,
                    ));
                }
            }

            // The QR holds the plain base URL: a fresh paste, bookmark or Noscat Open
            // navigation passes Noscat's proxy checks, and nothing secret rides in
            // browser history. Scanner-app previews are refused by Noscat itself, so
            // say so plainly in one sentence.
            let qr_url = format!("{phone_url}/");
            let mut qr_block = v_flex()
                .gap_2()
                .items_center()
                .child(qr_code_element(&qr_url, "remote-pair-qr"));
            qr_block = qr_block.child(
                div()
                    .text_size(px(11.))
                    .text_color(pal.text_muted)
                    .child("Pair page"),
            );

            let mut code_block = v_flex().flex_1().min_w_0().gap_2();
            if let Some(code) = self.remote_pair_code.clone() {
                let pretty = format!("{} {}", &code[..3], &code[3..]);
                let ttl_secs = remaining.map(|d| d.as_secs()).unwrap_or(0);
                let copy_code = ink::quiet_button(Button::new("remote-copy-code"), false, cx)
                    .label("Copy code")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(code.clone()));
                    }));
                let new_code = ink::quiet_button(Button::new("remote-new-code"), false, cx)
                    .label("New code")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.mint_remote_code(cx);
                    }));
                code_block = code_block
                    .child(
                        div()
                            .id("remote-pair-code")
                            .test_support()
                            .font_family(ink::MONO)
                            .text_size(px(32.))
                            .line_height(gpui_kit::relative(1.1))
                            .text_color(pal.text)
                            .child(pretty),
                    )
                    .child(section_note(
                        format!(
                            "Type this on your phone (valid {} min {} sec). Five wrong guesses or pairing once uses it up.",
                            ttl_secs / 60,
                            ttl_secs % 60
                        ),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(copy_code)
                            .child(new_code),
                    );
            }

            pair_card = pair_card.child(
                h_flex()
                    .gap_4()
                    .items_start()
                    .child(qr_block)
                    .child(code_block),
            );

            pair_card = pair_card.child(
                div()
                    .id("remote-pair-url")
                    .test_support()
                    .font_family(ink::MONO)
                    .text_size(px(12.))
                    .text_color(pal.text)
                    .child(qr_url.clone()),
            );
            let copy_url = ink::quiet_button(Button::new("remote-copy-url"), false, cx)
                .label("Copy address")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(qr_url.clone()));
                }));
            let open_local = ink::quiet_button(Button::new("remote-open-local-pair"), false, cx)
                .label("Open on this computer")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.open_url(&local_url);
                }));
            let mut link_row = h_flex()
                .gap_2()
                .flex_wrap()
                .child(copy_url)
                .child(open_local);
            if matches!(
                noscat_state,
                Some(NoscatServiceState::Tcp | NoscatServiceState::NotShared)
            ) {
                let dir_url = "http://localhost:7080".to_string();
                link_row = link_row.child(
                    ink::quiet_button(Button::new("remote-open-noscat-dir"), false, cx)
                        .label("Open Noscat directory")
                        .on_click(move |_, _, cx| cx.open_url(&dir_url)),
                );
            }
            if let Some(
                NoscatServiceState::Tcp
                | NoscatServiceState::NotShared
                | NoscatServiceState::ProxyOffline,
            ) = noscat_state
            {
                let can_cli_share = !crate::remote::noscat_desktop_running()
                    && crate::remote::noscat_binary_on_path().is_some();
                if can_cli_share {
                    let port_for_cli = global_controller(cx)
                        .and_then(|c| c.update(cx, |c, _| c.running_port()))
                        .unwrap_or(self.summary.remote.port);
                    let busy = self.remote_noscat_busy;
                    link_row = link_row.child(
                        ink::quiet_button(Button::new("remote-expose-noscat"), true, cx)
                            .label(if busy {
                                "Sharing..."
                            } else {
                                "Share through Noscat"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.remote_noscat_busy {
                                    return;
                                }
                                this.remote_noscat_busy = true;
                                this.remote_noscat_result = None;
                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    let (msg, ok, _) = cx
                                        .background_executor()
                                        .spawn(async move { expose_via_noscat(port_for_cli) })
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        this.remote_noscat_busy = false;
                                        this.remote_noscat_result = Some((msg, ok));
                                        if let Some(controller) = global_controller(cx) {
                                            controller.update(cx, |c, cx| c.poll_noscat_proxy(cx));
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                    );
                }
            }
            pair_card = pair_card.child(link_row);

            if let Some((msg, ok)) = &self.remote_noscat_result {
                pair_card = pair_card.child(
                    div()
                        .id("remote-noscat-result")
                        .test_support()
                        .text_size(px(11.5))
                        .text_color(if *ok { pal.pass } else { pal.vermilion })
                        .child(SharedString::from(msg.clone())),
                );
            }

            if self.remote_pair_code.is_none() {
                pair_card = pair_card.child(section_note(
                    "Waiting for the local server to start before minting a code. Check the status message on the Remote access card.",
                    cx,
                ));
            }

            pair_card = pair_card.child(section_note(
                "How to open it on your phone: tap Open next to gertie in the phone's Noscat app, or copy the address above and paste it into the browser's address bar. Scanning the QR with a camera app opens it as a cross-site link, which Noscat refuses (\"serves a member's service only to its own pages\"): instead type the address in the browser bar. Nostr posts, skill saves, and Full access switches still have to be answered at this computer.",
                cx,
            ));
        }

        // ── Card 3: paired devices (a sibling card, never nested) ──
        let mut devices_card = settings_card("Paired devices", cx).gap_2();
        let devices = global_controller(cx)
            .and_then(|c| c.update(cx, |c, _| Some(c.paired_devices())))
            .unwrap_or_default();
        if devices.is_empty() {
            devices_card = devices_card.child(section_note("No devices paired yet.", cx));
        } else {
            for device in &devices {
                let id = device.id;
                let label = device.label.clone();
                let created = device.created_at.clone();
                let last_seen = device
                    .last_seen_at
                    .clone()
                    .unwrap_or_else(|| "never".to_string());
                let meta = format!("Paired {created} · Last seen {last_seen}");
                let forget = ink::quiet_button(
                    Button::new(SharedString::from(format!("remote-forget-{id}"))),
                    false,
                    cx,
                )
                .label("Forget")
                .on_click(cx.listener(move |_, _, _, cx| {
                    if let Some(controller) = global_controller(cx) {
                        controller.update(cx, |c, _| {
                            c.forget_device_by_id(id);
                        });
                    }
                    cx.notify();
                }));
                devices_card = devices_card.child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .child(div().text_size(px(12.5)).child(label))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme.muted_foreground)
                                        .child(meta),
                                ),
                        )
                        .child(forget),
                );
            }
            devices_card = devices_card.child(
                h_flex().justify_end().child(
                    ink::quiet_button(Button::new("remote-forget-all"), false, cx)
                        .label("Forget all")
                        .on_click(cx.listener(|_, _, _, cx| {
                            if let Some(controller) = global_controller(cx) {
                                controller.update(cx, |c, _| c.unpair_all());
                            }
                            cx.notify();
                        })),
                ),
            );
        }

        if let Some((message, is_error)) = &self.remote_status {
            let color = if *is_error { theme.danger } else { pal.pass };
            card = card.child(
                div()
                    .id("remote-status")
                    .test_support()
                    .text_size(px(12.))
                    .text_color(color)
                    .child(SharedString::from(message.clone())),
            );
        }

        v_flex()
            .w_full()
            .gap_3()
            .child(card)
            .child(pair_card)
            .child(devices_card)
            .into_any_element()
    }

    fn mint_remote_code(&mut self, cx: &mut Context<Self>) {
        if let Some(controller) = global_controller(cx) {
            let code = controller.update(cx, |c, _| {
                c.invalidate_pair_code();
                c.mint_pair_code()
            });
            self.remote_pair_code = code;
        }
    }

    /// Switch flip from the Remote access card: write `[remote]` with the
    /// new enabled flag and start or stop the listener now.
    pub(super) fn remote_enabled_changed(
        &mut self,
        window: &mut Window,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        self.remote_enabled = on;
        let port = self
            .remote_port_input
            .as_ref()
            .and_then(|input| input.read(cx).value().trim().parse::<u16>().ok())
            .filter(|p| *p != 0)
            .unwrap_or(self.summary.remote.port);
        let device = self
            .remote_device_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_else(|| self.remote_device_draft.clone());
        let device_name = {
            let trimmed = device.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        self.save_remote_only(on, port, device_name, cx);
        self.reseed_remote_inputs(window, cx);
        if on {
            self.mint_remote_code(cx);
        } else {
            self.remote_pair_code = None;
        }
        cx.notify();
    }
}
