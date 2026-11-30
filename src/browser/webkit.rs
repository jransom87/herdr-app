//! The WKWebView engine (`browser-webkit`): the system's web view as each
//! browser block's page. Nothing is shipped: WebKit is part of macOS, and
//! Apple patches it with the OS.
//!
//! Each page is a `WKWebView` in its block's container view (view.rs).
//! Pages use WebKit's default data store: cookies and storage persist per bundle id.
//!
//! Everything here runs on the main thread, including WebKit's callbacks.
//! WebKit can call back (KVO) from inside a call into it, so no `STATE`
//! borrow is held across one.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{
    NSError, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration as _, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLRequest,
};
use objc2_web_kit::{
    WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse,
    WKNavigationResponsePolicy, WKNavigationType, WKUIDelegate, WKWebView, WKWebViewConfiguration,
    WKWebsiteDataStore, WKWindowFeatures,
};

use super::emulate::Viewport;
use super::native::Event;
use super::registry::{BLANK, Page};
use super::rules;

/// The view properties a page's header follows.
const OBSERVED: [&str; 5] = ["title", "URL", "loading", "canGoBack", "canGoForward"];

/// What `browser.devtools` tells the person: WebKit's inspector is Safari's.
pub const DEVTOOLS_NOTE: Option<&str> = Some(
    "This page can be inspected now. In Safari, turn on Settings > Advanced > \"Show features for web developers\", then open Develop > this Mac > Herdr's page.",
);

/// One open page.
struct Wk {
    generation: u64,
    web: Retained<WKWebView>,
    /// WebKit's delegates are weak; keep the delegate and KVO observer alive.
    delegate: Retained<Delegate>,
    page: Page,
    /// The viewport size in CSS pixels; None: the page fills its block.
    size: Option<(f64, f64)>,
}

#[derive(Default)]
struct State {
    started: bool,
    /// The app is quitting: nothing opens any more.
    down: bool,
    pages: HashMap<String, Wk>,
    next_generation: u64,
    fg: Option<gpui::ForegroundExecutor>,
    bg: Option<gpui::BackgroundExecutor>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static EVENTS: RefCell<Option<async_channel::Sender<Event>>> = const { RefCell::new(None) };
}

pub fn set_events(tx: async_channel::Sender<Event>) {
    EVENTS.with_borrow_mut(|e| *e = Some(tx));
}

fn send(event: Event) {
    EVENTS.with_borrow(|e| {
        if let Some(tx) = e {
            let _ = tx.try_send(event);
        }
    });
}

pub fn clicked_herdr() {
    send(Event::ClickedHerdr);
}

pub fn covers_changed() {
    send(Event::Covers);
}

/// A mouse press landed in `id`'s page (view.rs): AppKit makes the view first
/// responder as the press goes through, which WebKit doesn't report, so the
/// press is the person's choice of the page.
pub fn pressed(id: &str) {
    if STATE.with_borrow(|s| s.pages.contains_key(id)) {
        send(Event::Focused(id.to_owned()));
    }
}

/// Herdr's view made the page first responder already; WebKit needs nothing more.
pub fn set_focus(_id: &str) {}

fn web(id: &str) -> Option<Retained<WKWebView>> {
    STATE.with_borrow(|s| s.pages.get(id).map(|p| p.web.clone()))
}

fn need(id: &str) -> Result<Retained<WKWebView>, String> {
    web(id).ok_or_else(|| format!("browser {id} is still opening"))
}

/// The view of `id`'s page, if it is open and still `generation`.
fn current(id: &str, generation: u64) -> Option<Retained<WKWebView>> {
    STATE.with_borrow(|s| s.pages.get(id).filter(|p| p.generation == generation).map(|p| p.web.clone()))
}

pub fn page_view(id: &str) -> Option<NonNull<NSView>> {
    web(id).map(|w| NonNull::from(&**w).cast())
}

