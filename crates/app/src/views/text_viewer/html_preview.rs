//! The rendered view of an HTML file in the text viewer, backed by a native web view
//! so HTML, CSS, and JavaScript run normally inside the preview area.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::*;

#[cfg(target_os = "macos")]
mod macos;

/// Computes the native child-view rect `(x, y, width, height)` in AppKit points from
/// GPUI's top-left-origin `bounds`, accounting for window zoom (`parent_size / viewport_size`).
pub(super) fn native_frame(
    bounds: Bounds<Pixels>,
    viewport_size: Size<Pixels>,
    parent_size: (f64, f64),
    parent_is_flipped: bool,
) -> (f64, f64, f64, f64) {
    let vp_w = f64::from(f32::from(viewport_size.width));
    let vp_h = f64::from(f32::from(viewport_size.height));
    let scale_x = if vp_w > 0. { parent_size.0 / vp_w } else { 1. };
    let scale_y = if vp_h > 0. { parent_size.1 / vp_h } else { 1. };

    let x = (f64::from(f32::from(bounds.origin.x)) * scale_x)
        .max(0.)
        .round();
    let top = (f64::from(f32::from(bounds.origin.y)) * scale_y)
        .max(0.)
        .round();
    let width = (f64::from(f32::from(bounds.size.width)) * scale_x)
        .max(0.)
        .round();
    let height = (f64::from(f32::from(bounds.size.height)) * scale_y)
        .max(0.)
        .round();
    let y = if parent_is_flipped {
        top
    } else {
        (parent_size.1 - top - height).max(0.).round()
    };
    (x, y, width, height)
}

#[cfg(target_os = "macos")]
type PlatformView = macos::NativeHtmlView;

#[cfg(not(target_os = "macos"))]
struct PlatformView;

#[cfg(not(target_os = "macos"))]
impl PlatformView {
    fn open(_window: &Window, _html: &str, _bounds: Bounds<Pixels>) -> Option<Self> {
        None
    }

    fn place(&mut self, _bounds: Bounds<Pixels>, _viewport: Size<Pixels>, _visible: bool) {}

    fn set_visible(&mut self, _visible: bool) {}

    fn close(&mut self) {}
}

struct Host {
    html: Option<String>,
    view: Option<PlatformView>,
    visible: bool,
}

impl Host {
    fn new() -> Self {
        Host {
            html: None,
            view: None,
            visible: false,
        }
    }

    fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if let Some(view) = &mut self.view {
            view.set_visible(visible);
        }
    }

    fn place(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        if !self.visible {
            if let Some(view) = &mut self.view {
                view.set_visible(false);
            }
            return;
        }
        let non_empty = bounds.size.width > px(0.) && bounds.size.height > px(0.);
        let viewport = window.viewport_size();
        if let Some(view) = &mut self.view {
            view.place(bounds, viewport, non_empty);
            return;
        }
        if !non_empty {
            return;
        }
        let Some(html) = self.html.as_deref() else {
            return;
        };
        if let Some(view) = PlatformView::open(window, html, bounds) {
            self.view = Some(view);
        }
    }

    fn close(&mut self) {
        if let Some(mut view) = self.view.take() {
            view.close();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.close();
    }
}

/// The viewer's HTML preview state: whether it applies, whether it is currently shown,
/// and the native web view rendering the document.
pub(super) struct HtmlPreview {
    pub(super) enabled: bool,
    pub(super) showing: bool,
    host: Rc<RefCell<Host>>,
}

impl HtmlPreview {
    pub(super) fn supported() -> bool {
        cfg!(target_os = "macos")
    }

    pub(super) fn new() -> Self {
        HtmlPreview {
            enabled: false,
            showing: false,
            host: Rc::new(RefCell::new(Host::new())),
        }
    }

    /// Loads `html` once the file is downloaded and shows the rendered preview.
    pub(super) fn set_html(&mut self, html: String) {
        let mut host = self.host.borrow_mut();
        host.close();
        host.html = Some(html);
        host.visible = self.showing;
    }

    pub(super) fn set_showing(&mut self, showing: bool) {
        self.showing = showing;
        self.host.borrow_mut().set_visible(showing);
    }

    /// Detaches and destroys the native web view when the dialog closes.
    pub(super) fn close(&mut self) {
        self.host.borrow_mut().close();
    }

    /// The placeholder surface onto which the native web view is positioned every frame.
    pub(super) fn body(&self) -> AnyElement {
        let host = self.host.clone();
        div()
            .relative()
            .size_full()
            .bg(rgb(0xFFFFFF))
            .child(
                canvas(
                    move |bounds, window, _| {
                        host.borrow_mut().place(bounds, window);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }
}

impl Drop for HtmlPreview {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{point, px, size, Bounds};

    use super::native_frame;

    #[test]
    fn native_frame_handles_flipped_and_unflipped_parent_views() {
        let bounds = Bounds::new(point(px(40.), px(60.)), size(px(800.), px(500.)));
        let viewport = size(px(1000.), px(700.));
        assert_eq!(
            native_frame(bounds, viewport, (1000., 700.), true),
            (40., 60., 800., 500.)
        );
        assert_eq!(
            native_frame(bounds, viewport, (1000., 700.), false),
            (40., 140., 800., 500.)
        );
    }

    #[test]
    fn native_frame_scales_with_window_zoom() {
        // 125% zoom: parent view is 1250x875 points while GPUI viewport is 1000x700.
        let bounds = Bounds::new(point(px(40.), px(60.)), size(px(800.), px(500.)));
        let viewport = size(px(1000.), px(700.));
        assert_eq!(
            native_frame(bounds, viewport, (1250., 875.), false),
            (50., 175., 1000., 625.)
        );
    }

    #[test]
    fn native_frame_clamps_negative_coordinates_and_sizes() {
        let bounds = Bounds::new(point(px(-10.), px(650.)), size(px(-5.), px(100.)));
        let viewport = size(px(1000.), px(700.));
        assert_eq!(
            native_frame(bounds, viewport, (1000., 700.), false),
            (0., 0., 0., 100.)
        );
    }
}
