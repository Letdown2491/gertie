//! Pictures in the conversation: what each turn shows, the thumbnails
//! under it, and the full-size viewer a click opens.
//!
//! A turn's pictures come from where they already live. Your attached
//! images ride in the stored message as markers; a tool's images are
//! files beside its row (screenshots, a picture `read_file` opened); a
//! `show` call and an SVG the model writes name their file; a reply
//! that links a local image (`![chart](out/chart.png)`) draws it in
//! place of the link. Nothing is copied to show it: a missing file
//! draws as a quiet placeholder.
//!
//! An HTML page shows as a mockup: rendered offline in headless
//! Chromium at desktop and phone width, with "Open live" for the real
//! thing. A `show` call renders it (and the model sees the renders); a
//! new page `write_file` creates renders by itself, in the background,
//! and renders again whenever a page already on screen changes.

use super::*;
use gpui_kit::StyledImage as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The thumbnail's largest box: wide enough to read a screenshot's
/// shape, short enough that a run of them doesn't bury the words.
const THUMB_WIDTH: f32 = 420.;
const THUMB_HEIGHT: f32 = 280.;

/// The chat's decoded pictures. gpui's own cache keeps every picture
/// for the life of the app, keyed by path: a drawing the model edits
/// would keep its first version, and every mockup (8 to 10 MB decoded)
/// would stay in memory. This one belongs to the chat: a picture whose
/// file changed is dropped and decodes again, and switching
/// conversation frees them all.
pub(crate) struct ChatImages {
    loaded: HashMap<gpui_kit::Resource, (gpui_kit::ImageCacheItem, Option<std::time::SystemTime>)>,
}

impl ChatImages {
    pub(crate) fn new(cx: &mut App) -> Entity<Self> {
        let images = cx.new(|_| Self {
            loaded: HashMap::new(),
        });
        cx.observe_release(&images, |images, cx| {
            for (item, _) in std::mem::take(&mut images.loaded).into_values() {
                if let Some(Ok(image)) = item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        images
    }

    /// Drops the pictures whose files changed since they decoded (or
    /// are gone), and returns their paths. A drop waits for the
    /// current update to end, so every window's atlas lets go of it.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        self.loaded.retain(|resource, (item, modified)| {
            let gpui_kit::Resource::Path(path) = resource else {
                return true;
            };
            if file_modified(path) == *modified {
                return true;
            }
            changed.push(path.to_path_buf());
            if let Some(Ok(image)) = item.get() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
            false
        });
        changed
    }

    /// Drops every picture.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        for (item, _) in std::mem::take(&mut self.loaded).into_values() {
            if let Some(Ok(image)) = item.get() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.loaded.len()
    }
}

impl gpui_kit::ImageCache for ChatImages {
    fn load(
        &mut self,
        resource: &gpui_kit::Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<std::sync::Arc<gpui_kit::RenderImage>, gpui_kit::ImageCacheError>> {
        self.loaded
            .entry(resource.clone())
            .or_insert_with(|| {
                let modified = match resource {
                    gpui_kit::Resource::Path(path) => file_modified(path),
                    _ => None,
                };
                (gpui_kit::ImageCacheItem::new(resource, cx), modified)
            })
            .0
            .use_image(window)
    }
}

/// When a file last changed, if it reads.
fn file_modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

/// Whose pictures: a tool call's, or a stored message's.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MediaKey {
    Call(String),
    Message(MessageId),
}

