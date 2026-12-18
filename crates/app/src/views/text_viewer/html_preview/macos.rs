//! macOS `WKWebView` host for the HTML preview inside `TextViewer`.

use block2::DynBlock;
use gpui_kit::{Bounds, Pixels, Size, Window};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{AnyThread, class, define_class, msg_send};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSURL};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::native_frame;

#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

const WK_NAVIGATION_TYPE_LINK_ACTIVATED: isize = 0;
const WK_NAVIGATION_ACTION_POLICY_CANCEL: isize = 0;
const WK_NAVIGATION_ACTION_POLICY_ALLOW: isize = 1;
const NS_ALERT_FIRST_BUTTON_RETURN: isize = 1000;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "RustyTeamsHtmlViewDelegate"]
    struct HtmlViewDelegate;

    impl HtmlViewDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(
            &self,
            _web_view: &AnyObject,
            navigation_action: &AnyObject,
            decision_handler: &DynBlock<dyn Fn(isize)>,
        ) {
            let nav_type: isize = unsafe { msg_send![navigation_action, navigationType] };
            let policy = if nav_type == WK_NAVIGATION_TYPE_LINK_ACTIVATED
                && open_external_if_http(navigation_action)
            {
                WK_NAVIGATION_ACTION_POLICY_CANCEL
            } else {
                WK_NAVIGATION_ACTION_POLICY_ALLOW
            };
            decision_handler.call((policy,));
        }

        #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(
            &self,
            _web_view: &AnyObject,
            _configuration: &AnyObject,
            navigation_action: &AnyObject,
            _window_features: &AnyObject,
        ) -> *mut AnyObject {
            open_external_if_http(navigation_action);
            std::ptr::null_mut()
        }

        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_alert(
            &self,
            _web_view: &AnyObject,
            message: &NSString,
            _frame: &AnyObject,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            unsafe {
                let alert: Retained<AnyObject> = msg_send![class!(NSAlert), new];
                let _: () = msg_send![&*alert, setMessageText: message];
                let _: isize = msg_send![&*alert, runModal];
            }
            completion_handler.call(());
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_confirm(
            &self,
            _web_view: &AnyObject,
            message: &NSString,
            _frame: &AnyObject,
            completion_handler: &DynBlock<dyn Fn(Bool)>,
        ) {
            let confirmed = unsafe {
                let alert: Retained<AnyObject> = msg_send![class!(NSAlert), new];
                let _: () = msg_send![&*alert, setMessageText: message];
                let ok = NSString::from_str("OK");
                let cancel = NSString::from_str("Cancel");
                let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*ok];
                let _: *mut AnyObject = msg_send![&*alert, addButtonWithTitle: &*cancel];
                let response: isize = msg_send![&*alert, runModal];
                response == NS_ALERT_FIRST_BUTTON_RETURN
            };
            completion_handler.call((Bool::new(confirmed),));
        }
    }
);

impl HtmlViewDelegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// Opens `http://` or `https://` URLs in the user's default browser; returns `true` if handled.
fn open_external_if_http(navigation_action: &AnyObject) -> bool {
    unsafe {
        let request: *mut AnyObject = msg_send![navigation_action, request];
        if request.is_null() {
            return false;
        }
        let url: *mut NSURL = msg_send![request, URL];
        if url.is_null() {
            return false;
        }
        let scheme: Option<Retained<NSString>> = msg_send![url, scheme];
        let Some(scheme) = scheme else {
            return false;
        };
        let scheme_str = scheme.to_string();
        if !scheme_str.eq_ignore_ascii_case("http") && !scheme_str.eq_ignore_ascii_case("https") {
            return false;
        }
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if !workspace.is_null() {
            let _: Bool = msg_send![workspace, openURL: url];
        }
        true
    }
}

fn ns_view_ptr(window: &Window) -> Option<*mut AnyObject> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    Some(handle.ns_view.as_ptr().cast())
}

fn view_frame(
    parent: *mut AnyObject,
    bounds: Bounds<Pixels>,
    viewport: Size<Pixels>,
) -> (NSRect, f64) {
    let (parent_size, flipped) = unsafe {
        let parent_bounds: NSRect = msg_send![parent, bounds];
        let flipped: Bool = msg_send![parent, isFlipped];
        (
            (parent_bounds.size.width, parent_bounds.size.height),
            flipped.as_bool(),
        )
    };
    let (x, y, width, height) = native_frame(bounds, viewport, parent_size, flipped);
    let vp_w = f64::from(f32::from(viewport.width));
    let zoom = if vp_w > 0. { parent_size.0 / vp_w } else { 1. };
    (
        NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
        zoom,
    )
}

/// Restores AppKit's `firstResponder` to the host GPUI view when the web view is
/// hidden or removed. Clicking inside `WKWebView` moves `firstResponder` into
/// WebKit; once the subview is hidden or detached, AppKit resets `firstResponder`
/// to the `NSWindow` instead of the GPUI view, leaving the app unable to receive
/// keyboard input.
unsafe fn restore_first_responder(ns_window: *mut AnyObject, host_view: *mut AnyObject) {
    if ns_window.is_null() || host_view.is_null() {
        return;
    }
    let current: *mut AnyObject = unsafe { msg_send![ns_window, firstResponder] };
    if current != host_view {
        let _: Bool = unsafe { msg_send![ns_window, makeFirstResponder: host_view] };
    }
}

