//! First run: with no endpoint the empty chat does the setup instead of
//! describing it. Pick a provider, paste a key (or use the one already
//! in the environment), and the chat is ready. Model names are asked of
//! the provider, never kept here: names go stale, addresses don't.

use super::*;
use crate::config::EndpointConfig;
use crate::ink;
use gpui_kit::relative;

/// A provider the first run can set up by itself.
struct Provider {
    /// The endpoint's name in the config.
    name: &'static str,
    label: &'static str,
    base_url: &'static str,
    /// The variable its key is usually kept in.
    key_env: &'static str,
    /// The provider's own "pick a model for me" id, used only when its
    /// list carries it.
    auto: Option<&'static str>,
}

const PROVIDERS: [Provider; 3] = [
    Provider {
        name: "openrouter",
        label: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        key_env: "OPENROUTER_API_KEY",
        auto: Some("openrouter/auto"),
    },
    Provider {
        name: "ppq",
        label: "ppq.ai",
        base_url: "https://api.ppq.ai/v1",
        key_env: "PPQ_API_KEY",
        auto: None,
    },
    Provider {
        name: "groq",
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        key_env: "GROQ_API_KEY",
        auto: None,
    },
];

/// How many models the list shows at once; typing narrows the rest.
const MODELS_SHOWN: usize = 12;

/// A model on offer, and where it is served.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Choice {
    base_url: String,
    model: String,
}

#[derive(Default)]
enum Step {
    #[default]
    Key,
    Asking,
    Pick(Vec<Choice>),
    Failed(String),
}

#[derive(Default)]
pub(super) struct FirstRun {
    provider: usize,
    step: Step,
    key: Option<Entity<InputState>>,
    filter: Option<Entity<InputState>>,
    /// Counts the questions asked, so a slow answer for a provider the
    /// person has left is dropped.
    asked: u64,
    /// The endpoint is in: the composer takes the focus next frame.
    done: bool,
}

/// The variable holding this provider's key, when it is set.
fn key_in_environment(provider: &Provider) -> Option<&'static str> {
    std::env::var(provider.key_env)
        .is_ok_and(|key| !key.trim().is_empty())
        .then_some(provider.key_env)
}

/// The choices whose model name holds `needle`.
fn narrowed<'a>(choices: &'a [Choice], needle: &str) -> Vec<&'a Choice> {
    let needle = needle.trim().to_lowercase();
    choices
        .iter()
        .filter(|choice| choice.model.to_lowercase().contains(&needle))
        .collect()
}

impl ChatView {
    /// Whether the chat has no model to talk to.
    pub(super) fn no_endpoint(&self) -> bool {
        self.endpoint_label.starts_with("no endpoint configured")
    }

