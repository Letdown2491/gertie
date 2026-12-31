//! The Remote access page (#65): enable the loopback listener, pick its
//! port, pair another device by QR code or one-time code, and forget paired
//! devices. Every control writes only `[remote]` to `config.toml` and
//! reconciles `RemoteController` straight away.

use super::{
    InputEvent, InputState, SettingsPanelView, section_note, setting_row, settings_card, well,
};
use crate::ink;
use crate::qr::qr_code_element;
use crate::remote::{
    expose_via_noscat, global_controller, noscat_binary_on_path, noscat_service_url,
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
        let device = self.remote_device_draft.trim().to_string();
        let device_name = if device.is_empty() {
            None
        } else {
            Some(device)
        };
        self.save_remote_only(self.remote_enabled, port, device_name, cx);
        self.reseed_remote_inputs(window, cx);
    }

    fn reseed_remote_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.remote_port_input {
            let value = self.remote_port_draft.clone();
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        if let Some(input) = &self.remote_device_input {
            let value = self.remote_device_draft.clone();
            input.update(cx, |input, cx| input.set_value(value, window, cx));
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
                .filter(|p| *p != 0);
            let Some(port) = port else {
                self.remote_status =
                    Some(("Port must be a number from 1 to 65535.".to_string(), true));
                cx.notify();
                return;
            };
            let device = self.remote_device_draft.trim().to_string();
            let device_name = if device.is_empty() {
                None
            } else {
                Some(device)
            };
            self.save_remote_only(self.remote_enabled, port, device_name, cx);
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
                    "Off by default. Serves 127.0.0.1 only; noscat's named services carry it to your other devices."
                        .into(),
                ),
                remote_switch,
                cx,
            )
            .into_any_element(),
        );
        card = card.child(section_note(
            "Other local user accounts and processes on this machine can also reach 127.0.0.1 on this port, so pairing still matters. Turning Remote access off closes the port.",
            cx,
        ));

        // Port + device name rows with their own Save buttons.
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
            "Listen port",
            Some("Default 7171, on 127.0.0.1 only.".into()),
            h_flex()
                .gap_2()
                .w(px(240.))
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
            "noscat device name",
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
            "Device name",
            Some("Optional override for the noscat URL label.".into()),
            h_flex()
                .gap_2()
                .w(px(340.))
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

        let running_port = global_controller(cx)
            .and_then(|c| c.update(cx, |c, _| Some(c.running_port())))
            .flatten();

        if enabled {
            let device_override = {
                let trimmed = self.remote_device_draft.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            };
            let label_for_urls = crate::remote::effective_device_label(device_override.as_deref());
            let service_url = noscat_service_url(device_override.as_deref());
            let effective_port = running_port.unwrap_or(self.summary.remote.port);

            // Pairing card.
            let mut pair_card = settings_card("Pair a device", cx).gap_2();
            if let Some(port) = running_port {
                pair_card = pair_card.child(
                    div()
                        .id("remote-listening-status")
                        .test_support()
                        .text_size(px(12.))
                        .text_color(pal.pass)
                        .child(format!("Listening on 127.0.0.1:{port}")),
                );

                if self.remote_pair_code.is_none() {
                    self.mint_remote_code(cx);
                }
                let remaining = global_controller(cx)
                    .and_then(|c| c.update(cx, |c, _| Some(c.pair_code_remaining())))
                    .flatten();
                if remaining.map(|d| d.is_zero()).unwrap_or(true) && self.remote_pair_code.is_some()
                {
                    self.mint_remote_code(cx);
                }
                let remaining_secs = global_controller(cx)
                    .and_then(|c| c.update(cx, |c, _| Some(c.pair_code_remaining())))
                    .flatten()
                    .map(|d| d.as_secs())
                    .unwrap_or(300);

                if let Some(code) = self.remote_pair_code.clone() {
                    let pairing_link = format!("{service_url}/pair?code={code}");
                    let local_pair_link =
                        format!("http://127.0.0.1:{effective_port}/pair?code={code}");
                    let short_entry = format!("{label_for_urls}  {code}");
                    let short_url_only = format!("gertie.{label_for_urls}.localhost");

                    pair_card = pair_card.child(
                        h_flex()
                            .justify_center()
                            .child(qr_code_element(&pairing_link, "remote-qr")),
                    );

                    // Copyable pairing URL row.
                    pair_card = pair_card.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .id("remote-pairing-url")
                                    .test_support()
                                    .flex_1()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(pal.line)
                                    .font_family(ink::MONO)
                                    .text_size(px(12.))
                                    .text_color(theme.foreground)
                                    .child(SharedString::from(pairing_link.clone())),
                            )
                            .child(
                                ink::quiet_button(Button::new("remote-copy-url"), false, cx)
                                    .label("Copy URL")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            pairing_link.clone(),
                                        ));
                                    })),
                            ),
                    );

                    pair_card = pair_card.child(
                        h_flex().child(
                            ink::quiet_button(Button::new("remote-open-local-pair"), false, cx)
                                .label("Open on this computer")
                                .on_click(move |_, _, cx| {
                                    cx.open_url(&local_pair_link);
                                }),
                        ),
                    );

                    // One-time code visibly below the QR (spec line 61).
                    pair_card = pair_card.child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .id("remote-pair-code")
                                    .test_support()
                                    .font_family(ink::MONO)
                                    .text_size(px(20.))
                                    .text_color(theme.foreground)
                                    .child(SharedString::from(code.clone())),
                            )
                            .child({
                                let code_to_copy = code.clone();
                                ink::quiet_button(Button::new("remote-copy-code"), false, cx)
                                    .label("Copy code")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            code_to_copy.clone(),
                                        ));
                                    }))
                            })
                            .child(
                                div()
                                    .id("remote-pair-countdown")
                                    .test_support()
                                    .text_size(px(12.))
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "Expires in {}:{:02}",
                                        remaining_secs / 60,
                                        remaining_secs % 60
                                    )),
                            ),
                    );

                    // Second copyable short string (`gertie.<device>.localhost` plus code).
                    pair_card = pair_card.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .id("remote-pair-short")
                                    .test_support()
                                    .flex_1()
                                    .font_family(ink::MONO)
                                    .text_size(px(12.))
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(short_entry.clone())),
                            )
                            .child(
                                ink::quiet_button(Button::new("remote-copy-short"), false, cx)
                                    .label("Copy short form")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            short_entry.clone(),
                                        ));
                                    })),
                            ),
                    );

                    let code_for_note = code.clone();
                    let instruction = format!(
                        "If that link doesn't open on your phone, open the URL Noscat's Services list shows on your phone and add /pair?code={code_for_note}."
                    );
                    pair_card = pair_card.child(section_note(instruction, cx));
                    pair_card = pair_card.child(section_note(
                        format!("Short host on your phone: {short_url_only}"),
                        cx,
                    ));
                }
            } else {
                let error = global_controller(cx)
                    .and_then(|c| c.update(cx, |c, _| Some(c.last_error.clone())))
                    .flatten();
                pair_card =
                    pair_card.child(
                        div()
                            .id("remote-listening-status")
                            .test_support()
                            .text_size(px(12.))
                            .text_color(theme.danger)
                            .child(error.unwrap_or_else(|| {
                                "Starting the listener on 127.0.0.1…".to_string()
                            })),
                    );
            }
            card = card.child(pair_card);

            // Noscat exposure card.
            let mut noscat_card = settings_card("Expose through noscat", cx).gap_2();
            if noscat_binary_on_path().is_some() {
                noscat_card = noscat_card.child(
                    h_flex().child(
                        ink::quiet_button(Button::new("remote-expose-noscat"), true, cx)
                            .label("Run noscat expose add gertie")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let default_port = this.summary.remote.port;
                                let port = this
                                    .remote_port_input
                                    .as_ref()
                                    .and_then(|input| {
                                        input.read(cx).value().trim().parse::<u16>().ok()
                                    })
                                    .filter(|p| *p != 0)
                                    .unwrap_or(default_port);
                                let override_name = {
                                    let t = this.remote_device_draft.trim().to_string();
                                    if t.is_empty() { None } else { Some(t) }
                                };
                                let (msg, ok, _) = expose_via_noscat(port);
                                this.remote_noscat_result = if ok {
                                    Some((
                                        format!(
                                            "{msg} Open {} from your other device.",
                                            noscat_service_url(override_name.as_deref())
                                        ),
                                        false,
                                    ))
                                } else {
                                    Some((msg, true))
                                };
                                cx.notify();
                            })),
                    ),
                );
            }

            let hint = format!(
                "Open Noscat → Services and add a service named `gertie` on port `{effective_port}` (loopback `127.0.0.1`). Then open the address below from your other device."
            );
            noscat_card = noscat_card.child(section_note(hint, cx));
            noscat_card = noscat_card.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id("remote-service-url")
                            .test_support()
                            .flex_1()
                            .font_family(ink::MONO)
                            .text_size(px(12.5))
                            .text_color(theme.foreground)
                            .child(SharedString::from(service_url.clone())),
                    )
                    .child(
                        ink::quiet_button(Button::new("remote-copy-service-url"), false, cx)
                            .label("Copy")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                    service_url.clone(),
                                ));
                            })),
                    ),
            );
            if let Some((msg, is_err)) = &self.remote_noscat_result {
                noscat_card = noscat_card.child(
                    div()
                        .id("remote-noscat-result")
                        .test_support()
                        .text_size(px(12.))
                        .text_color(if *is_err { theme.danger } else { pal.pass })
                        .child(SharedString::from(msg.clone())),
                );
            }
            card = card.child(noscat_card);
        } else if let Some(port) = running_port {
            card = card.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(format!("Currently listening on 127.0.0.1:{port}.")),
            );
        }

        // Paired devices card: label, paired date, last seen, Forget per row + Forget all.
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
        card = card.child(devices_card);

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

        card.into_any_element()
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

    /// Switch flip from `switch_row`: write `[remote]` with the new enabled
    /// flag and start or stop the listener now.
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