fn mtm() -> Result<MainThreadMarker, String> {
    MainThreadMarker::new().ok_or_else(|| "not on the main thread".to_owned())
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn request(url: &str) -> Option<Retained<NSURLRequest>> {
    NSURL::URLWithString(&ns(url)).map(|u| NSURLRequest::requestWithURL(&u))
}

/// Installs the quit hook once. WebKit itself needs no start.
pub fn start(cx: &mut gpui::App) -> anyhow::Result<()> {
    let ready = STATE.with_borrow(|s| (s.down, s.started));
    match ready {
        (true, _) => anyhow::bail!("the app is quitting"),
        (false, true) => return Ok(()),
        _ => {}
    }
    let fg = cx.foreground_executor().clone();
    let bg = cx.background_executor().clone();
    cx.on_app_quit(|_| {
        shutdown();
        async {}
    })
    .detach();
    STATE.with_borrow_mut(|s| {
        s.started = true;
        s.fg = Some(fg);
        s.bg = Some(bg);
    });
    tracing::info!("browser: WebKit engine ready (the system's WKWebView)");
    Ok(())
}

/// Quit: every page closes.
fn shutdown() {
    let ids: Vec<String> = STATE.with_borrow_mut(|s| {
        s.down = true;
        s.pages.keys().cloned().collect()
    });
    for id in ids {
        close(&id);
    }
}

/// Runs `f` on the main thread after `wait`.
fn after(wait: Duration, f: impl FnOnce() + 'static) {
    let Some((fg, bg)) = STATE.with_borrow(|s| s.fg.clone().zip(s.bg.clone())) else { return };
    fg.spawn(async move {
        bg.timer(wait).await;
        f();
    })
    .detach();
}

/// Opens browser `id` in `parent` at `url` (a reopen replaces its page).
pub fn open(id: &str, parent: Retained<NSView>, url: String) {
    let Ok(mtm) = mtm() else { return };
    if STATE.with_borrow(|s| s.down) {
        return;
    }
    close(id);
    // The one URL gate: a saved or restored block can name anything.
    let url = if rules::allowed_url(&url) {
        url
    } else {
        tracing::warn!("browser: {id} opens on about:blank, not {}: only http, https and about:blank pages open", rules::loggable(&url), id = super::log_safe(id));
        BLANK.to_owned()
    };
    let generation = STATE.with_borrow_mut(|s| {
        s.next_generation += 1;
        s.next_generation
    });
    let delegate = Delegate::new(mtm, id, generation);
    // SAFETY: a main-thread WebKit constructor.
    let store = unsafe { WKWebsiteDataStore::defaultDataStore(mtm) };
    // SAFETY: WebKit's own configuration and view constructors, on the main
    // thread; the delegate outlives the view's weak references to it (both
    // live in STATE until `close` detaches them).
    let web = unsafe {
        let config = WKWebViewConfiguration::new(mtm);
        config.setWebsiteDataStore(&store);
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), parent.bounds().size);
        let web = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config);
        web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        web.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        for key in OBSERVED {
            web.addObserver_forKeyPath_options_context(&delegate, &ns(key), NSKeyValueObservingOptions::New, std::ptr::null_mut());
        }
        web
    };
    parent.addSubview(&web);
    let page = Page { url: url.clone(), loading: true, ..Page::default() };
    STATE.with_borrow_mut(|s| {
        s.pages.insert(
            id.to_owned(),
            Wk { generation, web: web.clone(), delegate, page: page.clone(), size: None },
        )
    });
    send(Event::Page { browser: id.to_owned(), page });
    tracing::info!("browser: creating {id} at {} (WebKit)", rules::loggable(&url), id = super::log_safe(id));
    if let Some(r) = request(&url) {
        // SAFETY: a main-thread call on a live view.
        unsafe { web.loadRequest(&r) };
    }
}

/// Closes browser `id`'s page and detaches everything that points at it.
pub fn close(id: &str) {
    let Some(wk) = STATE.with_borrow_mut(|s| s.pages.remove(id)) else { return };
    let (web, delegate) = (wk.web, wk.delegate);
    // SAFETY: main-thread calls on a live view; the observers were added in `open`.
    unsafe {
        for key in OBSERVED {
            web.removeObserver_forKeyPath(&delegate, &ns(key));
        }
        web.setNavigationDelegate(None);
        web.setUIDelegate(None);
        web.stopLoading();
    }
    web.removeFromSuperview();
    tracing::info!("browser: closed {} (WebKit)", super::log_safe(id));
}