/// The pictures a finished tool call puts in the conversation, and the
/// page they render when they are a mockup's: the images it returned
/// (saved beside its row), the file a `show` call names, an image file
/// `write_file` wrote (an SVG; the raster formats can't be written as
/// text), and a written page's renders still in the cache under
/// `render_key`.
pub(crate) fn tool_media(
    name: &str,
    arguments: &str,
    result: &str,
    saved: &[PathBuf],
    root: &Path,
    render_key: Option<&str>,
) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut media: Vec<PathBuf> = saved.to_vec();
    let mut page = None;
    match name {
        "show" => {
            if let Some(path) = gertie_tools::show::shown_path(result) {
                if gertie_tools::show::is_page(&path) {
                    // The renders came back as the call's images.
                    page = Some(path);
                } else {
                    // The file itself; a drawing's rasterized copy is
                    // the model's, not a second picture.
                    media = vec![path];
                }
            }
        }
        // A picture that is a workspace file draws as that file, not
        // the copy made for the model: a reply that then embeds the
        // file is the same picture, drawn once (the double image after
        // generate_image).
        "generate_image" => {
            if let Some(path) = gertie_tools::imagegen::saved_path(result)
                && !saved.is_empty()
                && path.is_file()
            {
                media = vec![path];
            }
        }
        "read_file" => {
            if let Some(path) = written_path(arguments, root)
                && !saved.is_empty()
                && gertie_tools::images::is_image_path(&path)
                && path.is_file()
            {
                media = vec![path];
            }
        }
        "write_file" | "edit_file" => {
            if let Some(path) = written_path(arguments, root) {
                if gertie_tools::show::is_page(&path) {
                    let renders = render_key
                        .map(gertie_tools::screenshot::mockup_renders)
                        .unwrap_or_default();
                    if !renders.is_empty() {
                        media.extend(renders);
                        page = Some(path);
                    }
                } else if name == "write_file"
                    && gertie_tools::show::is_showable(&path)
                    && path.is_file()
                {
                    media.push(path);
                }
            }
        }
        _ => {}
    }
    media.dedup();
    (media, page)
}

/// What a mockup's caption says about its render (#175).
fn mockup_caption(online: bool) -> &'static str {
    if online {
        "rendered online"
    } else {
        "rendered offline"
    }
}

/// The file a write or edit names, under the workspace.
pub(crate) fn written_path(arguments: &str, root: &Path) -> Option<PathBuf> {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|args| args.get("path")?.as_str().map(|path| root.join(path)))
}

/// Where a written page's renders are kept: by session, row and call,
/// so a reopened conversation finds them. The call's id is part of it
/// because row and session ids come back after a rewind or a delete
/// (the store reuses the highest), and a later write at a reused row
/// must not find an older page's renders.
pub(crate) fn render_key(
    session: Option<SessionId>,
    row: MessageId,
    call_id: &str,
) -> Option<String> {
    // FNV-1a: stable across Rust releases, unlike the std hasher, so a
    // conversation finds its renders after an upgrade.
    let call = call_id
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    session.map(|session| format!("s{}-m{}-c{call:016x}", session.0, row.0))
}

/// The images a stored message carries: its `{{image:…}}` markers.
pub(crate) fn message_media(content: &str) -> Vec<PathBuf> {
    gertie_core::extract_image_markers(content)
        .1
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// A reply's local image links, lifted out: the text without them, and
/// the files they name. Only a link to an image file that exists under
/// the workspace (or at an absolute path) counts; a web address stays a
/// link (the chat fetches nothing on the model's say-so), and so does
/// anything else.
pub(crate) fn reply_images(text: &str, root: &Path) -> (String, Vec<PathBuf>) {
    if !text.contains("![") {
        return (text.to_string(), Vec::new());
    }
    let mut clean = String::with_capacity(text.len());
    let mut images = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("![") {
        clean.push_str(&rest[..start]);
        let tail = &rest[start..];
        let parsed = tail.find("](").and_then(|middle| {
            let alt = &tail[2..middle];
            if alt.contains('\n') {
                return None;
            }
            let target_start = middle + 2;
            let close = tail[target_start..].find(')')?;
            let target = tail[target_start..target_start + close].trim();
            Some((target.to_string(), target_start + close + 1))
        });
        let Some((target, used)) = parsed else {
            clean.push_str("![");
            rest = &tail[2..];
            continue;
        };
        match local_image(&target, root) {
            Some(path) => {
                images.push(path);
                rest = &tail[used..];
            }
            None => {
                clean.push_str(&tail[..used]);
                rest = &tail[used..];
            }
        }
    }
    clean.push_str(rest);
    (clean, images)
}

/// The file a link target names, when it is a local image that exists.
/// A link's spaces may come escaped (`my%20chart.png`).
fn local_image(target: &str, root: &Path) -> Option<PathBuf> {
    let target = target.trim_start_matches('<').trim_end_matches('>');
    // A title after the path (`path "title"`) is not part of it.
    let target = target.split(" \"").next().unwrap_or(target);
    let path = local_path(target, root)?;
    let path = if path.is_file() {
        path
    } else {
        local_path(&gertie_tools::screenshot::percent_decode(target), root)?
    };
    (gertie_tools::show::is_showable(&path) && path.is_file()).then_some(path)
}

/// The local file a link or address names, under `root` when relative;
/// None for a web address.
fn local_path(target: &str, root: &Path) -> Option<PathBuf> {
    if target.contains("://") && !target.starts_with("file://") {
        return None;
    }
    let path = Path::new(target.strip_prefix("file://").unwrap_or(target));
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    })
}

