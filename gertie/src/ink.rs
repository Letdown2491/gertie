//! The look: paper for words, ink for work, and one hue per meaning.
//! Blue is running, amber is waiting on you, red is failed or full
//! access, green is passed, gray is at rest. One module owns the
//! palette, the two kit themes built from it (Night, the default, and
//! Day), and the embedded fonts, so every kit widget and every gertie
//! surface paints from the same values.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, ThemeMode, ThemeRegistry};
use gpui_kit::prelude::*;
use gpui_kit::{App, Hsla, SharedString, rgb};
use std::rc::Rc;

/// The prose and heading face: assistant replies, titles, captions.
pub const SERIF: &str = "Shippori Mincho";
/// The interface face: labels, buttons, the composer's furniture.
pub const SANS: &str = "Inter";
/// Code, paths, commands.
pub const MONO: &str = "IBM Plex Mono";

/// Gertie's own tokens, beyond what the kit theme names. Read through
/// [`palette`], which picks the set for the current mode.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// The rail's ground.
    pub rail: Hsla,
    /// The words pane.
    pub paper: Hsla,
    /// Ask cards and the composer on paper.
    pub paper_raised: Hsla,
    /// The work pane.
    pub ink: Hsla,
    /// Cards on ink.
    pub ink_raised: Hsla,
    /// The ensō's disc.
    pub disc: Hsla,
    /// Dividers on paper.
    pub line: Hsla,
    /// Dividers on ink.
    pub ink_line: Hsla,
    /// Outlines of controls on paper.
    pub control: Hsla,
    /// Primary text on paper.
    pub text: Hsla,
    /// Captions on paper.
    pub text_muted: Hsla,
    /// The user's message and earlier text.
    pub text_past: Hsla,
    /// Primary text on ink.
    pub ink_text: Hsla,
    /// Captions on ink.
    pub ink_muted: Hsla,
    /// Diff text and output on ink.
    pub ink_body: Hsla,
    /// The found word in a search, and nothing that has a state.
    pub vermilion: Hsla,
    /// Running: the live dot, a running step, the checkpoint "now",
    /// selected controls, and diff additions. One hue, one meaning.
    pub live: Hsla,
    /// Waiting on you: the approval card's edge, an ask's marker,
    /// room running low, the default endpoint. Amber.
    pub wait: Hsla,
    /// Failed, or full access: a failed step, a failed command,
    /// diff removals, output errors. Red.
    pub danger: Hsla,
    /// Passed: a check that held, a tag, output that read clean. Green.
    pub pass: Hsla,
    /// At rest: a quiet marker that is neither running nor asking.
    pub rest: Hsla,
    /// The memory seal's fill.
    pub seal: Hsla,
    /// Text on the seal.
    pub seal_text: Hsla,
    /// Links on paper.
    pub link: Hsla,
    /// The solid control: the send button, the primary choice.
    pub solid: Hsla,
    /// Text on the solid control.
    pub solid_text: Hsla,
    /// The quietest words: paths, hints, clocks.
    pub faint: Hsla,
    /// The same on ink.
    pub ink_faint: Hsla,
    /// The prose itself, a shade under the interface's own text.
    pub prose: Hsla,
    /// What you said: its bubble, the bubble's edge, its words.
    pub bubble: Hsla,
    pub bubble_line: Hsla,
    pub bubble_text: Hsla,
    /// A chat's or project's square on the rail, at rest and chosen.
    pub square: Hsla,
    pub square_on: Hsla,
    pub square_line: Hsla,
    /// An outlined button's ground.
    pub button: Hsla,
    /// What is typed or run: fields, and the command in its box.
    pub well: Hsla,
    /// A dialog's ground, and the list of sections beside it.
    pub sheet: Hsla,
    pub sheet_nav: Hsla,
    /// A card in the words that asks something.
    pub card: Hsla,
    /// A card on ink, and one folded to a line.
    pub ink_card: Hsla,
    pub ink_fold: Hsla,
    /// A step's number at rest, on ink.
    pub ink_ring: Hsla,
    /// The folded work side.
    pub strip: Hsla,
    /// A switch that is on.
    pub switch_on: Hsla,
    /// A step's sentence on ink, and the file it names.
    pub ink_label: Hsla,
    pub ink_em: Hsla,
    /// A count in a quiet line.
    pub count: Hsla,
    /// "the work", down the strip.
    pub upright: Hsla,
    /// The edge of a button on ink.
    pub edge: Hsla,
    /// The mode chip in the composer.
    pub chip: Hsla,
    /// A cited file's name on a memory that needs a look.
    pub cite: Hsla,
    /// A picked choice: its ground and its words.
    pub picked: Hsla,
    pub picked_text: Hsla,
    /// The words of an added and a removed line of a diff.
    pub added: Hsla,
    pub removed: Hsla,
}

