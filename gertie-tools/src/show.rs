//! `show`: puts a picture in front of the user, in the conversation.
//! The model made a chart, a diagram or a mockup and wants it seen:
//! the call names the file, the chat draws it inline. The picture is
//! not sent back to the model (it made the file; `read_file` hands it a
//! picture when it needs to look).

use crate::{blocking, parse, resolve};
use gertie_core::{Tool, ToolResult};
use serde::Deserialize;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

/// What the chat can draw: the raster formats and SVG.
pub fn is_showable(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg"
            )
        })
}

/// A picture's size in pixels from its header, without decoding it:
/// what the chat sizes a thumbnail by before the picture loads. None
/// for an SVG (it has no pixels) or a file that doesn't read.
pub fn image_size(path: &Path) -> Option<(u32, u32)> {
    image::image_dimensions(path)
        .ok()
        .filter(|(width, height)| *width > 0 && *height > 0)
}

/// An HTML page: shown as a mockup, rendered at desktop and phone
/// width.
pub fn is_page(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension.to_ascii_lowercase().as_str(), "html" | "htm"))
}

/// The result's first words: the chat reads the path after them, to
/// the end of the line.
pub const SHOWN: &str = "Shown to the user: ";

/// The shown path a `show` result names, when the call succeeded.
pub fn shown_path(result: &str) -> Option<PathBuf> {
    let line = result.strip_prefix(SHOWN)?.lines().next()?.trim();
    (!line.is_empty()).then(|| PathBuf::from(line))
}

pub struct Show {
    root: PathBuf,
}

impl Show {
    pub fn new(root: &Path) -> Self {
        Self { root: root.into() }
    }
}

#[derive(Deserialize)]
struct ShowArgs {
    path: String,
}

impl Tool for Show {
    fn alongside(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "show"
    }

    fn description(&self) -> String {
        "Show the user a picture or a page in the conversation, and see it \
         yourself: an image (png, jpg, gif, webp, svg) such as a drawing, chart \
         or diagram you made, or an HTML mockup, which renders at desktop and \
         phone width (offline: it fetches nothing). An SVG or a page comes back \
         to you as a picture, so you can check your work with this tool alone: \
         don't make a wrapper page or take screenshots to look at an SVG. When \
         the user asked for a picture, the picture is the answer: end your reply \
         with it inline, as a markdown image of the file \
         (`![a goat holding a bitcoin](goat.svg)`), which the chat draws in \
         place, rather than only naming files."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "workspace-relative path of the image or HTML page"}
            },
            "required": ["path"]
        })
    }

    fn run<'a>(
        &'a self,
        arguments: &'a str,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let root = self.root.clone();
        let arguments = arguments.to_string();
        blocking(move || {
            let args: ShowArgs = parse(&arguments, "show")?;
            let path = resolve(&root, &args.path)?;
            if !is_showable(&path) && !is_page(&path) {
                return Err(format!(
                    "{}: not something the chat can show (png, jpg, gif, webp, svg, html)",
                    args.path
                ));
            }
            let meta =
                std::fs::metadata(&path).map_err(|error| format!("{}: {error}", args.path))?;
            if !meta.is_file() {
                return Err(format!("{}: not a regular file", args.path));
            }
            Ok(format!("{SHOWN}{}", path.display()))
        })
    }

    /// A page renders as a mockup, and the model gets the renders to
    /// check its work; a picture is only named (the model made it).
    fn run_with_images<'a>(
        &'a self,
        call: &'a gertie_core::ToolCall,
        progress: &'a gertie_core::WorkerProgress,
        turn_token: Option<gertie_core::TurnToken>,
    ) -> Pin<Box<dyn Future<Output = (ToolResult, Vec<String>)> + Send + 'a>> {
        let target = serde_json::from_str::<ShowArgs>(&call.arguments)
            .ok()
            .and_then(|args| resolve(&self.root, &args.path).ok())
            .filter(|path| path.is_file());
        if let Some(svg) = target.clone().filter(|path| is_svg(path)) {
            return Box::pin(async move {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _ = sender.send(svg_for_model(&svg));
                });
                match receiver.await {
                    Ok(Ok((text, image))) => (Ok(text), vec![image]),
                    // A drawing that won't rasterize is still shown;
                    // the model hears why it can't see it.
                    Ok(Err(error)) => (
                        self.run_with_call(call, progress, turn_token)
                            .await
                            .map(|text| format!("{text}\n({error})")),
                        Vec::new(),
                    ),
                    Err(_) => (Err("tool thread panicked".into()), Vec::new()),
                }
            });
        }
        let page = target.filter(|path| is_page(path));
        let Some(page) = page else {
            return Box::pin(async move {
                (
                    self.run_with_call(call, progress, turn_token).await,
                    Vec::new(),
                )
            });
        };
        let root = self.root.clone();
        let key = format!(
            "show-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        );
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = sender.send(render_page(&root, &page, &key));
            });
            match receiver.await {
                Ok(Ok((text, images))) => (Ok(text), images),
                Ok(Err(error)) => (Err(error), Vec::new()),
                Err(_) => (Err("tool thread panicked".into()), Vec::new()),
            }
        })
    }
}

