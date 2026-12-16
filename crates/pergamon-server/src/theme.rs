//! Theme selection for the Pergamon web UI.
//!
//! Theme switching is zero-JavaScript: the header links point at
//! `GET /theme?mode=<forest|white|dark|light|eink>`, which responds with
//! [`Theme::set_cookie_header_value`] and redirects back. Every later request
//! carries the choice in the `pergamon_theme` cookie, parsed by
//! [`Theme::from_cookie_header`].

/// Cookie that stores the user's chosen theme.
pub const THEME_COOKIE_NAME: &str = "pergamon_theme";

/// Archival stylesheet, embedded at compile time and served at `/static/archival.css`.
pub const ARCHIVAL_CSS: &str = include_str!("../static/archival.css");

/// Cache-busting token appended to the stylesheet URL (`/static/archival.css?v=...`).
///
/// The stylesheet is served with a day-long `Cache-Control`, so the URL must change whenever
/// the CSS does; otherwise browsers render new markup against a stale cached copy. Deriving the
/// token from the stylesheet's own content (first 12 hex chars of its BLAKE3 hash) means any
/// edit busts the cache, without relying on someone remembering to bump the crate version.
pub fn asset_version() -> &'static str {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        blake3::hash(ARCHIVAL_CSS.as_bytes()).to_hex()[..12].to_string()
    });
    VERSION.as_str()
}

/// Pergamon Doric column brand mark, embedded at compile time and served at `/static/logo.svg`.
pub const LOGO_SVG: &str = include_str!("../static/logo.svg");

/// Self-hosted Manrope Bold (Latin subset, SIL OFL 1.1) for the header wordmark,
/// served at `/static/fonts/manrope-700-latin.woff2`.
pub const MANROPE_700_WOFF2: &[u8] = include_bytes!("../static/fonts/manrope-700-latin.woff2");

/// One year, in seconds.
const COOKIE_MAX_AGE_SECS: u64 = 31_536_000;

/// The supported reading themes.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    /// Forest (Landing Aesthetic): rag paper, vellum, gall ink, and deep oxide forest chrome. Default.
    #[default]
    Forest,
    /// White: pure bright white ground with gall ink and oxide forest accent.
    White,
    /// Dark: deep forest-charcoal ground with rag-paper ink.
    Dark,
    /// Archival Light: warm paper and terracotta ink.
    Light,
    /// E-Ink High Contrast: pure black on white, no transitions, shadows or gradients.
    Eink,
}