impl Palette {
    /// The palette for what is drawn on the work side. That stays ink in
    /// both modes, so its hues are Night's: Day's are mixed for paper
    /// and sink into the dark.
    pub fn on_ink(self) -> Self {
        let night = night();
        Self {
            live: night.live,
            wait: night.wait,
            danger: night.danger,
            pass: night.pass,
            rest: night.rest,
            // The face sits on the ink itself, with a pale ring.
            disc: self.ink,
            text: self.ink_text,
            text_muted: self.ink_muted,
            text_past: self.ink_faint,
            faint: self.ink_faint,
            line: self.ink_line,
            button: self.ink_card,
            well: self.ink_raised,
            control: self.edge,
            solid: night.solid,
            solid_text: night.solid_text,
            square_on: self.ink_raised,
            vermilion: night.vermilion,
            added: night.added,
            removed: night.removed,
            count: night.count,
            ..self
        }
    }

    /// The hairline beside the rail: ink's own in Night, where the rail
    /// is darker than the words.
    pub fn rail_line(&self) -> Hsla {
        if self.rail == self.paper {
            self.line
        } else {
            self.ink_line
        }
    }

    /// A button on ink. The kit's own variants follow the mode, and in
    /// Day they are dark on dark there.
    pub fn ink_button(&self, solid: bool, cx: &App) -> ButtonCustomVariant {
        let variant = ButtonCustomVariant::new(cx);
        if solid {
            variant
                .color(self.ink_text)
                .foreground(self.ink)
                .hover(self.ink_text.opacity(0.9))
                .active(self.ink_text.opacity(0.8))
        } else {
            variant
                .foreground(self.ink_text)
                .hover(self.ink_text.opacity(0.1))
                .active(self.ink_text.opacity(0.16))
        }
    }
}

/// The outlined button of the dialogs and cards: quiet words on its own
/// ground. `solid` is the one choice the card leads with.
pub fn quiet_button(button: Button, solid: bool, cx: &App) -> Button {
    quiet_button_in(palette(cx), button, solid, cx)
}

/// The same on the work side.
pub fn ink_quiet_button(button: Button, solid: bool, cx: &App) -> Button {
    quiet_button_in(palette(cx).on_ink(), button, solid, cx)
}

fn quiet_button_in(pal: Palette, button: Button, solid: bool, cx: &App) -> Button {
    let variant = ButtonCustomVariant::new(cx);
    let (variant, ground, edge) = if solid {
        (
            variant
                .color(pal.solid)
                .foreground(pal.solid_text)
                .hover(pal.solid.opacity(0.9))
                .active(pal.solid.opacity(0.8)),
            pal.solid,
            pal.solid,
        )
    } else {
        (
            variant
                .foreground(pal.text_muted)
                .hover(pal.square_on)
                .active(pal.square_on),
            pal.button,
            pal.line,
        )
    };
    button
        .custom(variant)
        // Its label takes the size's own text, 12px here.
        .xsmall()
        .h(gpui_kit::px(28.))
        .px(gpui_kit::px(12.))
        .text_size(gpui_kit::px(11.5))
        .rounded(gpui_kit::px(8.))
        .border_1()
        .border_color(edge)
        // The kit paints a custom color at a fifth.
        .bg(ground)
}

