//! A QR code drawn as divs (dark modules on a white quiet-zone card),
//! shared by Nostr pairing and Remote access pairing (#65).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, IntoElement, TestSupportExt as _, div, px};

const MODULE: f32 = 4.;
const QUIET: usize = 3;

pub(crate) fn qr_code_element(link: &str, element_id: &str) -> AnyElement {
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
        .id(element_id.to_string())
        .test_support()
        .p(px(MODULE * QUIET as f32))
        .bg(gpui_kit::white())
        .rounded(px(6.))
        .child(v_flex().children(rows))
        .into_any_element()
}