/// What a screenshot pictures: the page it rendered (a workspace file,
/// or the address), so its pictures and a mockup's of the same page
/// count as one subject. None for a window or the screen.
pub(crate) fn screenshot_subject(name: &str, arguments: &str, root: &Path) -> Option<PathBuf> {
    if name != "screenshot" {
        return None;
    }
    let url = serde_json::from_str::<serde_json::Value>(arguments)
        .ok()?
        .get("url")?
        .as_str()?
        .to_string();
    Some(local_path(&url, root).unwrap_or_else(|| PathBuf::from(url)))
}

/// One picture as a turn shows it: the file, and when newer pictures of
/// the same subject came earlier in the reply, the oldest of them and
/// how many.
pub(crate) struct Shown {
    pub path: PathBuf,
    pub earlier: Option<(PathBuf, usize)>,
}

/// The turns of the reply `index` belongs to: from your message to the
/// next one. Your own message is a reply's first turn.
fn reply_span(turns: &[Turn], index: usize) -> std::ops::Range<usize> {
    let is_user = |turn: &Turn| {
        matches!(
            turn,
            Turn::Message {
                role: Role::User,
                ..
            }
        )
    };
    let start = (0..=index.min(turns.len().saturating_sub(1)))
        .rev()
        .find(|at| is_user(&turns[*at]))
        .unwrap_or(0);
    let end = (index + 1..turns.len())
        .find(|at| is_user(&turns[*at]))
        .unwrap_or(turns.len());
    start..end
}

/// [`ChatView::shown_media`] over any rows, open or stored: `of` says what
/// a turn's pictures are, `subject` what each one shows.
pub(crate) fn shown_in(
    turns: &[Turn],
    index: usize,
    of: &dyn Fn(usize) -> Vec<PathBuf>,
    subject: &dyn Fn(&Path) -> PathBuf,
) -> Vec<Shown> {
    let media = of(index);
    if media.is_empty() {
        return Vec::new();
    }
    let span = reply_span(turns, index);
    let later: std::collections::HashSet<PathBuf> = (index + 1..span.end)
        .flat_map(of)
        .map(|image| subject(&image))
        .collect();
    let earlier: Vec<PathBuf> = (span.start..index).flat_map(of).collect();
    media
        .into_iter()
        .filter(|image| !later.contains(&subject(image)))
        .map(|path| {
            let shows = subject(&path);
            let older: Vec<&PathBuf> = earlier
                .iter()
                .filter(|image| **image != path && subject(image) == shows)
                .collect();
            let earlier = older.first().map(|first| ((*first).clone(), older.len()));
            Shown { path, earlier }
        })
        .collect()
}

/// Fits `(width, height)` inside `(max_width, max_height)`, never
/// enlarging: a small icon stays small.
fn fitted(size: (u32, u32), max_width: f32, max_height: f32) -> (f32, f32) {
    let (width, height) = (size.0 as f32, size.1 as f32);
    let scale = (max_width / width).min(max_height / height).min(1.0);
    (width * scale, height * scale)
}

impl ChatView {
    /// The pictures turn `index` shows, in order.
    pub(crate) fn turn_media(&self, index: usize) -> Vec<PathBuf> {
        match self.turns.get(index) {
            Some(Turn::Tool {
                call,
                status: ToolStatus::Done(_),
                ..
            }) => self
                .media
                .get(&MediaKey::Call(call.id.clone()))
                .cloned()
                .unwrap_or_default(),
            Some(Turn::Message {
                role: Role::User,
                db_id: Some(id),
                ..
            }) => self
                .media
                .get(&MediaKey::Message(*id))
                .cloned()
                .unwrap_or_default(),
            Some(Turn::Message {
                role: Role::Assistant,
                text,
                ..
            }) => reply_images(text, &self.workspace_root).1,
            _ => Vec::new(),
        }
    }