/// A choice between a few words, joined into one control: the chosen
/// one is filled. Each segment is `(id, word, chosen)`.
pub fn segments<V: 'static>(
    choices: impl IntoIterator<Item = (SharedString, &'static str, bool)>,
    on_pick: impl Fn(&mut V, usize, &mut gpui_kit::Context<V>) + Clone + 'static,
    cx: &gpui_kit::Context<V>,
) -> gpui_kit::Div {
    let pal = palette(cx);
    let mut row = gpui_kit::div()
        .flex()
        .flex_shrink_0()
        .rounded(gpui_kit::px(8.))
        .border_1()
        .border_color(pal.line)
        .overflow_hidden();
    for (at, (id, word, chosen)) in choices.into_iter().enumerate() {
        let pick = on_pick.clone();
        row = row.child(
            gpui_kit::div()
                .id(id)
                .test_support()
                .px(gpui_kit::px(11.))
                .py(gpui_kit::px(5.))
                .text_size(gpui_kit::px(11.5))
                .line_height(gpui_kit::relative(1.25))
                .cursor_pointer()
                .when(at > 0, |segment| {
                    segment.border_l_1().border_color(pal.line)
                })
                .text_color(if chosen { pal.text } else { pal.text_muted })
                .when(chosen, |segment| segment.bg(pal.square_on))
                .hover(|segment| segment.text_color(pal.text))
                .on_click(cx.listener(move |view, _, _, cx| pick(view, at, cx)))
                .child(word),
        );
    }
    row
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

pub fn night() -> Palette {
    Palette {
        rail: hex(0x0E0F11),
        paper: hex(0x1A1B1E),
        paper_raised: hex(0x202226),
        ink: hex(0x131417),
        ink_raised: hex(0x0F1012),
        disc: hex(0x141519),
        line: hex(0x26282D),
        ink_line: hex(0x1F2125),
        control: hex(0x2C2F35),
        text: hex(0xE7E5E0),
        text_muted: hex(0x8B8E94),
        text_past: hex(0x8B8E94),
        ink_text: hex(0xE7E5E0),
        ink_muted: hex(0x8B8E94),
        ink_body: hex(0xC9CCD1),
        vermilion: hex(0xE0704F),
        live: hex(0x5B8DD6),
        wait: hex(0xE0A03C),
        danger: hex(0xE5544B),
        pass: hex(0x57A06A),
        rest: hex(0x8B8E94),
        seal: hex(0xB5432A),
        seal_text: hex(0xF6EFE4),
        link: hex(0xA9C4E8),
        solid: hex(0xE7E5E0),
        solid_text: hex(0x14151A),
        faint: hex(0x5F6268),
        ink_faint: hex(0x5F6268),
        prose: hex(0xDEDBD4),
        bubble: hex(0x22242A),
        bubble_line: hex(0x2B2E35),
        bubble_text: hex(0xC9CCD1),
        square: hex(0x141519),
        square_on: hex(0x20222A),
        square_line: hex(0x33363F),
        button: hex(0x17181B),
        well: hex(0x0F1012),
        sheet: hex(0x16171A),
        sheet_nav: hex(0x131417),
        card: hex(0x1C1E22),
        ink_card: hex(0x17181C),
        ink_fold: hex(0x15161A),
        ink_ring: hex(0x33363D),
        strip: hex(0x101113),
        switch_on: hex(0x2F5FA8),
        ink_label: hex(0xD3D1CB),
        ink_em: hex(0xDFE7F4),
        count: hex(0xB7B9BE),
        upright: hex(0xC4C2BB),
        edge: hex(0x26282D),
        chip: gpui_kit::transparent_black(),
        cite: hex(0xB9A06A),
        picked: hex(0x1E2836),
        picked_text: hex(0xCFE0F7),
        added: hex(0xBCD2EF),
        removed: hex(0xEFC3C0),
    }
}

pub fn day() -> Palette {
    Palette {
        rail: hex(0xF3F0E8),
        paper: hex(0xF3F0E8),
        paper_raised: hex(0xFBFAF6),
        ink: hex(0x1C1B19),
        ink_raised: hex(0x23221F),
        disc: hex(0xF3F0E8),
        line: hex(0xE2DDD1),
        ink_line: hex(0x34312C),
        control: hex(0xCFC8B8),
        text: hex(0x1D1C1A),
        text_muted: hex(0x6B675E),
        text_past: hex(0x8A857A),
        ink_text: hex(0xEDE9DF),
        ink_muted: hex(0xA39E92),
        ink_body: hex(0xB9B4A9),
        vermilion: hex(0xB5432A),
        live: hex(0x2F5FA8),
        wait: hex(0xA9741A),
        danger: hex(0xB5432A),
        pass: hex(0x3F7A50),
        rest: hex(0x8A857A),
        seal: hex(0xB5432A),
        seal_text: hex(0xF3F0E8),
        link: hex(0x2F4A6B),
        solid: hex(0x1D1C1A),
        solid_text: hex(0xF3F0E8),
        faint: hex(0x8A857A),
        ink_faint: hex(0x8E887C),
        prose: hex(0x2B2925),
        bubble: hex(0xE8E3D6),
        bubble_line: hex(0xDDD6C6),
        bubble_text: hex(0x4A463F),
        square: hex(0xEAE6DB),
        square_on: hex(0xE2DDCF),
        square_line: hex(0xCFC8B8),
        button: hex(0xFBFAF6),
        well: hex(0xEFEADE),
        sheet: hex(0xFBFAF6),
        sheet_nav: hex(0xF3F0E8),
        card: hex(0xFBFAF6),
        ink_card: hex(0x242320),
        ink_fold: hex(0x201F1D),
        ink_ring: hex(0x3A3833),
        strip: hex(0x1C1B19),
        switch_on: hex(0x2F5FA8),
        ink_label: hex(0xD3D1CB),
        ink_em: hex(0xDFE7F4),
        count: hex(0x3F3C35),
        upright: hex(0xCFCBC1),
        edge: hex(0x3A3833),
        chip: hex(0xEFEADE),
        cite: hex(0xB9A06A),
        picked: hex(0xDFE8F5),
        picked_text: hex(0x1F4378),
        added: hex(0x1F4378),
        removed: hex(0x7E2A1B),
    }
}

/// The palette for the theme's current mode.
pub fn palette(cx: &App) -> Palette {
    if cx.theme().mode.is_dark() {
        night()
    } else {
        day()
    }
}

/// The kit themes, in the kit's own theme-file format, so buttons,
/// inputs, popovers and the settings dialog follow the palette without
/// a per-widget override.
const THEMES: &str = r##"{
  "name": "Gertie",
  "author": "gertie",
  "themes": [
    {
      "name": "Gertie Night",
      "mode": "dark",
      "font.family": "Inter",
      "mono_font.family": "IBM Plex Mono",
      "radius": 8,
      "radius.lg": 14,
      "colors": {
        "background": "#1A1B1E",
        "foreground": "#E7E5E0",
        "border": "#26282D",
        "accent.background": "#20222A",
        "accent.foreground": "#E7E5E0",
        "muted.background": "#202226",
        "muted.foreground": "#8B8E94",
        "secondary.background": "#17181B",
        "secondary.hover.background": "#20222A",
        "secondary.active.background": "#2B2E35",
        "secondary.foreground": "#E7E5E0",
        "primary.background": "#E7E5E0",
        "primary.hover.background": "#F3F1EC",
        "primary.active.background": "#CFCDC8",
        "primary.foreground": "#14151A",
        "popover.background": "#16171A",
        "popover.foreground": "#E7E5E0",
        "input.border": "#2C2F35",
        "ring": "#5B8DD6",
        "caret": "#E7E5E0",
        "selection.background": "#5B8DD644",
        "link": "#A9C4E8",
        "link.hover": "#E7E5E0",
        "link.active": "#E7E5E0",
        "danger.background": "#E5544B",
        "danger.foreground": "#14151A",
        "warning.background": "#E0A03C",
        "warning.foreground": "#14151A",
        "success.background": "#57A06A",
        "success.foreground": "#14151A",
        "info.background": "#5B8DD6",
        "info.foreground": "#14151A",
        "list.background": "#1A1B1E",
        "list.hover.background": "#20222A",
        "list.active.background": "#E7E5E017",
        "list.active.border": "#33363F",
        "list.even.background": "#1C1D21",
        "list.head.background": "#202226",
        "list.highlight.foreground": "#A9C4E8",
        "sidebar.background": "#0E0F11",
        "sidebar.foreground": "#E7E5E0",
        "sidebar.border": "#1F2125",
        "sidebar.accent.background": "#20222A",
        "sidebar.accent.foreground": "#E7E5E0",
        "sidebar.primary.background": "#E7E5E0",
        "sidebar.primary.foreground": "#14151A",
        "switch.background": "#2B2E35",
        "switch.thumb.background": "#DFE7F4",
        "scrollbar.background": "#00000000",
        "scrollbar.thumb.background": "#33363D99",
        "scrollbar.thumb.hover.background": "#5F6268",
        "title_bar.background": "#0E0F11",
        "title_bar.border": "#1F2125",
        "tab_bar.background": "#0E0F11",
        "overlay": "#0607098C",
        "base.blue": "#5B8DD6",
        "base.green": "#57A06A",
        "base.red": "#E5544B",
        "base.yellow": "#E0A03C"
      }
    },
    {
      "name": "Gertie Day",
      "mode": "light",
      "font.family": "Inter",
      "mono_font.family": "IBM Plex Mono",
      "radius": 8,
      "radius.lg": 14,
      "colors": {
        "background": "#F3F0E8",
        "foreground": "#1D1C1A",
        "border": "#E2DDD1",
        "accent.background": "#EAE5DA",
        "accent.foreground": "#1D1C1A",
        "muted.background": "#EAE5DA",
        "muted.foreground": "#6B675E",
        "secondary.background": "#FBFAF6",
        "secondary.hover.background": "#EAE5DA",
        "secondary.active.background": "#E2DDD1",
        "secondary.foreground": "#1D1C1A",
        "primary.background": "#1D1C1A",
        "primary.hover.background": "#33312D",
        "primary.active.background": "#000000",
        "primary.foreground": "#F3F0E8",
        "popover.background": "#FBFAF6",
        "popover.foreground": "#1D1C1A",
        "input.border": "#CFC8B8",
        "ring": "#6B675E",
        "caret": "#1D1C1A",
        "selection.background": "#2F4A6B33",
        "link": "#2F4A6B",
        "link.hover": "#1D1C1A",
        "link.active": "#1D1C1A",
        "danger.background": "#B5432A",
        "danger.foreground": "#F3F0E8",
        "warning.background": "#A9741A",
        "warning.foreground": "#F3F0E8",
        "success.background": "#3F7A50",
        "success.foreground": "#F3F0E8",
        "info.background": "#2F5FA8",
        "info.foreground": "#F3F0E8",
        "list.background": "#F3F0E8",
        "list.hover.background": "#EAE5DA",
        "list.active.background": "#1D1C1A10",
        "list.active.border": "#6B675E",
        "list.even.background": "#EFEBE2",
        "list.head.background": "#EAE5DA",
        "list.highlight.foreground": "#2F4A6B",
        "sidebar.background": "#F3F0E8",
        "sidebar.foreground": "#1D1C1A",
        "sidebar.border": "#E2DDD1",
        "sidebar.accent.background": "#EAE5DA",
        "sidebar.accent.foreground": "#1D1C1A",
        "sidebar.primary.background": "#1D1C1A",
        "sidebar.primary.foreground": "#F3F0E8",
        "switch.background": "#CFC8B8",
        "switch.thumb.background": "#FBFAF6",
        "scrollbar.background": "#00000000",
        "scrollbar.thumb.background": "#A8A09299",
        "scrollbar.thumb.hover.background": "#6B675E",
        "title_bar.background": "#F3F0E8",
        "title_bar.border": "#E2DDD1",
        "tab_bar.background": "#F3F0E8",
        "overlay": "#1D1C1A66",
        "base.blue": "#2F5FA8",
        "base.green": "#3F7A50",
        "base.red": "#B5432A",
        "base.yellow": "#A9741A"
      }
    }
  ]
}"##;