pub(super) struct NativeHtmlView {
    parent: *mut AnyObject,
    webview: Retained<AnyObject>,
    _delegate: Retained<HtmlViewDelegate>,
    last_frame: Option<NSRect>,
    last_zoom: f64,
    visible: bool,
    closed: bool,
}

impl NativeHtmlView {
    pub(super) fn open(window: &Window, html: &str, bounds: Bounds<Pixels>) -> Option<Self> {
        let parent = ns_view_ptr(window)?;
        let (frame, zoom) = view_frame(parent, bounds, window.viewport_size());
        let delegate = HtmlViewDelegate::new();
        let webview: Retained<AnyObject> = unsafe {
            let config: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
            let store: *mut AnyObject =
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
            if !store.is_null() {
                let _: () = msg_send![&*config, setWebsiteDataStore: store];
            }
            let webpage_prefs: *mut AnyObject = msg_send![&*config, defaultWebpagePreferences];
            if !webpage_prefs.is_null() {
                let _: () = msg_send![webpage_prefs, setAllowsContentJavaScript: Bool::YES];
            }
            let prefs: *mut AnyObject = msg_send![&*config, preferences];
            if !prefs.is_null() {
                let _: () = msg_send![prefs, setJavaScriptCanOpenWindowsAutomatically: Bool::NO];
            }

            let alloc: *mut AnyObject = msg_send![class!(WKWebView), alloc];
            let webview_ptr: *mut AnyObject =
                msg_send![alloc, initWithFrame: frame, configuration: &*config];
            let webview = Retained::from_raw(webview_ptr)?;
            let _: () = msg_send![&*webview, setAutoresizingMask: 0usize];
            let _: () = msg_send![&*webview, setPageZoom: zoom];
            let delegate_ptr: *const AnyObject = Retained::as_ptr(&delegate).cast();
            let _: () = msg_send![&*webview, setNavigationDelegate: delegate_ptr];
            let _: () = msg_send![&*webview, setUIDelegate: delegate_ptr];

            // Attach to the parent NSView before loading HTML so WebKit picks up the
            // window's Retina backingScaleFactor from the very first layout/paint.
            let _: () = msg_send![parent, addSubview: &*webview];
            let ns_window: *mut AnyObject = msg_send![parent, window];
            if !ns_window.is_null() {
                let backing_scale: f64 = msg_send![ns_window, backingScaleFactor];
                let layer: *mut AnyObject = msg_send![&*webview, layer];
                if !layer.is_null() && backing_scale > 0. {
                    let _: () = msg_send![layer, setContentsScale: backing_scale];
                }
            }

            let html_ns = NSString::from_str(html);
            let nil_url: *const NSURL = std::ptr::null();
            let _: *mut AnyObject =
                msg_send![&*webview, loadHTMLString: &*html_ns, baseURL: nil_url];
            webview
        };
        Some(NativeHtmlView {
            parent,
            webview,
            _delegate: delegate,
            last_frame: Some(frame),
            last_zoom: zoom,
            visible: true,
            closed: false,
        })
    }

    pub(super) fn place(&mut self, bounds: Bounds<Pixels>, viewport: Size<Pixels>, visible: bool) {
        if self.closed {
            return;
        }
        let (frame, zoom) = view_frame(self.parent, bounds, viewport);
        if self.last_frame != Some(frame) {
            unsafe {
                let _: () = msg_send![&*self.webview, setFrame: frame];
            }
            self.last_frame = Some(frame);
        }
        if (self.last_zoom - zoom).abs() > 1e-4 {
            unsafe {
                let _: () = msg_send![&*self.webview, setPageZoom: zoom];
            }
            self.last_zoom = zoom;
        }
        self.set_visible(visible);
    }

    pub(super) fn set_visible(&mut self, visible: bool) {
        if self.closed || self.visible == visible {
            return;
        }
        self.visible = visible;
        unsafe {
            let ns_window: *mut AnyObject = msg_send![&*self.webview, window];
            let superview: *mut AnyObject = msg_send![&*self.webview, superview];
            let _: () = msg_send![&*self.webview, setHidden: Bool::new(!visible)];
            if !visible {
                restore_first_responder(ns_window, superview);
            }
        }
    }

    pub(super) fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        unsafe {
            let ns_window: *mut AnyObject = msg_send![&*self.webview, window];
            let superview: *mut AnyObject = msg_send![&*self.webview, superview];
            let nil: *const AnyObject = std::ptr::null();
            let nil_url: *const NSURL = std::ptr::null();
            let empty = NSString::from_str("");
            let _: () = msg_send![&*self.webview, stopLoading];
            let _: () = msg_send![&*self.webview, setNavigationDelegate: nil];
            let _: () = msg_send![&*self.webview, setUIDelegate: nil];
            let _: *mut AnyObject =
                msg_send![&*self.webview, loadHTMLString: &*empty, baseURL: nil_url];
            let _: () = msg_send![&*self.webview, removeFromSuperview];
            restore_first_responder(ns_window, superview);
        }
    }
}

impl Drop for NativeHtmlView {
    fn drop(&mut self) {
        self.close();
    }
}
