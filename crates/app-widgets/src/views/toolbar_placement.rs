use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::*;

pub type HoverChange = Rc<dyn Fn(bool, &mut App)>;
pub type TimelineBounds = Rc<Cell<Option<Bounds<Pixels>>>>;

pub const TOOLBAR_HEIGHT: f32 = 36.;
const TOOLBAR_GAP: f32 = 4.;
const SLOT_HEIGHT: f32 = TOOLBAR_HEIGHT + 2. * TOOLBAR_GAP;

pub fn toolbar_slot(id: ElementId, hover: HoverChange, bar: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .py(px(TOOLBAR_GAP))
        .block_mouse_except_scroll()
        .on_hover(move |hovered, _, cx| hover(*hovered, cx))
        .child(bar)
}

pub fn record_bounds(timeline: &TimelineBounds, top_inset: Pixels) -> impl IntoElement {
    let timeline = timeline.clone();
    canvas(
        move |bounds, _, _| timeline.set(Some(bounds)),
        |_, _, _, _| {},
    )
    .absolute()
    .top(top_inset)
    .left_0()
    .right_0()
    .bottom_0()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToolbarSide {
    Above,
    Below,
    ViewportTop,
}

pub fn toolbar_side(anchor: Bounds<Pixels>, viewport: Bounds<Pixels>) -> ToolbarSide {
    let above_top = anchor.top() - px(SLOT_HEIGHT - TOOLBAR_GAP);
    let below_bottom = anchor.bottom() + px(SLOT_HEIGHT - TOOLBAR_GAP);
    if above_top >= viewport.top() {
        ToolbarSide::Above
    } else if below_bottom <= viewport.bottom() {
        ToolbarSide::Below
    } else {
        ToolbarSide::ViewportTop
    }
}

fn toolbar_offset(anchor: Bounds<Pixels>, viewport: Option<Bounds<Pixels>>) -> Pixels {
    let Some(viewport) = viewport else {
        return px(0.);
    };
    match toolbar_side(anchor, viewport) {
        ToolbarSide::Above => px(0.),
        ToolbarSide::Below => anchor.size.height + px(SLOT_HEIGHT),
        ToolbarSide::ViewportTop => viewport.top() - anchor.top() + px(SLOT_HEIGHT),
    }
}

#[derive(Clone, Copy)]
pub enum ToolbarEdge {
    AnchorRight(f32),
    ViewportRight(f32),
}

fn toolbar_horizontal_offset(
    anchor: Bounds<Pixels>,
    bar_width: Pixels,
    viewport: Option<Bounds<Pixels>>,
    edge: ToolbarEdge,
) -> Pixels {
    let right = match edge {
        ToolbarEdge::AnchorRight(inset) => anchor.right() - px(inset),
        ToolbarEdge::ViewportRight(inset) => viewport.unwrap_or(anchor).right() - px(inset),
    };
    let default_left = right - bar_width;
    let clamped_left = match viewport {
        Some(viewport) => default_left
            .max(viewport.left())
            .min((viewport.right() - bar_width).max(viewport.left())),
        None => default_left,
    };
    clamped_left - anchor.left()
}

pub fn placed_toolbar(
    toolbar: impl IntoElement,
    timeline: TimelineBounds,
    edge: ToolbarEdge,
) -> impl IntoElement {
    PlacedToolbar {
        timeline,
        edge,
        bar: div()
            .flex_none()
            .top(px(-SLOT_HEIGHT))
            .child(deferred(toolbar).with_priority(1))
            .into_any_element(),
    }
}

struct PlacedToolbar {
    timeline: TimelineBounds,
    edge: ToolbarEdge,
    bar: AnyElement,
}

impl Element for PlacedToolbar {
    type RequestLayoutState = LayoutId;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let bar_layout = self.bar.request_layout(window, cx);
        let mut style = Style::default();
        style.position = Position::Absolute;
        style.inset = Edges::all(px(0.).into());
        // A block parent stretches the measured wrapper to the bubble's width.
        style.display = Display::Flex;
        style.flex_direction = FlexDirection::Column;
        style.align_items = Some(AlignItems::FlexStart);
        (window.request_layout(style, [bar_layout], cx), bar_layout)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        bar_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let bar_width = window.layout_bounds(*bar_layout).size.width;
        let viewport = self.timeline.get();
        let dx = toolbar_horizontal_offset(bounds, bar_width, viewport, self.edge);
        let dy = toolbar_offset(bounds, viewport);
        window.with_element_offset(point(dx, dy), |window| self.bar.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.bar.paint(window, cx);
    }
}

impl IntoElement for PlacedToolbar {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SLOT_HEIGHT, TOOLBAR_GAP, ToolbarEdge, ToolbarSide, toolbar_horizontal_offset,
        toolbar_offset, toolbar_side,
    };
    use gpui_kit::{Bounds, point, px, size};

    fn span(top: f32, bottom: f32) -> Bounds<gpui_kit::Pixels> {
        Bounds::new(point(px(0.), px(top)), size(px(400.), px(bottom - top)))
    }

    const VIEWPORT: (f32, f32) = (100., 600.);
    const BAR_ROOM: f32 = SLOT_HEIGHT - TOOLBAR_GAP;

    #[test]
    fn stays_above_with_room_below_the_viewport_top() {
        let viewport = span(VIEWPORT.0, VIEWPORT.1);
        let message = span(VIEWPORT.0 + BAR_ROOM, 300.);
        assert_eq!(toolbar_side(message, viewport), ToolbarSide::Above);
        assert_eq!(toolbar_offset(message, Some(viewport)), px(0.));
    }

    #[test]
    fn flips_below_when_the_bar_would_cross_the_viewport_top() {
        let viewport = span(VIEWPORT.0, VIEWPORT.1);
        let message = span(VIEWPORT.0 + BAR_ROOM - 1., 300.);
        assert_eq!(toolbar_side(message, viewport), ToolbarSide::Below);
        assert_eq!(
            toolbar_offset(message, Some(viewport)),
            message.size.height + px(SLOT_HEIGHT)
        );
    }

    #[test]
    fn sticks_to_the_viewport_top_when_neither_side_fits() {
        let viewport = span(VIEWPORT.0, VIEWPORT.1);
        let message = span(VIEWPORT.0 - 50., VIEWPORT.1 - BAR_ROOM + 1.);
        assert_eq!(toolbar_side(message, viewport), ToolbarSide::ViewportTop);
        let bar_top = message.top() - px(SLOT_HEIGHT) + toolbar_offset(message, Some(viewport));
        assert_eq!(bar_top, viewport.top());
    }

    #[test]
    fn stays_above_without_measured_viewport() {
        assert_eq!(toolbar_offset(span(0., 100.), None), px(0.));
    }

    #[test]
    fn clamps_left_when_narrow_left_bubble_would_overflow_timeline() {
        let viewport = Bounds::new(point(px(300.), px(100.)), size(px(800.), px(500.)));
        let narrow_left_bubble = Bounds::new(point(px(356.), px(200.)), size(px(64.), px(36.)));
        let bar_width = px(260.);
        let edge = ToolbarEdge::AnchorRight(0.);
        let dx = toolbar_horizontal_offset(narrow_left_bubble, bar_width, Some(viewport), edge);
        assert_eq!(narrow_left_bubble.left() + dx, viewport.left());

        let wide_left_bubble = Bounds::new(point(px(356.), px(200.)), size(px(500.), px(36.)));
        let dx_wide = toolbar_horizontal_offset(wide_left_bubble, bar_width, Some(viewport), edge);
        assert_eq!(
            wide_left_bubble.left() + dx_wide + bar_width,
            wide_left_bubble.right()
        );
    }

    #[test]
    fn aligns_toolbar_to_viewport_right_unless_it_would_overflow_left() {
        let message = Bounds::new(point(px(120.), px(200.)), size(px(64.), px(36.)));
        let bar_width = px(260.);
        let inset = 20.;
        let edge = ToolbarEdge::ViewportRight(inset);
        for (width, expected_left) in [(800., 620.), (320., 140.), (256., 100.)] {
            let viewport = Bounds::new(point(px(100.), px(100.)), size(px(width), px(500.)));
            let dx = toolbar_horizontal_offset(message, bar_width, Some(viewport), edge);
            assert_eq!(message.left() + dx, px(expected_left));
        }
        let dx = toolbar_horizontal_offset(message, bar_width, None, edge);
        assert_eq!(message.left() + dx + bar_width, message.right() - px(inset));
    }
}