/// The embedded faces, subset to Latin plus the punctuation, arrows and
/// marks the UI draws (`assets/fonts`, OFL, licenses beside them).
fn fonts() -> Vec<std::borrow::Cow<'static, [u8]>> {
    vec![
        include_bytes!("../../assets/fonts/Inter-Regular.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/Inter-Medium.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/Inter-SemiBold.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/ShipporiMincho-Regular.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/ShipporiMincho-SemiBold.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/IBMPlexMono-Regular.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/IBMPlexMono-Medium.ttf")
            .as_slice()
            .into(),
        include_bytes!("../../assets/fonts/GertieMarks-Regular.ttf")
            .as_slice()
            .into(),
    ]
}

/// The step numbers ① to ㊿ (the footnote markers, #99) in their own
/// face, which draws each as a small raised number. The text faces' own
/// ① to ⑨ are taken out of their character maps, so every number comes
/// from here and matches.
pub const MARKS: &str = "Gertie Marks";

/// Text under `element` finds the step numbers in [`MARKS`].
pub fn with_marks<E: gpui_kit::Styled>(mut element: E) -> E {
    element.text_style().font_fallbacks =
        Some(gpui_kit::FontFallbacks::from_fonts(vec![MARKS.to_string()]));
    element
}

/// Loads the faces and installs Night and Day as the kit's themes for
/// their modes, then applies `mode`. Every later `Theme::change` (the
/// settings toggle) reloads these, not the kit's defaults.
pub fn install(mode: ThemeMode, cx: &mut App) {
    // The motion switch (Chat settings): gpui's own reduce-motion
    // flag, which every animation already respects.
    cx.set_reduce_motion(!crate::settings::load_motion());
    if let Err(error) = cx.text_system().add_fonts(fonts()) {
        eprintln!("gertie: could not load the embedded fonts: {error}");
    }
    let registry = ThemeRegistry::global_mut(cx);
    if let Err(error) = registry.load_themes_from_str(THEMES) {
        eprintln!("gertie: could not load the gertie themes: {error}");
    }
    let themes = ThemeRegistry::global(cx).themes().clone();
    let night = themes.get(&SharedString::from("Gertie Night")).cloned();
    let day = themes.get(&SharedString::from("Gertie Day")).cloned();
    // The first change installs the global theme when it isn't yet;
    // the swap below then lands on a theme that exists.
    Theme::change(mode, None, cx);
    let theme = Theme::global_mut(cx);
    if let Some(night) = night {
        theme.dark_theme = Rc::clone(&night);
    }
    if let Some(day) = day {
        theme.light_theme = Rc::clone(&day);
    }
    Theme::change(mode, None, cx);
}