pub fn navigate(id: &str, url: &str) -> Result<(), String> {
    if !rules::allowed_url(url) {
        tracing::warn!("browser: {id} not sent to {}: only http, https and about:blank pages open", rules::loggable(url), id = super::log_safe(id));
        return Err(format!("only http, https and about:blank pages open, not {}", rules::loggable(url)));
    }
    let web = need(id)?;
    let r = request(url).ok_or("not a url WebKit can load")?;
    // SAFETY: a main-thread call on a live view.
    unsafe { web.loadRequest(&r) };
    Ok(())
}

/// -1 back, 1 forward.
pub fn history(id: &str, step: i32) -> Result<(), String> {
    let web = need(id)?;
    // SAFETY: main-thread calls on a live view.
    unsafe {
        match step {
            -1 if web.canGoBack() => drop(web.goBack()),
            1 if web.canGoForward() => drop(web.goForward()),
            -1 => return Err(format!("browser {id} has nothing to go back to")),
            _ => return Err(format!("browser {id} has nothing to go forward to")),
        }
    }
    Ok(())
}

pub fn reload(id: &str) -> Result<(), String> {
    // SAFETY: a main-thread call on a live view.
    drop(unsafe { need(id)?.reload() });
    Ok(())
}

/// Makes the page inspectable from Safari's Develop menu, or not (None
/// toggles). WebKit's inspector opens in Safari, not in Herdr: the window
/// shows `DEVTOOLS_NOTE`. No port: Safari reaches the view through the OS.
pub fn devtools(id: &str, open: Option<bool>) -> Result<bool, String> {
    let web = need(id)?;
    // SAFETY: main-thread calls on a live view (macOS 13.3 and later).
    let want = open.unwrap_or(!unsafe { web.isInspectable() });
    unsafe { web.setInspectable(want) };
    tracing::info!("browser: {} is {}inspectable from Safari's Develop menu", super::log_safe(id), if want { "" } else { "no longer " });
    Ok(want)
}

/// The page's zoom in percent (WebKit's `pageZoom`, kept per pane).
pub fn zoom(id: &str) -> Result<f64, String> {
    // SAFETY: a main-thread read on a live view.
    Ok(unsafe { need(id)?.pageZoom() } * 100.0)
}

pub fn set_zoom(id: &str, percent: f64) -> Result<f64, String> {
    let web = need(id)?;
    // SAFETY: a main-thread call on a live view.
    unsafe { web.setPageZoom(percent / 100.0) };
    let now = unsafe { web.pageZoom() } * 100.0;
    changed(id, |p| p.zoom = now);
    // A viewport keeps its CSS size at the new zoom.
    place_page(id);
    Ok(now)
}

/// The page lays out at the viewport's size in CSS pixels, top-centred in
/// its block and cut off where the block ends (None: it fills its block
/// again; `rules::page_frame`). Size only: WebKit has no public
/// pixel-ratio, mobile or touch emulation.
pub fn set_viewport(id: &str, viewport: Option<Viewport>) -> Result<(), String> {
    need(id)?;
    let size = viewport.as_ref().map(|v| (f64::from(v.width), f64::from(v.height)));
    STATE.with_borrow_mut(|s| {
        if let Some(p) = s.pages.get_mut(id) {
            p.size = size;
        }
    });
    tracing::info!("browser: {} viewport {} (size only on WebKit)", super::log_safe(id), size.map_or_else(|| "fit".to_owned(), |(w, h)| format!("{w}x{h}")));
    changed(id, |p| p.viewport = viewport);
    place_page(id);
    Ok(())
}

/// The block placed `id`'s container at `size` this frame (view.rs).
pub fn fit(id: &str, _size: NSSize, _resized: bool) {
    place_page(id);
}