    /// Makes the fields (which need the window) while the setup shows,
    /// and hands the focus to the composer once it is done.
    pub(super) fn prepare_first_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.no_endpoint() {
            if std::mem::take(&mut self.first_run.done) {
                self.first_run = FirstRun::default();
                window.focus(&self.input.read(cx).focus_handle(cx), cx);
            }
            return;
        }
        if self.first_run.key.is_some() || !self.turns.is_empty() {
            return;
        }
        let key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste your key")
                .masked(true)
        });
        cx.subscribe(&key, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.first_run_ask(cx);
            }
        })
        .detach();
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Type to narrow the list"));
        cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.first_run.key = Some(key);
        self.first_run.filter = Some(filter);
    }

    fn first_run_provider(&mut self, provider: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.first_run.provider = provider;
        self.first_run.step = Step::Key;
        self.first_run.asked += 1;
        // A key belongs to one provider: it never follows to the next.
        for field in [&self.first_run.key, &self.first_run.filter]
            .into_iter()
            .flatten()
        {
            field.update(cx, |state, cx| state.set_value("", window, cx));
        }
        cx.notify();
    }

    /// The key as typed, when no variable already holds one.
    fn first_run_key(&self, cx: &App) -> Option<String> {
        let key = self.first_run.key.as_ref()?.read(cx).value();
        let key = key.trim();
        (!key.is_empty()).then(|| key.to_string())
    }

    /// Asks the provider (or this computer's usual ports) what it
    /// serves. Nothing is asked before this click.
    fn first_run_ask(&mut self, cx: &mut Context<Self>) {
        if matches!(self.first_run.step, Step::Asking) {
            return;
        }
        let provider = PROVIDERS.get(self.first_run.provider);
        let key = match provider {
            Some(provider) => {
                let key = key_in_environment(provider)
                    .and_then(|name| std::env::var(name).ok())
                    .or_else(|| self.first_run_key(cx));
                if key.is_none() {
                    self.first_run.step = Step::Failed(format!(
                        "Paste a key first, or set {} and reopen Gertie.",
                        provider.key_env
                    ));
                    cx.notify();
                    return;
                }
                key
            }
            None => None,
        };
        self.first_run.asked += 1;
        self.first_run.step = Step::Asking;
        cx.notify();
        let asked = self.first_run.asked;
        let base_url = provider.map(|provider| provider.base_url);
        cx.spawn(async move |this, cx| {
            let answer =
                cx.background_executor()
                    .spawn(async move {
                        match base_url {
                            Some(base_url) => {
                                gertie_providers::discover::list_models(base_url, key.as_deref())
                                    .map(|models| {
                                        models
                                            .into_iter()
                                            .map(|model| Choice {
                                                base_url: base_url.to_string(),
                                                model,
                                            })
                                            .collect::<Vec<_>>()
                                    })
                            }
                            None => Ok(gertie_providers::discover::scan()
                                .into_iter()
                                .flat_map(|found| {
                                    let base_url = found.base_url;
                                    found.models.into_iter().map(move |model| Choice {
                                        base_url: base_url.clone(),
                                        model,
                                    })
                                })
                                .collect()),
                        }
                    })
                    .await;
            let _ = this.update(cx, |this, cx| {
                if this.first_run.asked == asked {
                    this.first_run_answer(answer, cx);
                }
            });
        })
        .detach();
    }

    fn first_run_answer(&mut self, answer: Result<Vec<Choice>, String>, cx: &mut Context<Self>) {
        let provider = PROVIDERS.get(self.first_run.provider);
        let label = provider.map_or("This computer", |provider| provider.label);
        match answer {
            Err(error) => self.first_run.step = Step::Failed(error),
            Ok(choices) if choices.is_empty() => {
                self.first_run.step = Step::Failed(if provider.is_some() {
                    format!("{label} lists no models for this key.")
                } else {
                    "No model server answered on this computer. Start one, load a model, \
                     and try again."
                        .into()
                });
            }
            Ok(choices) => {
                let auto = provider
                    .and_then(|provider| provider.auto)
                    .and_then(|auto| choices.iter().find(|choice| choice.model == auto))
                    .cloned();
                // One model, or the provider's own router: nothing to ask.
                match auto.or_else(|| (choices.len() == 1).then(|| choices[0].clone())) {
                    Some(choice) => self.first_run_save(choice, cx),
                    None => self.first_run.step = Step::Pick(choices),
                }
            }
        }
        cx.notify();
    }

    /// Writes the endpoint through the settings panel's own save, which
    /// reloads the config everywhere.
    fn first_run_save(&mut self, choice: Choice, cx: &mut Context<Self>) {
        let provider = PROVIDERS.get(self.first_run.provider);
        let from_environment = provider.and_then(key_in_environment);
        let endpoint = EndpointConfig {
            name: provider.map_or("local", |provider| provider.name).into(),
            base_url: choice.base_url,
            model: choice.model,
            wire: None,
            api_key: if provider.is_some() && from_environment.is_none() {
                self.first_run_key(cx)
            } else {
                None
            },
            api_key_env: from_environment.map(str::to_string),
            context_window: None,
            stall_timeout_secs: None,
            fallback: None,
            reasoning_effort: None,
            memory_writes: None,
            tool_guidance: None,
            vision: None,
            workspace_state: None,
            output: None,
        };
        let saved = self
            .settings_panel
            .update(cx, |panel, cx| panel.add_endpoint(&endpoint, cx));
        match saved {
            Ok(()) => self.first_run.done = true,
            Err(error) => self.first_run.step = Step::Failed(error),
        }
        cx.notify();
    }

    /// The setup card, in the empty transcript's place.
    pub(super) fn render_first_run(&self, cx: &Context<Self>) -> AnyElement {
        let pal = ink::palette(cx);
        let run = &self.first_run;
        let provider = PROVIDERS.get(run.provider);
        let asking = matches!(run.step, Step::Asking);
        let environment = provider.and_then(key_in_environment);

        let chips = h_flex()
            .flex_wrap()
            .gap(px(9.))
            .pt(px(20.))
            .pb(px(18.))
            .children(
                PROVIDERS
                    .iter()
                    .map(|provider| provider.label)
                    .chain(["Local"])
                    .enumerate()
                    .map(|(at, label)| {
                        let on = at == run.provider;
                        h_flex()
                            .id(SharedString::from(format!("first-run-provider-{at}")))
                            .test_support()
                            .gap(px(7.))
                            .items_center()
                            .px(px(14.))
                            .py(px(5.))
                            .rounded_full()
                            .border_1()
                            .border_color(if on { pal.live } else { pal.line })
                            .bg(if on { pal.picked } else { pal.square_on })
                            .cursor_pointer()
                            .text_size(px(12.))
                            .line_height(relative(1.3))
                            .text_color(if on { pal.picked_text } else { pal.text })
                            .hover(|chip| chip.border_color(pal.live))
                            .child(div().size(px(7.)).rounded_full().bg(if on {
                                pal.live
                            } else {
                                pal.faint
                            }))
                            .child(label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.first_run_provider(at, window, cx)
                            }))
                    }),
            );

        let go = Button::new("first-run-go")
            .label(match (asking, provider.is_some()) {
                (true, _) => "Asking…",
                (false, true) => "Add and start",
                (false, false) => "Find my models",
            })
            .primary()
            .disabled(asking)
            .xsmall()
            .h(px(37.))
            .px(px(20.))
            .rounded(px(10.))
            .text_size(px(13.))
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .on_click(cx.listener(|this, _, _, cx| this.first_run_ask(cx)));
        let words = |text: String| {
            div()
                .text_size(px(12.5))
                .line_height(relative(1.6))
                .text_color(pal.text_muted)
                .child(text)
        };
        let field = h_flex()
            .w_full()
            .gap(px(9.))
            .items_center()
            .child(match (provider, environment) {
                (Some(_), None) => div()
                    .id("first-run-key")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .children(run.key.as_ref().map(|key| {
                        h_flex()
                            .w_full()
                            .h(px(37.))
                            .px(px(4.))
                            .rounded(px(10.))
                            .border_1()
                            .border_color(pal.line)
                            .bg(pal.well)
                            .font_family(ink::MONO)
                            .text_size(px(12.5))
                            .child(
                                Input::new(key)
                                    .small()
                                    .appearance(false)
                                    .w_full()
                                    .font_family(ink::MONO)
                                    .text_size(px(12.5)),
                            )
                    }))
                    .into_any_element(),
                (Some(_), Some(name)) => div()
                    .id("first-run-key-found")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .child(words(format!("Your key is already in {name}.")))
                    .into_any_element(),
                (None, _) => div()
                    .id("first-run-local")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .child(words(
                        "Looks for a model server on this computer. No key needed.".into(),
                    ))
                    .into_any_element(),
            })
            .child(go);

        let picker = match &run.step {
            Step::Pick(choices) => {
                let needle = run
                    .filter
                    .as_ref()
                    .map(|filter| filter.read(cx).value().to_string())
                    .unwrap_or_default();
                let matching = narrowed(choices, &needle);
                let more = matching.len().saturating_sub(MODELS_SHOWN);
                Some(
                    v_flex()
                        .id("first-run-models")
                        .test_support()
                        .w_full()
                        .pt(px(14.))
                        .gap_2()
                        .child(words("Which model? Click one to start.".into()))
                        .children(
                            run.filter
                                .as_ref()
                                .filter(|_| choices.len() > MODELS_SHOWN)
                                .map(|filter| Input::new(filter).small().w_full()),
                        )
                        .child(h_flex().flex_wrap().gap_1p5().children(
                            matching.into_iter().take(MODELS_SHOWN).enumerate().map(
                                |(at, choice)| {
                                    let choice = choice.clone();
                                    Button::new(SharedString::from(format!("first-run-model-{at}")))
                                        .label(choice.model.clone())
                                        .xsmall()
                                        .h(px(26.))
                                        .outline()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.first_run_save(choice.clone(), cx)
                                        }))
                                },
                            ),
                        ))
                        .when(more > 0, |list| {
                            list.child(words(format!("and {more} more: type to narrow the list")))
                        }),
                )
            }
            _ => None,
        };

        // What happens to the key, with the file it lands in.
        let config = crate::config::Config::path()
            .map(|path| tildify(&path))
            .unwrap_or_else(|| "~/.config/gertie/config.toml".into());
        let code = |text: String, at: std::ops::Range<usize>| {
            gpui_kit::StyledText::new(text)
                .with_highlights([(
                    at.clone(),
                    gpui_kit::HighlightStyle {
                        color: Some(pal.text_muted),
                        ..Default::default()
                    },
                )])
                .with_font_family_overrides([(at, ink::MONO.into())])
        };
        let stored = "Stored in ";
        let note = match (provider, environment) {
            (Some(_), None) => code(
                format!(
                    "{stored}{config}. Nothing leaves this machine until you ask for something."
                ),
                stored.len()..stored.len() + config.len(),
            ),
            _ => code(
                "Nothing leaves this machine until you ask for something.".into(),
                0..0,
            ),
        };
        let have = "Already have a key?";
        let read = format!("{have} It is read from ");
        let hint = provider.filter(|_| environment.is_none()).map(|provider| {
            let text = format!("{read}{}.", provider.key_env);
            let key = read.len()..read.len() + provider.key_env.len();
            gpui_kit::StyledText::new(text)
                .with_highlights([
                    (
                        0..have.len(),
                        gpui_kit::HighlightStyle {
                            color: Some(pal.text),
                            font_weight: Some(gpui_kit::FontWeight::SEMIBOLD),
                            ..Default::default()
                        },
                    ),
                    // Its own run, or the face below doesn't reach it.
                    (key.clone(), pal.text_muted.into()),
                ])
                .with_font_family_overrides([(key, ink::MONO.into())])
        });

        // The setup has the words side to itself: there is no chat to
        // name, and nothing to type to yet.
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(pal.paper)
            .flex()
            .items_center()
            .justify_center()
            .p(px(20.))
            .child(
                v_flex()
                    .id("first-run")
                    .test_support()
                    .w_full()
                    .max_w(px(520.))
                    .px(px(30.))
                    .pt(px(30.))
                    .pb(px(26.))
                    .rounded(px(16.))
                    .border_1()
                    .border_color(pal.line)
                    .bg(pal.card)
                    .font_family(ink::SANS)
                    .child(
                        div()
                            .font_family(ink::SERIF)
                            .text_size(px(23.))
                            .line_height(relative(1.25))
                            .text_color(pal.text)
                            .child(FIRST_RUN_HEADLINE),
                    )
                    .child(
                        div().pt(px(9.)).max_w(px(380.)).child(
                            words(
                                "Pick a provider and paste a key. That is the whole setup. You \
                                 can change any of it later in settings."
                                    .into(),
                            )
                            .text_size(px(13.)),
                        ),
                    )
                    .child(chips)
                    .child(field)
                    .children(picker)
                    .when_some(
                        match &run.step {
                            Step::Failed(error) => Some(error.clone()),
                            _ => None,
                        },
                        |card, error| {
                            card.child(
                                div()
                                    .id("first-run-error")
                                    .test_support()
                                    .pt(px(14.))
                                    .text_size(px(12.))
                                    .line_height(relative(1.5))
                                    .text_color(pal.danger)
                                    .child(error),
                            )
                        },
                    )
                    .child(
                        div()
                            .pt(px(14.))
                            .text_size(px(11.5))
                            .line_height(relative(1.6))
                            .text_color(pal.faint)
                            .child(note),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .pt(px(18.))
                            .gap_3()
                            .items_center()
                            .text_size(px(12.))
                            .text_color(pal.text_muted)
                            .child(div().flex_1().min_w_0().children(hint))
                            .child(
                                div()
                                    .id("empty-state-configure")
                                    .test_support()
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .text_size(px(11.5))
                                    .text_color(pal.faint)
                                    .hover(|link| link.text_color(pal.text))
                                    .tooltip(|window, cx| {
                                        Tooltip::new(
                                            "Any other OpenAI-compatible or Anthropic address, \
                                             in settings",
                                        )
                                        .build(window, cx)
                                    })
                                    .child("Something else")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings(window, cx);
                                        this.settings_panel.update(cx, |panel, cx| {
                                            panel.show_section(SettingsSection::Endpoints, cx)
                                        });
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}

pub(super) const FIRST_RUN_HEADLINE: &str = "Gertie needs a model to start.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_narrows_the_models_whatever_the_case() {
        let choice = |model: &str| Choice {
            base_url: "https://example.test/v1".into(),
            model: model.into(),
        };
        let choices = vec![choice("acme/Large"), choice("acme/small"), choice("other")];
        let names = |needle: &str| {
            narrowed(&choices, needle)
                .into_iter()
                .map(|choice| choice.model.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(""), vec!["acme/Large", "acme/small", "other"]);
        assert_eq!(names(" LARGE "), vec!["acme/Large"]);
        assert!(names("nothing").is_empty());
    }
}