    /// What a picture shows: the page it renders or screenshots, else
    /// its own file. Pictures of one subject in one reply are versions
    /// of one thing.
    fn subject_of(&self, image: &Path) -> PathBuf {
        self.media_pages
            .get(image)
            .or_else(|| self.media_subjects.get(image))
            .cloned()
            .unwrap_or_else(|| image.to_path_buf())
    }

    /// The pictures turn `index` draws: each subject once per reply, at
    /// its newest picture, which names the older ones. While the model
    /// iterates on a drawing, the drawing updates in place instead of
    /// stacking up.
    pub(crate) fn shown_media(&self, index: usize) -> Vec<Shown> {
        shown_in(&self.turns, index, &|at| self.turn_media(at), &|image| {
            self.subject_of(image)
        })
    }

    /// Every picture in the loaded conversation, oldest first, each
    /// file once (an SVG written, then linked in the reply, is one
    /// picture): the viewer's arrows walk this.
    fn all_media(&self) -> Vec<PathBuf> {
        let mut seen = std::collections::HashSet::new();
        (0..self.turns.len())
            .flat_map(|index| self.turn_media(index))
            .filter(|path| seen.insert(path.clone()))
            .collect()
    }

    /// Records a finished call's pictures (live, or from a stored row).
    pub(crate) fn note_tool_media(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &str,
        result: &str,
        saved: &[PathBuf],
        render_key: Option<&str>,
    ) {
        let (media, page) = tool_media(
            name,
            arguments,
            result,
            saved,
            &self.workspace_root,
            render_key,
        );
        if let Some(subject) = screenshot_subject(name, arguments, &self.workspace_root) {
            for image in &media {
                self.media_subjects.insert(image.clone(), subject.clone());
            }
        }
        for image in &media {
            if gertie_tools::show::shown_online(result)
                || gertie_tools::screenshot::rendered_online(image)
            {
                self.media_online.insert(image.clone());
            }
        }
        self.note_media(MediaKey::Call(call_id.to_string()), media, page);
    }

    /// After a step that may have changed files (any tool can: a write,
    /// a script that redraws a chart): pictures whose files changed
    /// decode again, at their new size.
    pub(crate) fn refresh_pictures(&mut self, cx: &mut Context<Self>) {
        let changed = self.images.update(cx, |images, cx| images.refresh(cx));
        if changed.is_empty() {
            return;
        }
        let mut sizes = self.media_sizes.borrow_mut();
        for path in changed {
            sizes.remove(&path);
        }
        drop(sizes);
        cx.notify();
    }

    /// Files `media` under `key`, each picture remembering the page it
    /// renders, if any.
    fn note_media(&mut self, key: MediaKey, media: Vec<PathBuf>, page: Option<PathBuf>) {
        if media.is_empty() {
            return;
        }
        if let Some(page) = page {
            for image in &media {
                self.media_pages.insert(image.clone(), page.clone());
            }
        }
        self.media.insert(key, media);
    }

    /// The page a picture renders, when it is a mockup's.
    fn page_of(&self, image: &Path) -> Option<&PathBuf> {
        self.media_pages.get(image)
    }

