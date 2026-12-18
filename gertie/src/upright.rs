//! Words reading downwards, for the folded work side. The toolkit does
//! not turn text, so a word is drawn from its face's own outlines, each
//! letter a quarter turned, as a small picture.

use gpui_kit::{Hsla, Image, ImageFormat};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

/// A turned word and the room it takes.
#[derive(Clone)]
pub struct Upright {
    pub image: Arc<Image>,
    pub width: f32,
    pub height: f32,
}

/// Which embedded face the word is set in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Face {
    Serif,
    Sans,
}

impl Face {
    fn bytes(self) -> &'static [u8] {
        match self {
            Face::Serif => include_bytes!("../../assets/fonts/ShipporiMincho-Regular.ttf"),
            Face::Sans => include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
        }
    }
}

type Key = (String, Face, u32, u32, u32);

/// The words drawn so far. The strip says only a handful of different
/// things, but a long session counts up, so it starts over when full.
static DRAWN: LazyLock<Mutex<HashMap<Key, Upright>>> = LazyLock::new(Default::default);
const KEPT: usize = 64;

/// `text` turned to read downwards, `spacing` pixels between letters.
/// None when the face can't be read, which an embedded one always can.
pub fn upright(text: &str, face: Face, size: f32, spacing: f32, color: Hsla) -> Option<Upright> {
    let rgb = color.to_rgb();
    let channel = |value: f32| (value * 255.).round() as u32;
    let rgb = channel(rgb.r) << 16 | channel(rgb.g) << 8 | channel(rgb.b);
    let key = (
        text.to_string(),
        face,
        size.to_bits(),
        spacing.to_bits(),
        rgb,
    );
    let mut drawn = DRAWN.lock().ok()?;
    if let Some(word) = drawn.get(&key) {
        return Some(word.clone());
    }
    let word = draw(text, face, size, spacing, rgb)?;
    if drawn.len() >= KEPT {
        drawn.clear();
    }
    drawn.insert(key, word.clone());
    Some(word)
}

fn draw(text: &str, face: Face, size: f32, spacing: f32, rgb: u32) -> Option<Upright> {
    let face = ttf_parser::Face::parse(face.bytes(), 0).ok()?;
    let scale = size / f32::from(face.units_per_em());
    let (top, bottom) = (f32::from(face.ascender()), f32::from(face.descender()));
    let mut pen = Pen {
        path: String::new(),
        scale,
        base: -bottom * scale,
        down: 0.,
    };
    for c in text.chars() {
        let Some(glyph) = face.glyph_index(c) else {
            continue;
        };
        face.outline_glyph(glyph, &mut pen);
        pen.down += f32::from(face.glyph_hor_advance(glyph).unwrap_or(0)) * scale + spacing;
    }
    let width = ((top - bottom) * scale).ceil();
    let height = (pen.down - spacing).max(1.).ceil();
    let path = pen.path;
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" \
         viewBox=\"0 0 {width} {height}\"><path fill=\"#{rgb:06x}\" d=\"{path}\"/></svg>"
    );
    Some(Upright {
        image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
        width,
        height,
    })
}

/// Writes a glyph's outline as a path, a quarter turned clockwise: the
/// line runs down the page, the letters' tops point right.
struct Pen {
    path: String,
    scale: f32,
    /// Where the baseline sits across the page.
    base: f32,
    /// How far down the line the next letter starts.
    down: f32,
}

impl Pen {
    fn add(&mut self, command: char, points: &[(f32, f32)]) {
        use std::fmt::Write as _;
        self.path.push(command);
        for (x, y) in points {
            let _ = write!(
                self.path,
                "{:.2} {:.2} ",
                self.base + y * self.scale,
                self.down + x * self.scale
            );
        }
    }
}

impl ttf_parser::OutlineBuilder for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.add('M', &[(x, y)]);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.add('L', &[(x, y)]);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.add('Q', &[(x1, y1), (x, y)]);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.add('C', &[(x1, y1), (x2, y2), (x, y)]);
    }
    fn close(&mut self) {
        self.path.push('Z');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_as_tall_as_it_would_be_long() {
        let short = upright("2 files", Face::Sans, 11., 0.6, gpui_kit::white()).expect("drawn");
        let long =
            upright("4 steps · 2 files", Face::Sans, 11., 0.6, gpui_kit::white()).expect("drawn");
        assert!(short.height > short.width, "it reads downwards");
        assert!(long.height > short.height * 1.8);
        let again = upright("2 files", Face::Sans, 11., 0.6, gpui_kit::white()).expect("drawn");
        assert!(Arc::ptr_eq(&short.image, &again.image), "drawn once");
    }
}
