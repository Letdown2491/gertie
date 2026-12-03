//! Selectable transcript text: the window's text selection (the kit's,
//! mounted by `Root`, copied by Ctrl+C) reaches only text that registers
//! with it. Plain runs use the kit's `SelectableText`; a paragraph that
//! ends in clickable footnote markers is an `InteractiveText`, which the
//! kit can't make selectable, so [`SelectableInteractive`] registers it
//! the way `SelectableText` registers itself.

use gpui_kit::base::{TextSelectionHandle, TextSelectionRegistration, TextSelectionRun};
use gpui_kit::{
    AnyElement, App, Bounds, Corners, Edges, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, InteractiveText, IntoElement, LayoutId, PaintQuad, Pixels,
    Point, SharedString, StyledText, TextLayout, Window,
};
use std::ops::Range;

/// A message's text runs, numbered in reading order. Each run needs an
/// element id of its own within its row (two runs sharing one would
/// share one selection), and a place in the whole transcript's order:
/// copy sorts the selected runs by that order alone, so two rows each
/// counting from zero would interleave in the clipboard.
pub struct Runs {
    row: u64,
    next: std::cell::Cell<u64>,
}

/// Runs per row the order leaves room for; past it the runs share the
/// last place (a message that long copies in paint order, no worse).
const RUNS_PER_ROW: u64 = 1 << 20;

impl Runs {
    /// The runs of the row at `row` in the transcript.
    pub fn new(row: u64) -> Self {
        Self {
            row,
            next: std::cell::Cell::new(0),
        }
    }

    /// The next run's element id (unique within the row) and its place
    /// in the transcript's order.
    pub fn next(&self) -> (ElementId, u64) {
        let run = self.next.get();
        self.next.set(run + 1);
        let order = self
            .row
            .saturating_mul(RUNS_PER_ROW)
            .saturating_add(run.min(RUNS_PER_ROW - 1));
        (ElementId::from(("run", run as usize)), order)
    }
}

/// A run of text the selection reaches, styled by `highlights`.
pub fn text(
    clean: String,
    highlights: Vec<(Range<usize>, gpui_kit::HighlightStyle)>,
    runs: &Runs,
) -> AnyElement {
    let (id, order) = runs.next();
    gpui_kit::base::SelectableText::new(id, clean)
        .document_order(order)
        .highlights(highlights)
        .into_any_element()
}

/// An `InteractiveText` (clickable ranges, tooltips) whose text also
/// joins the window's selection. Clicks still land: a press and release
/// in place selects nothing, so the marker's click goes through.
pub struct SelectableInteractive {
    text: SharedString,
    layout: TextLayout,
    order: u64,
    inner: InteractiveText,
}

impl SelectableInteractive {
    /// `styled` is the text `wrap` makes interactive; its layout is
    /// shared, so the selection reads what the inner element laid out.
    pub fn new(
        text: SharedString,
        styled: StyledText,
        order: u64,
        wrap: impl FnOnce(StyledText) -> InteractiveText,
    ) -> Self {
        let layout = styled.layout().clone();
        Self {
            text,
            layout,
            order,
            inner: wrap(styled),
        }
    }
}

/// The ranges a run last painted selected.
type Painted = std::rc::Rc<std::cell::RefCell<Vec<Option<Range<usize>>>>>;

/// What the element keeps between frames: its selection handle, and
/// the ranges it last painted, so a change under a live selection (the
/// text moving beneath it) repaints once rather than never.
struct Retained {
    handle: TextSelectionHandle,
    painted: Painted,
    // A drag changes the selection without a frame of its own.
    _refresh: gpui_kit::Subscription,
}

impl Element for SelectableInteractive {
    type RequestLayoutState = (TextSelectionHandle, Painted);
    type PrepaintState = (Hitbox, Hitbox);

    fn id(&self) -> Option<ElementId> {
        self.inner.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let state = window.with_element_state(
            global_id.expect("InteractiveText always has an id"),
            |retained: Option<Retained>, window| {
                let retained = retained.unwrap_or_else(|| {
                    let handle = TextSelectionHandle::new(self.text.to_string(), cx);
                    let refresh = handle.refresh_window_on_change(window, cx);
                    Retained {
                        handle,
                        painted: Default::default(),
                        _refresh: refresh,
                    }
                });
                (
                    (retained.handle.clone(), retained.painted.clone()),
                    retained,
                )
            },
        );
        let (layout_id, ()) = self
            .inner
            .request_layout(global_id, inspector_id, window, cx);
        (layout_id, state)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (handle, _): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // The selection's hitbox goes in first, under the inner one, so
        // the markers' hover and click see their own on top.
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
            .with_document_order(self.order)
            .with_text_bounds(vec![bounds])
            .with_rendered_element(handle, window, cx);
        handle.register(registration, window, cx);
        let inner = self
            .inner
            .prepaint(global_id, inspector_id, bounds, &mut (), window, cx);
        (hitbox, inner)
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (handle, painted): &mut Self::RequestLayoutState,
        (_, inner): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let projection = handle.update_runs(
            &[
                TextSelectionRun::new(self.text.clone(), self.layout.clone(), bounds)
                    .with_document_order(self.order),
            ],
            cx,
        );
        let ranges = projection.ranges().to_vec();
        if *painted.borrow() != ranges {
            *painted.borrow_mut() = ranges.clone();
            window.refresh();
        }
        let color = gpui_kit::base::Theme::global(cx).tokens.colors.selection;
        for range in ranges.into_iter().flatten() {
            paint_selection(&self.layout, range, color, window);
        }
        self.inner
            .paint(global_id, inspector_id, bounds, &mut (), inner, window, cx);
    }
}

/// The selection's background behind `range`, line by line, as the
/// kit's `SelectableText` paints it.
fn paint_selection(
    layout: &TextLayout,
    range: Range<usize>,
    color: gpui_kit::Hsla,
    window: &mut Window,
) {
    let (Some(start), Some(end)) = (
        layout.position_for_index(range.start),
        layout.position_for_index(range.end),
    ) else {
        return;
    };
    let bounds = layout.bounds();
    let line = layout.line_height();
    let mut quads = Vec::new();
    if start.y == end.y {
        quads.push(Bounds::from_corners(start, Point::new(end.x, end.y + line)));
    } else {
        quads.push(Bounds::from_corners(
            start,
            Point::new(bounds.right(), start.y + line),
        ));
        if end.y > start.y + line {
            quads.push(Bounds::from_corners(
                Point::new(bounds.left(), start.y + line),
                Point::new(bounds.right(), end.y),
            ));
        }
        quads.push(Bounds::from_corners(
            Point::new(bounds.left(), end.y),
            Point::new(end.x, end.y + line),
        ));
    }
    for quad in quads {
        window.paint_quad(PaintQuad {
            bounds: quad,
            background: color.into(),
            corner_radii: Corners::default(),
            border_widths: Edges::default(),
            border_color: gpui_kit::transparent_black(),
            border_style: gpui_kit::BorderStyle::default(),
        });
    }
}
