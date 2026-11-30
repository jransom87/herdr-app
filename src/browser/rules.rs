//! The URL gate, log-safe urls, popups and a page's place in its block: pure rules webkit.rs and registry.rs share.

use super::public_url;

// ---- the URL gate ---------------------------------------------------------

/// The one URL gate for every navigation sink (`browser.open`/`navigate`,
/// layout restore and popups): `http`, `https`, or exactly
/// `about:blank`. Everything else (`file:`, `chrome:`, `devtools:`,
/// `javascript:`, `data:`, ...) is refused.
pub fn allowed_url(url: &str) -> bool {
    if url == "about:blank" {
        return true;
    }
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")) && url.len() > lower.find("//").unwrap_or(0) + 2
}

/// What the logs may say about a url: scheme, host and path (no userinfo,
/// query or fragment, where tokens and codes ride), with control characters
/// escaped (`super::log_safe`: a url can't forge a log line),
/// at most 80 characters before escaping. It is cut first, then escaped, so
/// the cut never splits an escape (`\u{202e}` into `\u{20`).
pub fn loggable(url: &str) -> String {
    let url = public_url(url);
    if url.chars().count() <= 80 { super::log_safe(&url) } else { format!("{}…", super::log_safe(&url.chars().take(77).collect::<String>())) }
}

/// Whether a popup (`window.open`, a target link) may navigate the pane: its
/// url passes the gate, and a frame from another origin than the page needs
/// the person's gesture (an ad iframe can't move the top page on its own).
pub fn popup_allowed(target: &str, frame_url: &str, main_url: &str, is_main_frame: bool, user_gesture: bool) -> bool {
    allowed_url(target) && (is_main_frame || user_gesture || origin(frame_url) == origin(main_url))
}

/// `scheme://host[:port]`, lowercased.
fn origin(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            format!("{scheme}://{host}").to_ascii_lowercase()
        }
        None => url.to_ascii_lowercase(),
    }
}

// ---- the page in its block ---------------------------------------------------------------

/// Where the page's view goes in its block's container (x, y, width, height
/// in points, AppKit's bottom-left origin): filling it, or, for a viewport
/// `size` in CSS pixels, that size times the page's zoom (so the page lays
/// out at exactly that many CSS pixels), centred across and with its top at
/// the container's top. A viewport bigger than the block runs past its
/// right and bottom edges (the container clips it).
pub fn page_frame(room: (f64, f64), size: Option<(f64, f64)>, zoom: f64) -> (f64, f64, f64, f64) {
    let Some((w, h)) = size else { return (0.0, 0.0, room.0, room.1) };
    let zoom = if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 };
    let (w, h) = (w * zoom, h * zoom);
    (((room.0 - w) / 2.0).max(0.0).round(), room.1 - h, w, h)
}

// ---- the URL gate on navigations --------------------------------------------------------------

/// Whether WebKit may load `url` into the page (`decidePolicyForNavigationAction`).
/// `target`: the frame it loads in: Some(true) the main frame, Some(false) a
/// subframe, None a new window (the UI delegate decides those, as popups).
/// The main frame gets the one URL gate (`allowed_url`); a subframe
/// isn't gated.
pub fn may_load(url: &str, target: Option<bool>) -> bool {
    match target {
        Some(true) => allowed_url(url),
        Some(false) | None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- one URL gate

    #[test]
    fn only_http_https_and_about_blank_pass_the_url_gate() {
        for ok in ["http://127.0.0.1:8765/browser-fixture.html", "https://example.com/", "HTTPS://EXAMPLE.COM", "about:blank"] {
            assert!(allowed_url(ok), "{ok}");
        }
        for bad in [
            "file:///etc/hosts", "chrome://version", "chrome-untrusted://x", "devtools://devtools/x", "view-source:https://a/",
            "javascript:alert(1)", "data:text/html,hi", "blob:https://a/x", "filesystem:https://a/x", "about:blank#blocked",
            "about:version", " http://a/", "http:/a", "mailto:x@y", "",
        ] {
            assert!(!allowed_url(bad), "{bad}");
        }
    }

    #[test]
    fn logged_urls_keep_scheme_host_and_path_only() {
        assert_eq!(loggable("https://user:pw@example.com/a/b?code=SECRET#frag"), "https://example.com/a/b");
        assert_eq!(loggable("http://127.0.0.1:8765/x.html"), "http://127.0.0.1:8765/x.html");
        assert_eq!(loggable("about:blank"), "about:blank");
        assert_eq!(loggable("http://a/x\nFORGED-LINE browser: navigation refused"), "http://a/x\\nFORGED-LINE browser: navigation refused");
        // Cut before escaping: an escape is never split at the cut.
        let long = format!("http://a.test/{}\u{202e}\u{202e}", "x".repeat(61));
        assert_eq!(long.chars().count(), 77);
        assert_eq!(loggable(&format!("{long}tail")), format!("http://a.test/{}\\u{{202e}}\\u{{202e}}…", "x".repeat(61)));
        let short = format!("http://a.test/{}\n", "x".repeat(60));
        assert_eq!(loggable(&short), format!("http://a.test/{}\\n", "x".repeat(60)));
        assert_eq!(public_url("https://a/b?token=1#x"), "https://a/b");
        assert_eq!(public_url("https://a/b"), "https://a/b");
    }

    #[test]
    fn popups_pass_the_gate_and_cross_origin_frames_need_a_gesture() {
        let page = "https://a.example/x";
        assert!(popup_allowed("https://b.example/", page, page, true, false));
        for bad in ["file:///etc/hosts", "chrome://version", "javascript:alert(1)", "data:text/html,x"] {
            assert!(!popup_allowed(bad, page, page, true, true), "{bad}");
        }
        // An iframe from another origin moving the top page: only on a gesture.
        assert!(!popup_allowed("https://b.example/", "https://ads.example/f", page, false, false));
        assert!(popup_allowed("https://b.example/", "https://ads.example/f", page, false, true));
        assert!(popup_allowed("https://b.example/", "https://a.example/frame", page, false, false));
    }

    #[test]
    fn a_viewport_is_its_css_size_at_the_top_of_its_block() {
        // No viewport: the page fills its block.
        assert_eq!(page_frame((640.0, 480.0), None, 1.0), (0.0, 0.0, 640.0, 480.0));
        // Smaller: centred across, its top at the block's top (bottom-left origin).
        assert_eq!(page_frame((640.0, 480.0), Some((390.0, 300.0)), 1.0), (125.0, 180.0, 390.0, 300.0));
        // Zoomed 110%: 390 CSS pixels are 429 points, so innerWidth stays 390.
        assert_eq!(page_frame((640.0, 900.0), Some((390.0, 844.0)), 1.1).2.round(), 429.0);
        // Bigger than the block: from its left edge, past its bottom (clipped).
        assert_eq!(page_frame((300.0, 400.0), Some((390.0, 844.0)), 1.0), (0.0, -444.0, 390.0, 844.0));
        // A broken zoom counts as 100%.
        assert_eq!(page_frame((640.0, 480.0), Some((100.0, 100.0)), 0.0).2, 100.0);
    }

    #[test]
    fn only_the_main_frame_is_gated() {
        assert!(may_load("https://example.test/", Some(true)));
        assert!(may_load("about:blank", Some(true)));
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "data:text/html,x", "about:srcdoc", "webkit-inspector://x", "ftp://a.test/"] {
            assert!(!may_load(bad, Some(true)), "{bad}");
        }
        // Subframes load what the page asks; a new window goes to the popup rule.
        assert!(may_load("about:srcdoc", Some(false)));
        assert!(may_load("file:///x", None));
    }
}