#[cfg(test)]
mod tests {

    /// ① to ㊿ come only from Gertie Marks: it has all fifty, and no
    /// other embedded face maps any of them, so every number is drawn
    /// in one face and none falls to the system.
    #[test]
    fn the_circled_numbers_come_from_one_face() {
        let circled =
            || (1..=50).filter_map(|number| crate::markdown::circled(number).chars().next());
        for bytes in super::fonts() {
            let face = ttf_parser::Face::parse(&bytes, 0).expect("an embedded face");
            let family = face
                .names()
                .into_iter()
                .find(|name| name.name_id == ttf_parser::name_id::FAMILY && name.is_unicode())
                .and_then(|name| name.to_string())
                .unwrap_or_default();
            let mapped: Vec<char> = circled()
                .filter(|c| face.glyph_index(*c).is_some())
                .collect();
            if family == super::MARKS {
                assert_eq!(mapped.len(), 50, "{family} has all fifty");
            } else {
                assert!(mapped.is_empty(), "{family} maps {mapped:?}");
            }
        }
    }
    /// Every hue reads on the ground it is drawn on, in both modes: the
    /// work side is ink even in Day.
    #[test]
    fn every_meaning_reads_on_its_ground() {
        let luminance = |color: gpui_kit::Hsla| {
            let color = color.to_rgb();
            let channel = |value: f32| {
                if value <= 0.03928 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
        };
        let contrast = |a, b| {
            let (a, b): (f32, f32) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for (mode, pal) in [("night", super::night()), ("day", super::day())] {
            let ink = pal.on_ink();
            for (ground, name, color) in [
                (pal.paper, "live", pal.live),
                (pal.paper, "wait", pal.wait),
                (pal.paper, "danger", pal.danger),
                (pal.paper, "pass", pal.pass),
                (pal.ink, "live on ink", ink.live),
                (pal.ink, "wait on ink", ink.wait),
                (pal.ink, "danger on ink", ink.danger),
                (pal.ink, "pass on ink", ink.pass),
            ] {
                let ratio = contrast(color, ground);
                assert!(ratio >= 3., "{mode}: {name} reads at {ratio:.2}");
            }
        }
    }

    #[test]
    fn the_theme_file_parses() {
        let value: serde_json::Value = serde_json::from_str(super::THEMES).unwrap();
        assert_eq!(value["themes"].as_array().unwrap().len(), 2);
    }
}