fn is_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

/// The long edge an SVG renders at for the model: enough to judge a
/// drawing, small enough to cost little.
const SVG_EDGE: f32 = 1024.;

/// An SVG drawn to pixels: the PNG bytes, its long edge at
/// [`SVG_EDGE`], on white (a transparent drawing on the model's dark or
/// light default would read as nothing).
pub fn rasterize_svg(path: &Path) -> Result<Vec<u8>, String> {
    use resvg::{tiny_skia, usvg};
    let label = path.display();
    let data = std::fs::read(path).map_err(|error| format!("{label}: {error}"))?;
    let mut options = usvg::Options {
        resources_dir: path.parent().map(Path::to_path_buf),
        ..usvg::Options::default()
    };
    options.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_data(&data, &options)
        .map_err(|error| format!("{label}: not a drawing that renders ({error})"))?;
    let size = tree.size();
    let scale = SVG_EDGE / size.width().max(size.height());
    let width = (size.width() * scale).round().max(1.) as u32;
    let height = (size.height() * scale).round().max(1.) as u32;
    let mut pixmap =
        tiny_skia::Pixmap::new(width, height).ok_or(format!("{label}: too large to render"))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    pixmap
        .encode_png()
        .map_err(|error| format!("{label}: {error}"))
}

/// A shown SVG as the model sees it: the result's text and the picture.
fn svg_for_model(path: &Path) -> Result<(String, String), String> {
    let png = rasterize_svg(path)?;
    let fitted = crate::images::fit(&png)?;
    Ok((
        format!(
            "{SHOWN}{}\nThe drawing follows as a picture ({}), so you can check it.",
            path.display(),
            fitted.describe()
        ),
        fitted.data_url,
    ))
}

/// A page's renders, as the result's text and the pictures the model
/// sees.
fn render_page(root: &Path, page: &Path, key: &str) -> Result<(String, Vec<String>), String> {
    let renders = crate::screenshot::render_mockup(root, page, key)
        .map_err(|error| format!("show: {error}"))?;
    let mut images = Vec::new();
    for render in &renders {
        let bytes = std::fs::read(render).map_err(|error| format!("show: {error}"))?;
        images.push(crate::images::fit(&bytes)?.data_url);
    }
    Ok((
        format!(
            "{SHOWN}{}\nRendered offline at desktop (1280px) and phone (390px) width; the \
             pictures follow, desktop first.",
            page.display()
        ),
        images,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, arguments: &str) -> ToolResult {
        gertie_core::testing::block_on(Show::new(root).run(arguments))
    }

    #[test]
    fn show_names_an_image_and_refuses_the_rest() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("chart.svg"), "<svg/>").unwrap();
        std::fs::write(root.path().join("notes.txt"), "hi").unwrap();
        let shown = run(root.path(), r#"{"path": "chart.svg"}"#).unwrap();
        assert_eq!(
            shown,
            format!("{SHOWN}{}", root.path().join("chart.svg").display())
        );
        assert_eq!(shown_path(&shown), Some(root.path().join("chart.svg")));
        assert_eq!(shown_path("error: no"), None);
        // The model sees a drawing: rendered on white, long edge 1024.
        std::fs::write(
            root.path().join("dot.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><circle cx="5" cy="5" r="4" fill="red"/></svg>"#,
        )
        .unwrap();
        let png = rasterize_svg(&root.path().join("dot.svg")).unwrap();
        let picture = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (1024, 512));
        assert_eq!(picture.get_pixel(256, 256).0, [255, 0, 0]);
        assert_eq!(picture.get_pixel(900, 256).0, [255, 255, 255]);
        let call = gertie_core::ToolCall {
            id: "c".into(),
            name: "show".into(),
            arguments: r#"{"path": "dot.svg"}"#.into(),
        };
        let (text, images) =
            gertie_core::testing::block_on(Show::new(root.path()).run_with_images(
                &call,
                &gertie_core::WorkerProgress::default(),
                None,
            ));
        assert_eq!(
            shown_path(&text.unwrap()),
            Some(root.path().join("dot.svg"))
        );
        assert_eq!(images.len(), 1);
        assert_eq!(shown_path(&shown), Some(root.path().join("chart.svg")));
        assert!(run(root.path(), r#"{"path": "notes.txt"}"#).is_err());
        assert!(run(root.path(), r#"{"path": "missing.png"}"#).is_err());
        assert!(run(root.path(), r#"{"path": "../outside.png"}"#).is_err());
    }
}