impl Theme {
    /// CSS class placed on `<body>`; matches the selectors in `archival.css`.
    pub fn css_class(&self) -> &'static str {
        match self {
            Theme::Forest => "theme-forest",
            Theme::White => "theme-white",
            Theme::Dark => "theme-dark",
            Theme::Light => "theme-light",
            Theme::Eink => "theme-eink",
        }
    }

    /// Short mode name used in URLs and cookie values.
    pub fn as_str(&self) -> &'static str {
        match self {
            Theme::Forest => "forest",
            Theme::White => "white",
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::Eink => "eink",
        }
    }

    /// Parses a mode name (`forest`, `white`, `dark`, `light`, `eink`). Case-insensitive,
    /// surrounding whitespace ignored. Returns `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "forest" => Some(Theme::Forest),
            "white" => Some(Theme::White),
            "dark" => Some(Theme::Dark),
            "light" | "archival" => Some(Theme::Light),
            "eink" => Some(Theme::Eink),
            _ => None,
        }
    }

    /// Reads the theme from a raw `Cookie` request header.
    ///
    /// Tolerates missing headers, other cookies, extra whitespace and quoted
    /// values. If several `pergamon_theme` cookies are present, the first one
    /// with a recognised value wins. Anything unrecognised falls back to
    /// [`Theme::default`] (`Forest`).
    pub fn from_cookie_header(header: Option<&str>) -> Self {
        header
            .into_iter()
            .flat_map(|h| h.split(';'))
            .filter_map(|pair| pair.split_once('='))
            .filter(|(name, _)| name.trim() == THEME_COOKIE_NAME)
            .find_map(|(_, value)| Theme::parse(value.trim().trim_matches('"')))
            .unwrap_or_default()
    }

    /// Value for a `Set-Cookie` header that persists this theme for one year.
    pub fn set_cookie_header_value(&self) -> String {
        format!(
            "{THEME_COOKIE_NAME}={}; Path=/; Max-Age={COOKIE_MAX_AGE_SECS}; SameSite=Lax",
            self.as_str()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_cookie_header_defaults_to_forest() {
        assert_eq!(Theme::from_cookie_header(None), Theme::Forest);
    }

    #[test]
    fn empty_cookie_header_defaults_to_forest() {
        assert_eq!(Theme::from_cookie_header(Some("")), Theme::Forest);
    }

    #[test]
    fn unrelated_cookies_default_to_forest() {
        assert_eq!(
            Theme::from_cookie_header(Some("session=abc; other=dark")),
            Theme::Forest
        );
    }

    #[test]
    fn reads_theme_among_multiple_cookies() {
        let header = "session=abc; pergamon_theme=dark; lang=en";
        assert_eq!(Theme::from_cookie_header(Some(header)), Theme::Dark);
    }

    #[test]
    fn reads_eink_among_multiple_cookies() {
        let header = "a=1;pergamon_theme=eink;b=2";
        assert_eq!(Theme::from_cookie_header(Some(header)), Theme::Eink);
    }

    #[test]
    fn tolerates_whitespace() {
        assert_eq!(
            Theme::from_cookie_header(Some("  pergamon_theme =  dark  ; x=1")),
            Theme::Dark
        );
        assert_eq!(
            Theme::from_cookie_header(Some("x=1;   pergamon_theme=eink   ")),
            Theme::Eink
        );
    }

    #[test]
    fn tolerates_quoted_value() {
        assert_eq!(
            Theme::from_cookie_header(Some(r#"pergamon_theme="dark""#)),
            Theme::Dark
        );
    }

    #[test]
    fn unknown_value_defaults_to_forest() {
        assert_eq!(
            Theme::from_cookie_header(Some("pergamon_theme=neon")),
            Theme::Forest
        );
        assert_eq!(
            Theme::from_cookie_header(Some("pergamon_theme=")),
            Theme::Forest
        );
    }

    #[test]
    fn similarly_named_cookie_is_ignored() {
        assert_eq!(
            Theme::from_cookie_header(Some("xpergamon_theme=dark; pergamon_theme_old=eink")),
            Theme::Forest
        );
    }

    #[test]
    fn first_recognised_theme_cookie_wins() {
        assert_eq!(
            Theme::from_cookie_header(Some("pergamon_theme=bogus; pergamon_theme=dark")),
            Theme::Dark
        );
        assert_eq!(
            Theme::from_cookie_header(Some("pergamon_theme=eink; pergamon_theme=dark")),
            Theme::Eink
        );
    }

    #[test]
    fn parse_accepts_known_modes_only() {
        assert_eq!(Theme::parse("forest"), Some(Theme::Forest));
        assert_eq!(Theme::parse("WHITE"), Some(Theme::White));
        assert_eq!(Theme::parse("light"), Some(Theme::Light));
        assert_eq!(Theme::parse("archival"), Some(Theme::Light));
        assert_eq!(Theme::parse("DARK"), Some(Theme::Dark));
        assert_eq!(Theme::parse(" eink "), Some(Theme::Eink));
        assert_eq!(Theme::parse("sepia"), None);
        assert_eq!(Theme::parse(""), None);
    }

    #[test]
    fn default_is_forest() {
        assert_eq!(Theme::default(), Theme::Forest);
    }

    #[test]
    fn css_class_and_as_str_mapping() {
        assert_eq!(Theme::Forest.css_class(), "theme-forest");
        assert_eq!(Theme::White.css_class(), "theme-white");
        assert_eq!(Theme::Light.css_class(), "theme-light");
        assert_eq!(Theme::Dark.css_class(), "theme-dark");
        assert_eq!(Theme::Eink.css_class(), "theme-eink");
        assert_eq!(Theme::Forest.as_str(), "forest");
        assert_eq!(Theme::White.as_str(), "white");
        assert_eq!(Theme::Light.as_str(), "light");
        assert_eq!(Theme::Dark.as_str(), "dark");
        assert_eq!(Theme::Eink.as_str(), "eink");
    }

    #[test]
    fn set_cookie_header_value_format() {
        assert_eq!(
            Theme::Forest.set_cookie_header_value(),
            "pergamon_theme=forest; Path=/; Max-Age=31536000; SameSite=Lax"
        );
        assert_eq!(
            Theme::White.set_cookie_header_value(),
            "pergamon_theme=white; Path=/; Max-Age=31536000; SameSite=Lax"
        );
        assert_eq!(
            Theme::Dark.set_cookie_header_value(),
            "pergamon_theme=dark; Path=/; Max-Age=31536000; SameSite=Lax"
        );
        assert_eq!(
            Theme::Eink.set_cookie_header_value(),
            "pergamon_theme=eink; Path=/; Max-Age=31536000; SameSite=Lax"
        );
    }

    #[test]
    fn set_cookie_round_trips_through_parser() {
        for theme in [
            Theme::Forest,
            Theme::White,
            Theme::Dark,
            Theme::Light,
            Theme::Eink,
        ] {
            let set = theme.set_cookie_header_value();
            // The Set-Cookie value's first segment is the cookie pair itself.
            let pair = set.split(';').next().unwrap();
            assert_eq!(Theme::from_cookie_header(Some(pair)), theme);
        }
    }

    #[test]
    fn archival_css_has_no_external_urls() {
        assert!(
            !ARCHIVAL_CSS.contains("http://"),
            "external http:// URL in CSS"
        );
        assert!(
            !ARCHIVAL_CSS.contains("https://"),
            "external https:// URL in CSS"
        );
    }

    #[test]
    fn archival_css_uses_no_serif_fonts() {
        // The app uses one sans-serif family everywhere, including reading text and print.
        let css = ARCHIVAL_CSS.to_ascii_lowercase().replace("sans-serif", "");
        for banned in ["serif", "georgia", "times new roman", "literata"] {
            assert!(!css.contains(banned), "archival.css must not use {banned}");
        }
    }

    #[test]
    fn archival_css_defines_all_theme_scopes() {
        assert!(ARCHIVAL_CSS.contains("body.theme-forest"));
        assert!(ARCHIVAL_CSS.contains("body.theme-white"));
        assert!(ARCHIVAL_CSS.contains("body.theme-dark"));
        assert!(ARCHIVAL_CSS.contains("body.theme-light"));
        assert!(ARCHIVAL_CSS.contains("body.theme-eink"));
    }

    #[test]
    fn archival_css_defines_shared_layout_width_tokens() {
        for token in ["--page-max:", "--measure:", "--text-max:"] {
            assert!(ARCHIVAL_CSS.contains(token), "missing layout token {token}");
        }
        // The top bar and every page shell must share one outer width so edges line up.
        for selector in [".topbar-inner {", ".wrap {", ".ws-shell {"] {
            let start = ARCHIVAL_CSS
                .find(selector)
                .unwrap_or_else(|| panic!("missing rule {selector}"));
            let rule = &ARCHIVAL_CSS[start..];
            let rule = &rule[..rule.find('}').expect("unterminated rule")];
            assert!(
                rule.contains("max-width: var(--page-max);"),
                "{selector} must use --page-max"
            );
        }
    }

    #[test]
    fn page_templates_do_not_hardcode_shell_widths() {
        // Sidebar pages must sit in the shared workspace shell rather than a page-local one,
        // so their sidebar and outer width match each other.
        for (name, template) in [
            ("search.html", include_str!("../templates/search.html")),
            ("read.html", include_str!("../templates/read.html")),
            ("maps.html", include_str!("../templates/maps.html")),
            ("keeper.html", include_str!("../templates/keeper.html")),
            (
                "wiki (shared sidebar)",
                concat!(
                    include_str!("../templates/wiki_index.html"),
                    include_str!("../templates/_wiki_sidebar.html")
                ),
            ),
        ] {
            assert!(
                template.contains("class=\"ws-shell") && template.contains("class=\"ws-sidebar\""),
                "{name} must use the shared .ws-shell / .ws-sidebar layout"
            );
            // Sidebar titles are labels, not links: the top nav already navigates.
            assert!(
                !template.contains("<a class=\"sb-title\""),
                "{name} sidebar title must not be a link"
            );
        }
        for (name, template) in [
            (
                "wiki_view.html",
                include_str!("../templates/wiki_view.html"),
            ),
            (
                "wiki_edit.html",
                include_str!("../templates/wiki_edit.html"),
            ),
            (
                "wiki_history.html",
                include_str!("../templates/wiki_history.html"),
            ),
        ] {
            assert!(
                template.contains("{% include \"_wiki_sidebar.html\" %}"),
                "{name} must include the shared Field Notes sidebar"
            );
        }
        // Top-level pages open with their title; a "Library / X" breadcrumb would only
        // repeat it. Breadcrumbs are reserved for nested pages.
        for (name, template) in [
            ("admin.html", include_str!("../templates/admin.html")),
            (
                "bookmarks.html",
                include_str!("../templates/bookmarks.html"),
            ),
            ("keeper.html", include_str!("../templates/keeper.html")),
            ("maps.html", include_str!("../templates/maps.html")),
            ("notes.html", include_str!("../templates/notes.html")),
            ("profiles.html", include_str!("../templates/profiles.html")),
            ("search.html", include_str!("../templates/search.html")),
            ("topic.html", include_str!("../templates/topic.html")),
            ("upload.html", include_str!("../templates/upload.html")),
            (
                "wiki_index.html",
                include_str!("../templates/wiki_index.html"),
            ),
        ] {
            assert!(
                !template.contains("class=\"breadcrumb\""),
                "{name} is a top-level page and must not have a breadcrumb"
            );
        }
        let video = include_str!("../templates/video.html");
        assert!(ARCHIVAL_CSS.contains(".video-shell"));
        assert!(ARCHIVAL_CSS.contains("max-width: var(--page-max);"));
        for (name, template) in [
            ("keeper.html", include_str!("../templates/keeper.html")),
            ("maps.html", include_str!("../templates/maps.html")),
            ("video.html", video),
        ] {
            assert!(
                !template.contains("<style"),
                "{name} must not contain a page-local <style> block"
            );
            for legacy in [
                "max-width: 1080px",
                "max-width: 1180px",
                "max-width: 1320px",
            ] {
                assert!(!template.contains(legacy), "{name} hardcodes {legacy}");
            }
        }
    }

    #[test]
    fn base_layout_keeps_primary_nav_short_and_versions_stylesheet() {
        let base = include_str!("../templates/base.html");
        assert!(base.contains("/static/archival.css?v={{ crate::theme::asset_version() }}"));
        assert_eq!(asset_version().len(), 12);
        assert!(asset_version().chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            asset_version(),
            &blake3::hash(ARCHIVAL_CSS.as_bytes()).to_hex()[..12],
            "stylesheet URL token must track the stylesheet content"
        );

        let nav_start = base
            .find("<nav class=\"nav-desktop\"")
            .expect("primary nav");
        let nav = &base[nav_start..];
        let nav = &nav[..nav.find("</nav>").expect("primary nav end")];
        for href in ["href=\"/\"", "href=\"/wiki\"", "href=\"/maps\""] {
            assert!(nav.contains(href), "primary nav missing {href}");
        }
        // Utility destinations live in the menu, not the top bar.
        for href in ["href=\"/upload\"", "href=\"/admin\""] {
            assert!(!nav.contains(href), "primary nav should not link {href}");
            assert!(base.contains(href), "menu must still link {href}");
        }
        // The collapsed (mobile) menu repeats the primary destinations.
        assert!(base.contains("class=\"menu-nav-mobile\""));
    }

    #[test]
    fn logo_svg_is_self_contained_svg() {
        assert!(LOGO_SVG.starts_with("<svg "));
        assert!(LOGO_SVG.contains("viewBox=\"0 0 120 120\""));
        assert!(!LOGO_SVG.contains("https://"));
        assert!(!LOGO_SVG.contains("href=\"http"));
        assert!(!LOGO_SVG.contains("url(http"));
    }

    #[test]
    fn manrope_font_is_valid_woff2() {
        assert!(MANROPE_700_WOFF2.starts_with(b"wOF2"));
    }
}