/// Puts the page in its container: filling it, or at its viewport's size.
fn place_page(id: &str) {
    let Some((web, size)) = STATE.with_borrow(|s| s.pages.get(id).map(|p| (p.web.clone(), p.size))) else { return };
    // SAFETY: main-thread reads of the view tree.
    let Some(parent) = (unsafe { web.superview() }) else { return };
    let room = parent.bounds().size;
    // SAFETY: a main-thread read of a live view.
    let zoom = unsafe { web.pageZoom() };
    if size.is_some() && !clips(&parent) {
        set_clips(&parent);
    }
    let (x, y, w, h) = rules::page_frame((room.width, room.height), size, zoom);
    let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    let had = web.frame();
    if had.origin != frame.origin || had.size != frame.size {
        web.setFrame(frame);
    }
}

fn clips(view: &NSView) -> bool {
    // SAFETY: `clipsToBounds` exists on every macOS WebKit's engine runs on
    // here (public since 14, there since 10.9); checked first anyway.
    let responds: bool = unsafe { msg_send![view, respondsToSelector: sel!(clipsToBounds)] };
    responds && unsafe { msg_send![view, clipsToBounds] }
}

fn set_clips(view: &NSView) {
    // SAFETY: as `clips`.
    if unsafe { msg_send![view, respondsToSelector: sel!(setClipsToBounds:)] } {
        let _: () = unsafe { msg_send![view, setClipsToBounds: true] };
    }
}

/// Records a page change and tells the window.
fn changed(id: &str, change: impl FnOnce(&mut Page)) {
    let page = STATE.with_borrow_mut(|s| {
        let p = s.pages.get_mut(id)?;
        change(&mut p.page);
        Some(p.page.clone())
    });
    if let Some(page) = page {
        send(Event::Page { browser: id.to_owned(), page });
    }
}

/// The view's title, url, loading and history state, read again (KVO said one changed).
fn refresh(id: &str, generation: u64) {
    let Some(web) = current(id, generation) else { return };
    // SAFETY: main-thread reads of a live view.
    let (title, url, loading, back, forward, zoom) = unsafe {
        (
            web.title().map(|t| t.to_string()).unwrap_or_default(),
            web.URL().and_then(|u| u.absoluteString()).map(|u| u.to_string()),
            web.isLoading(),
            web.canGoBack(),
            web.canGoForward(),
            web.pageZoom() * 100.0,
        )
    };
    changed(id, |p| {
        p.title = title;
        if let Some(u) = url {
            p.url = u;
        }
        p.loading = loading;
        p.can_go_back = back;
        p.can_go_forward = forward;
        p.zoom = zoom;
    });
}

// ---- WebKit's callbacks ----------------------------------------------------------------------

struct Ivars {
    id: String,
    generation: u64,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Delegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HerdrWebKitPage"]
    #[ivars = Ivars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl WKNavigationDelegate for Delegate {
        /// The URL gate for the main frame (`rules::may_load`), and no downloads.
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_action(&self, _web: &WKWebView, action: &WKNavigationAction, handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>) {
            // SAFETY: main-thread reads of the action WebKit passed in.
            let (url, target, download) = unsafe {
                let url = action.request().URL().and_then(|u| u.absoluteString()).map(|u| u.to_string()).unwrap_or_default();
                (url, action.targetFrame().map(|f| f.isMainFrame()), action.shouldPerformDownload())
            };
            let id = super::log_safe(&self.ivars().id);
            let policy = if download {
                tracing::info!("browser: {id} download of {} refused (no downloads on WebKit)", rules::loggable(&url));
                WKNavigationActionPolicy::Cancel
            } else if !rules::may_load(&url, target) {
                tracing::warn!("browser: {id} not sent to {}: only http, https and about:blank pages open", rules::loggable(&url));
                WKNavigationActionPolicy::Cancel
            } else {
                WKNavigationActionPolicy::Allow
            };
            handler.call((policy,));
        }