    /// After a write or edit lands: a page renders as a mockup when the
    /// write created it, or when it is already on screen here and just
    /// changed. Off the UI thread (a browser start takes a moment); the
    /// renders join the call's row when they are ready. A machine with
    /// no Chromium says so once per chat.
    pub(crate) fn render_written_page(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &str,
        result: &str,
        row: Option<MessageId>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(name, "write_file" | "edit_file") {
            return;
        }
        let Some(page) = written_path(arguments, &self.workspace_root) else {
            return;
        };
        if !gertie_tools::show::is_page(&page) || !page.is_file() {
            return;
        }
        let created = name == "write_file" && result.starts_with("created ");
        let on_screen = self.media_pages.values().any(|shown| *shown == page);
        if !created && !on_screen {
            return;
        }
        let key = row
            .and_then(|row| render_key(self.session_id, row, call_id))
            .unwrap_or_else(|| format!("t{}", gertie_tools::unique_stamp()));
        let root = self.workspace_root.clone();
        let call_id = call_id.to_string();
        let rendering = page.clone();
        let reach = self.design.mockups;
        cx.spawn(async move |this, cx| {
            let renders = cx
                .background_executor()
                .spawn(async move {
                    gertie_tools::screenshot::render_mockup(&root, &rendering, &key, reach)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match renders {
                    Ok(renders) => {
                        // The size cache must not keep an older render's
                        // header under the same name.
                        for render in &renders {
                            this.media_sizes.borrow_mut().remove(render);
                            if gertie_tools::screenshot::rendered_online(render) {
                                this.media_online.insert(render.clone());
                            }
                        }
                        this.note_media(MediaKey::Call(call_id), renders, Some(page));
                    }
                    Err(error) if !this.render_warned => {
                        this.render_warned = true;
                        this.push_notice(
                            format!("The mockup didn't render, so it shows as code only: {error}"),
                            cx,
                        );
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Records a stored message's attached pictures.
    pub(crate) fn note_message_media(&mut self, id: MessageId, content: &str) {
        let media = message_media(content);
        if !media.is_empty() {
            self.media.insert(MediaKey::Message(id), media);
        }
    }

    /// Records the pictures of rows read back from the store.
    pub(crate) fn note_rows_media(&mut self, rows: &[gertie_core::Message]) {
        for row in rows {
            match row.role {
                Role::Tool => {
                    let saved: Vec<PathBuf> = row.images.iter().map(PathBuf::from).collect();
                    let key = render_key(
                        self.session_id,
                        row.id,
                        row.tool_call_id.as_deref().unwrap_or_default(),
                    );
                    self.note_tool_media(
                        row.tool_call_id.as_deref().unwrap_or_default(),
                        row.tool_name.as_deref().unwrap_or_default(),
                        row.tool_arguments.as_deref().unwrap_or_default(),
                        &row.content,
                        &saved,
                        key.as_deref(),
                    );
                }
                Role::User => self.note_message_media(row.id, &row.content),
                _ => {}
            }
        }
    }

    /// A picture's pixel size, read once from its header.
    pub(super) fn media_size(&self, path: &Path) -> Option<(u32, u32)> {
        *self
            .media_sizes
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| gertie_tools::show::image_size(path))
    }

    /// One picture, sized to fit `max`: its real shape when its header
    /// reads, a fixed height otherwise (an SVG), and a quiet name when
    /// the file is gone.
    fn picture(&self, path: &Path, max_width: f32, max_height: f32, cx: &App) -> gpui_kit::Img {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let muted = cx.theme().muted_foreground;
        let image = gpui_kit::img(path.to_path_buf())
            .image_cache(&self.images)
            .with_fallback(move || {
                div()
                    .p_3()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child(format!("{name} (not found)"))
                    .into_any_element()
            });
        match self.media_size(path) {
            Some(size) => {
                let (width, height) = fitted(size, max_width, max_height);
                image.w(px(width)).h(px(height))
            }
            None => image
                .h(px(max_height.min(THUMB_HEIGHT)))
                .max_w(px(max_width)),
        }
    }

    /// The thumbnails under a turn: each opens the viewer.
    pub(crate) fn render_media_strip(
        &self,
        index: usize,
        shown: &[Shown],
        align_end: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = crate::ink::palette(cx);
        let media: Vec<PathBuf> = shown.iter().map(|shown| shown.path.clone()).collect();
        let media = media.as_slice();
        let earlier_links = shown.iter().enumerate().filter_map(|(at, shown)| {
            let (first, count) = shown.earlier.clone()?;
            Some(
                Button::new(SharedString::from(format!("media-earlier-{index}-{at}")))
                    .label(if count == 1 {
                        "+1 earlier".to_string()
                    } else {
                        format!("+{count} earlier")
                    })
                    .xsmall()
                    .ghost()
                    .tooltip("The earlier versions, in the viewer")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_viewer(first.clone(), window, cx);
                    })),
            )
        });
        let earlier_links: Vec<_> = earlier_links.collect();
        // A mockup's renders end with the page's name and the way to
        // the live page, once per page.
        let mut pages: Vec<PathBuf> = Vec::new();
        for path in media {
            if let Some(page) = self.page_of(path)
                && !pages.contains(page)
            {
                pages.push(page.clone());
            }
        }
        let muted = cx.theme().muted_foreground;
        let live_links = pages.into_iter().enumerate().map(|(at, page)| {
            let how =
                mockup_caption(media.iter().any(|path| {
                    self.page_of(path) == Some(&page) && self.media_online.contains(path)
                }));
            let name = page
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            h_flex()
                .gap_2()
                .items_center()
                .text_size(px(12.))
                .text_color(muted)
                .child(format!("{name}, {how}"))
                .child(
                    Button::new(SharedString::from(format!("media-live-{index}-{at}")))
                        .label("Open live")
                        .xsmall()
                        .ghost()
                        .tooltip("Open the page in your browser")
                        .on_click(move |_, _, cx| cx.open_with_system(&page)),
                )
        });
        h_flex()
            .w_full()
            .flex_wrap()
            .gap_2()
            .pt_2()
            .pb_1()
            .when(align_end, |row| row.justify_end())
            .children(media.iter().enumerate().map(|(at, path)| {
                let open = path.clone();
                div()
                    .id(SharedString::from(format!("media-{index}-{at}")))
                    .test_support()
                    .cursor_pointer()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .border_1()
                    .border_color(pal.bubble_line)
                    .child(self.picture(path, THUMB_WIDTH, THUMB_HEIGHT, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_viewer(open.clone(), window, cx);
                    }))
            }))
            .children(earlier_links)
            .children(live_links)
            .into_any_element()
    }

    /// Opens the full-size viewer on `path`, taking the keys.
    pub(crate) fn open_viewer(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer = Some(path);
        window.focus(&self.viewer_focus, cx);
        cx.notify();
    }

    /// Closes the viewer and gives the composer its keys back.
    pub(crate) fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.viewer = None;
        window.focus(&self.input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    /// The next (or previous) picture in the conversation, wrapping.
    fn step_viewer(&mut self, back: bool, cx: &mut Context<Self>) {
        let all = self.all_media();
        let Some(current) = &self.viewer else {
            return;
        };
        if all.is_empty() {
            return;
        }
        let at = all.iter().position(|path| path == current).unwrap_or(0);
        let next = if back {
            (at + all.len() - 1) % all.len()
        } else {
            (at + 1) % all.len()
        };
        self.viewer = Some(all[next].clone());
        cx.notify();
    }

    /// Which picture the viewer shows, for tests.
    pub fn decoded_pictures_for_test(&self, cx: &App) -> usize {
        self.images.read(cx).len()
    }

    pub fn refresh_pictures_for_test(&mut self, cx: &mut Context<Self>) {
        self.refresh_pictures(cx);
    }

    pub fn reload_for_test(&mut self, cx: &mut Context<Self>) {
        self.reload_session(cx);
    }

    pub fn viewer_for_test(&self) -> Option<PathBuf> {
        self.viewer.clone()
    }

    /// The newest thumbnail's element id, for tests that click it.
    pub fn last_thumbnail_for_test(&self) -> Option<String> {
        (0..self.turns.len())
            .rev()
            .find(|index| !self.shown_media(*index).is_empty())
            .map(|index| format!("media-{index}-{}", self.shown_media(index).len() - 1))
    }

    /// What the conversation draws: each thumbnail's file and how many
    /// earlier versions it names, for tests.
    pub fn thumbnails_for_test(&self) -> Vec<(PathBuf, usize)> {
        (0..self.turns.len())
            .flat_map(|index| self.shown_media(index))
            .map(|shown| (shown.path, shown.earlier.map_or(0, |(_, count)| count)))
            .collect()
    }

    /// The page a picture renders, for tests.
    pub fn page_of_for_test(&self, image: &Path) -> Option<PathBuf> {
        self.page_of(image).cloned()
    }

    /// Every picture the conversation shows, for tests.
    pub fn media_for_test(&self) -> Vec<PathBuf> {
        self.all_media()
    }

    /// The viewer over the window: the picture as large as fits, its
    /// name and place in the conversation, the arrows, and the way out.
    pub(crate) fn render_viewer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let path = self.viewer.clone()?;
        let all = self.all_media();
        let at = all.iter().position(|shown| *shown == path);
        let viewport = window.viewport_size();
        let max_width = (f32::from(viewport.width) - 96.).max(120.);
        let max_height = (f32::from(viewport.height) - 140.).max(120.);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let place = match at {
            Some(at) if all.len() > 1 => format!("{} of {}", at + 1, all.len()),
            _ => String::new(),
        };
        let theme = cx.theme().clone();
        let open = path.clone();
        let page = self.page_of(&path).cloned();
        let picture = self.picture(&path, max_width, max_height, cx);
        // A picture with no header size (an SVG) fills the height.
        let picture = if self.media_size(&path).is_none() {
            picture.h(px(max_height))
        } else {
            picture
        };
        Some(
            div()
                .id("media-viewer")
                .test_support()
                .absolute()
                .inset_0()
                .occlude()
                .bg(gpui_kit::black().opacity(0.82))
                .track_focus(&self.viewer_focus)
                .on_key_down(
                    cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                        match event.keystroke.key.as_str() {
                            "escape" => this.close_viewer(window, cx),
                            "left" => this.step_viewer(true, cx),
                            "right" => this.step_viewer(false, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_viewer(window, cx)),
                )
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .child(
                            div()
                                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .child(picture),
                        )
                        .child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .text_size(px(12.))
                                .text_color(gpui_kit::white().opacity(0.85))
                                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                })
                                .when(all.len() > 1, |row| {
                                    row.child(
                                        Button::new("media-prev")
                                            .label("‹")
                                            .xsmall()
                                            .ghost()
                                            .tooltip("Previous picture (←)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.step_viewer(true, cx)
                                            })),
                                    )
                                })
                                .child(name)
                                .when(!place.is_empty(), |row| {
                                    row.child(div().text_color(theme.muted_foreground).child(place))
                                })
                                .when(all.len() > 1, |row| {
                                    row.child(
                                        Button::new("media-next")
                                            .label("›")
                                            .xsmall()
                                            .ghost()
                                            .tooltip("Next picture (→)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.step_viewer(false, cx)
                                            })),
                                    )
                                })
                                .children(page.map(|page| {
                                    Button::new("media-open-live")
                                        .label("Open live")
                                        .xsmall()
                                        .ghost()
                                        .tooltip("Open the page in your browser")
                                        .on_click(move |_, _, cx| cx.open_with_system(&page))
                                }))
                                .child(
                                    Button::new("media-open")
                                        .label("Open")
                                        .xsmall()
                                        .ghost()
                                        .tooltip("Open in your image viewer")
                                        .on_click(move |_, _, cx| cx.open_with_system(&open)),
                                )
                                .child(
                                    Button::new("media-close")
                                        .label("Close")
                                        .xsmall()
                                        .ghost()
                                        .tooltip("Close (Esc)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_viewer(window, cx)
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_lifts_out_its_local_images_and_keeps_the_rest() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("out")).unwrap();
        std::fs::write(root.path().join("out/chart.png"), b"png").unwrap();
        let text = "Here it is:\n\n![chart](out/chart.png)\n\nand ![web](https://example.com/a.png) \
                    and ![gone](missing.png).";
        let (clean, images) = reply_images(text, root.path());
        assert_eq!(images, [root.path().join("out/chart.png")]);
        assert!(!clean.contains("chart.png"));
        assert!(clean.contains("![web](https://example.com/a.png)"));
        assert!(clean.contains("![gone](missing.png)"));
        // A link's escaped spaces, and a file:// address.
        std::fs::write(root.path().join("out/my chart.png"), b"png").unwrap();
        let file_url = format!("file://{}", root.path().join("out/chart.png").display());
        let text = format!("![a](out/my%20chart.png) ![b]({file_url})");
        let (clean, images) = reply_images(&text, root.path());
        assert_eq!(
            images,
            [
                root.path().join("out/my chart.png"),
                root.path().join("out/chart.png")
            ]
        );
        assert_eq!(clean.trim(), "");
    }

    /// A generated picture and a picture read_file opened draw as the
    /// workspace file, so the reply's embed of it is the same path and
    /// draws once. Without a file (a failed call, a deleted one), the
    /// call's own copy stays.
    #[test]
    fn a_workspace_picture_draws_as_its_file_so_an_embed_is_the_same_picture() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".gertie/images")).unwrap();
        let drawn = root.path().join(".gertie/images/image-1.png");
        std::fs::write(&drawn, b"png").unwrap();
        let copy = PathBuf::from("/data/tool-9.png");
        let media = |name: &str, arguments: &str, result: &str| {
            tool_media(
                name,
                arguments,
                result,
                std::slice::from_ref(&copy),
                root.path(),
                None,
            )
            .0
        };
        let (_, embedded) = reply_images(
            "Here it is:\n\n![a cypherpunk](.gertie/images/image-1.png)",
            root.path(),
        );

        let generated = format!(
            "Generated an image (1024x1024).\n{}{}\nThe model drew: a goat",
            gertie_tools::imagegen::SAVED,
            drawn.display()
        );
        assert_eq!(media("generate_image", "{}", &generated), embedded);

        let read = media(
            "read_file",
            r#"{"path": ".gertie/images/image-1.png"}"#,
            "image",
        );
        assert_eq!(read, embedded);

        // No file to draw: the call's copy is all there is.
        let gone = generated.replace("image-1.png", "image-2.png");
        assert_eq!(media("generate_image", "{}", &gone), vec![copy.clone()]);
        assert_eq!(
            media("read_file", r#"{"path": "notes.md"}"#, "text"),
            vec![copy.clone()]
        );
    }

    #[test]
    fn a_tool_shows_its_images_a_show_call_and_a_written_svg() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("logo.svg"), "<svg/>").unwrap();
        std::fs::write(root.path().join("notes.md"), "hi").unwrap();
        let media = |name: &str, arguments: &str, result: &str, saved: &[PathBuf]| {
            tool_media(name, arguments, result, saved, root.path(), None)
        };
        let shot = PathBuf::from("/data/tool-1.png");
        assert_eq!(
            media("screenshot", "{}", "ok", std::slice::from_ref(&shot)),
            (vec![shot], None)
        );
        let logo = root.path().join("logo.svg");
        let shown = format!("{}{}", gertie_tools::show::SHOWN, logo.display());
        assert_eq!(media("show", "{}", &shown, &[]), (vec![logo.clone()], None));
        assert_eq!(
            media(
                "write_file",
                r#"{"path": "logo.svg"}"#,
                "created logo.svg",
                &[]
            ),
            (vec![logo], None)
        );
        assert!(
            media("write_file", r#"{"path": "notes.md"}"#, "ok", &[])
                .0
                .is_empty()
        );
        assert!(media("show", "{}", "error: nope", &[]).0.is_empty());
        // A shown page: its renders are the call's images, each
        // remembering the page.
        let page = root.path().join("mock.html");
        let renders = [
            PathBuf::from("/data/tool-2.png"),
            PathBuf::from("/data/tool-3.png"),
        ];
        let shown = format!(
            "{}{}\nRendered offline...",
            gertie_tools::show::SHOWN,
            page.display()
        );
        assert_eq!(
            media("show", "{}", &shown, &renders),
            (renders.to_vec(), Some(page))
        );
    }

    #[test]
    fn a_screenshot_pictures_its_page() {
        let root = Path::new("/work");
        let subject = |arguments: &str| screenshot_subject("screenshot", arguments, root);
        assert_eq!(
            subject(r#"{"url": "mock.html"}"#),
            Some(root.join("mock.html"))
        );
        assert_eq!(
            subject(r#"{"url": "file:///work/mock.html"}"#),
            Some(root.join("mock.html"))
        );
        assert_eq!(
            subject(r#"{"url": "http://localhost:3000"}"#),
            Some(PathBuf::from("http://localhost:3000"))
        );
        assert_eq!(subject(r#"{"window": "firefox"}"#), None);
        assert_eq!(
            screenshot_subject("read_file", r#"{"url": "x"}"#, root),
            None
        );
    }

    #[test]
    fn a_render_key_tells_a_reused_row_apart() {
        let session = Some(SessionId(72));
        let key = |call: &str| render_key(session, MessageId(14593), call);
        assert_eq!(
            key("call_a"),
            key("call_a"),
            "the same call finds its renders"
        );
        assert_ne!(
            key("call_a"),
            key("call_b"),
            "a reused row id with a new call does not"
        );
        assert_eq!(render_key(None, MessageId(1), "call_a"), None);
        // Fixed across releases: renders cached today are found later.
        assert_eq!(key("call_a").unwrap(), "s72-m14593-c970654995ec03239");
    }

    #[test]
    fn a_thumbnail_fits_its_box_and_never_grows() {
        assert_eq!(fitted((1920, 1080), 420., 280.), (420., 236.25));
        assert_eq!(fitted((32, 32), 420., 280.), (32., 32.));
        assert_eq!(fitted((400, 1200), 420., 280.), (280. / 3., 280.));
    }
}