        /// A response the view can't show would be a download: refused.
        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_response(&self, _web: &WKWebView, response: &WKNavigationResponse, handler: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>) {
            // SAFETY: a main-thread read of the response WebKit passed in.
            let policy = if unsafe { response.canShowMIMEType() } {
                WKNavigationResponsePolicy::Allow
            } else {
                tracing::info!("browser: {} download refused (no downloads on WebKit)", super::log_safe(&self.ivars().id));
                WKNavigationResponsePolicy::Cancel
            };
            handler.call((policy,));
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _web: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
            self.failed(error);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(&self, _web: &WKWebView, _navigation: Option<&WKNavigation>, error: &NSError) {
            self.failed(error);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn crashed(&self, web: &WKWebView) {
            let Ivars { id, generation } = self.ivars();
            if current(id, *generation).is_some() {
                tracing::warn!("browser: {}'s web content process ended; reloading", super::log_safe(id));
                // SAFETY: a main-thread call on a live view.
                drop(unsafe { web.reload() });
            }
        }
    }

    unsafe impl WKUIDelegate for Delegate {
        /// No new windows: a popup or a new-tab link opens in this pane, if
        /// the popup rule (`rules::popup_allowed`) lets it.
        #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn popup(&self, web: &WKWebView, _config: &WKWebViewConfiguration, action: &WKNavigationAction, _features: &WKWindowFeatures) -> *mut WKWebView {
            let Ivars { id, generation } = self.ivars();
            if current(id, *generation).is_none() {
                return std::ptr::null_mut();
            }
            // SAFETY: main-thread reads of the action WebKit passed in and of a live view.
            let (url, frame_url, is_main, main_url, gesture) = unsafe {
                let url = action.request().URL().and_then(|u| u.absoluteString()).map(|u| u.to_string()).unwrap_or_default();
                let source = action.sourceFrame();
                let frame_url = source.as_ref().and_then(|f| f.request().URL()).and_then(|u| u.absoluteString()).map(|u| u.to_string()).unwrap_or_default();
                let is_main = source.as_ref().is_some_and(|f| f.isMainFrame());
                let main_url = web.URL().and_then(|u| u.absoluteString()).map(|u| u.to_string()).unwrap_or_default();
                // WebKit reports no gesture flag; a clicked link is one.
                (url, frame_url, is_main, main_url, action.navigationType() == WKNavigationType::LinkActivated)
            };
            if url.is_empty() {
                return std::ptr::null_mut();
            }
            if rules::popup_allowed(&url, &frame_url, &main_url, is_main, gesture) {
                tracing::info!("browser: {} popup {} opens in its pane", super::log_safe(id), rules::loggable(&url));
                // After this callback returns, not inside it.
                let (id, generation) = (id.clone(), *generation);
                after(Duration::ZERO, move || {
                    if current(&id, generation).is_some() {
                        let _ = navigate(&id, &url);
                    }
                });
            } else {
                tracing::warn!(
                    "browser: {} popup to {} dropped (link click {gesture}, main frame {is_main}): only http, https and about:blank, and a cross-origin frame needs a click",
                    super::log_safe(id), rules::loggable(&url)
                );
            }
            std::ptr::null_mut()
        }

        /// The page closed itself (`window.close()`): its pane goes.
        #[unsafe(method(webViewDidClose:))]
        fn did_close(&self, _web: &WKWebView) {
            let Ivars { id, generation } = self.ivars();
            if current(id, *generation).is_some() {
                tracing::info!("browser: {} asked to close", super::log_safe(id));
                send(Event::CloseAsked(id.clone()));
            }
        }
    }

    impl Delegate {
        /// KVO on the view's title, url, loading and history state.
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(&self, _key: Option<&NSString>, _object: Option<&AnyObject>, _change: Option<&AnyObject>, _context: *mut c_void) {
            let Ivars { id, generation } = self.ivars();
            refresh(id, *generation);
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker, id: &str, generation: u64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars { id: id.to_owned(), generation });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn failed(&self, error: &NSError) {
        let Ivars { id, generation } = self.ivars();
        if current(id, *generation).is_none() {
            return;
        }
        let text = error.localizedDescription().to_string();
        // NSURLErrorCancelled: a newer navigation replaced this load, which is normal.
        if error.code() == -999 && error.domain().to_string() == "NSURLErrorDomain" {
            tracing::debug!("browser: {} load cancelled by a newer one", super::log_safe(id));
        } else {
            tracing::warn!("browser: {} load error {}", super::log_safe(id), super::log_safe(&text));
        }
    }
}
