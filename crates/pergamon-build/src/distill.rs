//! HTML semantic distiller.
//!
//! Reduces page HTML to a compact fragment that keeps document structure
//! (headings, lists, tables, links, images, code) while discarding site chrome,
//! scripts, styles and presentation attributes. A plain-text projection suitable
//! for full-text indexing is produced in the same pass.
//!
//! The implementation is a small dependency-free tokenizer feeding a streaming
//! emitter. Script and style bodies are never interpreted. Every attribute value
//! written to the output is re-escaped from its *decoded* form, so the output's
//! attribute semantics are exactly what the safety checks inspected.

/// Result of distilling an HTML document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DistilledHtml {
    /// Cleaned semantic HTML fragment.
    pub html: String,
    /// Whitespace-normalised text content with entities decoded.
    pub plain_text: String,
    /// Number of whitespace-separated words in `plain_text`.
    pub word_count: u64,
}

/// Elements removed together with everything they contain.
const BLOCKED: &[&str] = &[
    "script", "style", "nav", "footer", "aside", "noscript", "iframe", "form", "head", "template",
    "svg", "title", "textarea",
];

/// HTML5 raw-text / RCDATA elements whose bodies are scanned linearly for their
/// closing tag and are never self-closing (`<script/>` still opens a script element).
const RAW_TEXT: &[&str] = &["script", "style", "iframe", "title", "textarea"];

/// Explicit MathML elements permitted inside `<math>`.
const MATHML_ALLOWED: &[&str] = &[
    "math",
    "semantics",
    "mrow",
    "mi",
    "mn",
    "mo",
    "mtext",
    "mspace",
    "ms",
    "mfrac",
    "msqrt",
    "mroot",
    "mstyle",
    "merror",
    "mpadded",
    "mphantom",
    "mfenced",
    "menclose",
    "msub",
    "msup",
    "msubsup",
    "munder",
    "mover",
    "munderover",
    "mmultiscripts",
    "mtable",
    "mtr",
    "mtd",
    "annotation",
];

/// Maximum permitted byte length of an inline raster `data:image/...;base64,` URI.
const MAX_DATA_IMAGE_URI_BYTES: usize = 64 * 1024;

/// Semantic elements kept in the output.
const PRESERVED: &[&str] = &[
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "p",
    "ul",
    "ol",
    "li",
    "table",
    "thead",
    "tbody",
    "tr",
    "th",
    "td",
    "pre",
    "code",
    "blockquote",
    "a",
    "img",
    "em",
    "strong",
    "b",
    "i",
    "sup",
    "sub",
    "br",
    "hr",
    "dl",
    "dt",
    "dd",
    "figure",
    "figcaption",
    "section",
    "article",
    "caption",
    "math",
];

/// Elements that never have content and are never pushed on the open stack.
const VOID: &[&str] = &["br", "hr", "img"];

/// Phrasing elements that do not break the text flow.
const INLINE: &[&str] = &[
    "a", "abbr", "b", "cite", "code", "em", "i", "img", "mark", "q", "s", "small", "span",
    "strong", "sub", "sup", "time", "u",
];

/// Distills `input` HTML into a clean semantic fragment and plain text.
///
/// Blocked elements are removed with their content, comments are dropped,
/// unknown wrapper elements are unwrapped, and only safe semantic attributes
/// survive. Output is deterministic for a given input.
#[must_use]
pub fn distill_html(input: &str) -> DistilledHtml {
    distill_html_with_data_images(input, true)
}

/// Distills `input` HTML like [`distill_html`], optionally stripping inline `data:` image URIs
/// (e.g., when building a `MediaTier::Text` pack).
#[must_use]
pub fn distill_html_with_data_images(input: &str, allow_data_images: bool) -> DistilledHtml {
    let mut tokens = Tokenizer::new(input);
    let mut emitter = Emitter::new(allow_data_images);

    while let Some(token) = tokens.next_token() {
        match token {
            Token::Text(text) => emitter.text(text),
            Token::Open {
                name,
                attrs,
                self_closing,
            } => {
                if BLOCKED.contains(&name.as_str()) {
                    emitter.plain_break_for(&name);
                    if !self_closing || RAW_TEXT.contains(&name.as_str()) {
                        skip_element(&mut tokens, &name);
                    }
                } else {
                    emitter.open(&name, &attrs, self_closing);
                }
            }
            Token::Close(name) => emitter.close(&name),
        }
    }

    let (html, plain) = emitter.finish();
    let plain_text = collapse_whitespace(&plain);
    let word_count = plain_text.split_whitespace().count() as u64;
    DistilledHtml {
        html,
        plain_text,
        word_count,
    }
}

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Text(&'a str),
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close(String),
}

enum Markup<'a> {
    Token(Token<'a>),
    Skipped,
    Literal,
}

struct Tokenizer<'a> {
    src: &'a str,
    lower: String,
    pos: usize,
}

impl<'a> Tokenizer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            lower: src.to_ascii_lowercase(),
            pos: 0,
        }
    }

    fn next_token(&mut self) -> Option<Token<'a>> {
        let src = self.src;
        loop {
            if self.pos >= src.len() {
                return None;
            }
            if src.as_bytes()[self.pos] == b'<' {
                match self.markup() {
                    Markup::Token(token) => return Some(token),
                    Markup::Skipped => continue,
                    Markup::Literal => {}
                }
            }
            // Text run: from here up to the next '<' (a stray '<' simply joins the run).
            let start = self.pos;
            let step = src[start..].chars().next().map_or(1, char::len_utf8);
            let end = src[start + step..]
                .find('<')
                .map_or(src.len(), |i| start + step + i);
            self.pos = end;
            return Some(Token::Text(&src[start..end]));
        }
    }

    fn markup(&mut self) -> Markup<'a> {
        let src = self.src;
        let bytes = src.as_bytes();
        let start = self.pos;
        match bytes.get(start + 1).copied() {
            Some(b'!' | b'?') => {
                self.pos = if src[start..].starts_with("<!--") {
                    src[start + 4..]
                        .find("-->")
                        .map_or(src.len(), |i| start + 4 + i + 3)
                } else {
                    find_after(src, start, b'>')
                };
                Markup::Skipped
            }
            Some(b'/') if bytes.get(start + 2).is_some_and(u8::is_ascii_alphabetic) => {
                let name_start = start + 2;
                let name_end = scan_name(bytes, name_start);
                let name = self.lower[name_start..name_end].to_string();
                self.pos = find_after(src, name_end, b'>');
                Markup::Token(Token::Close(name))
            }
            Some(c) if c.is_ascii_alphabetic() => self.open_tag(),
            _ => Markup::Literal,
        }
    }

    fn open_tag(&mut self) -> Markup<'a> {
        let src = self.src;
        let bytes = src.as_bytes();
        let name_start = self.pos + 1;
        let name_end = scan_name(bytes, name_start);
        let name = self.lower[name_start..name_end].to_string();

        let mut attrs = Vec::new();
        let mut self_closing = false;
        let mut p = name_end;
        loop {
            p = skip_ws(bytes, p);
            let Some(&byte) = bytes.get(p) else { break };
            match byte {
                b'>' => {
                    p += 1;
                    break;
                }
                b'/' if bytes.get(p + 1) == Some(&b'>') => {
                    self_closing = true;
                    p += 2;
                    break;
                }
                b'/' => p += 1,
                _ => {
                    let key_start = p;
                    p += 1; // always consume the first byte so the loop makes progress
                    while p < bytes.len() && !is_delim(bytes[p]) {
                        p += 1;
                    }
                    let key = src[key_start..p].to_ascii_lowercase();

                    let after_key = skip_ws(bytes, p);
                    let mut value = String::new();
                    if bytes.get(after_key) == Some(&b'=') {
                        p = skip_ws(bytes, after_key + 1);
                        match bytes.get(p).copied() {
                            Some(quote @ (b'"' | b'\'')) => {
                                let vstart = p + 1;
                                let vend = bytes[vstart..]
                                    .iter()
                                    .position(|&c| c == quote)
                                    .map_or(bytes.len(), |i| vstart + i);
                                value = decode_entities(&src[vstart..vend]);
                                p = (vend + 1).min(bytes.len());
                            }
                            _ => {
                                let vstart = p;
                                while p < bytes.len() && !is_ws(bytes[p]) && bytes[p] != b'>' {
                                    p += 1;
                                }
                                value = decode_entities(&src[vstart..p]);
                            }
                        }
                    }
                    attrs.push((key, value));
                }
            }
        }

        self.pos = p;
        if RAW_TEXT.contains(&name.as_str()) {
            // HTML5 raw-text / RCDATA elements are never self-closing (`<script/>` does not close
            // itself) and end only at `</name` followed by ASCII whitespace, `>`, or `/`.
            self_closing = false;
            self.pos = find_raw_text_end_tag(&self.lower, p, &name).unwrap_or(src.len());
        }
        Markup::Token(Token::Open {
            name,
            attrs,
            self_closing,
        })
    }
}

/// Scans `lower` from `from` for an HTML5 raw-text closing tag `</{name}` followed
/// immediately by ASCII whitespace, `>`, or `/`.
fn find_raw_text_end_tag(lower: &str, from: usize, name: &str) -> Option<usize> {
    let needle = format!("</{name}");
    let bytes = lower.as_bytes();
    let mut cursor = from;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let match_pos = cursor + rel;
        let after = match_pos + needle.len();
        if let Some(&next) = bytes.get(after)
            && (is_ws(next) || next == b'>' || next == b'/')
        {
            return Some(match_pos);
        }
        cursor = match_pos + 2;
    }
    None
}

fn scan_name(bytes: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b':' | b'_'))
    {
        i += 1;
    }
    i
}

fn find_after(src: &str, from: usize, byte: u8) -> usize {
    src.as_bytes()[from..]
        .iter()
        .position(|&b| b == byte)
        .map_or(src.len(), |i| from + i + 1)
}

fn is_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

fn is_delim(byte: u8) -> bool {
    is_ws(byte) || matches!(byte, b'=' | b'>' | b'/')
}

fn skip_ws(bytes: &[u8], mut p: usize) -> usize {
    while p < bytes.len() && is_ws(bytes[p]) {
        p += 1;
    }
    p
}

/// Consumes tokens up to and including the matching close tag for `name`.
/// Fails closed: an unterminated element removes the rest of the document.
fn skip_element(tokens: &mut Tokenizer<'_>, name: &str) {
    let mut depth = 1usize;
    while let Some(token) = tokens.next_token() {
        match token {
            Token::Open {
                name: ref open,
                self_closing: false,
                ..
            } if open.as_str() == name => depth += 1,
            Token::Close(ref close) if close.as_str() == name => {
                depth -= 1;
                if depth == 0 {
                    return;
                }
            }
            _ => {}
        }
    }
}

/// Decodes the basic named entities plus numeric references. Unknown entities
/// are left literal.
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let window = &after.as_bytes()[..after.len().min(11)];
        if let Some(semi) = window.iter().position(|&b| b == b';') {
            if let Some(ch) = decode_entity(&after[..semi]) {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse::<u32>().ok()?,
            };
            char::from_u32(code)
        }
    }
}

// ---------------------------------------------------------------------------
// Emitter
// ---------------------------------------------------------------------------

struct Emitter {
    html: String,
    plain: String,
    open: Vec<String>,
    pending_space: bool,
    at_boundary: bool,
    allow_data_images: bool,
}

impl Emitter {
    fn new(allow_data_images: bool) -> Self {
        Self {
            html: String::new(),
            plain: String::new(),
            open: Vec::new(),
            pending_space: false,
            at_boundary: true,
            allow_data_images,
        }
    }

    fn in_pre(&self) -> bool {
        self.open.iter().any(|n| n.as_str() == "pre")
    }

    fn in_math(&self) -> bool {
        self.open.iter().any(|n| n.as_str() == "math")
    }

    fn text(&mut self, raw: &str) {
        self.plain.push_str(&decode_entities(raw));

        if self.in_pre() {
            push_escaped(&mut self.html, raw);
            if !raw.is_empty() {
                self.at_boundary = false;
            }
            return;
        }

        for ch in raw.chars() {
            if ch.is_ascii_whitespace() {
                self.pending_space = true;
                continue;
            }
            self.flush_space();
            if ch == '<' {
                self.html.push_str("&lt;");
            } else {
                self.html.push(ch);
            }
            self.at_boundary = false;
        }
    }

    /// Emits a single collapsed space if one is pending and the output is not at a block boundary.
    fn flush_space(&mut self) {
        if self.pending_space {
            self.pending_space = false;
            if !self.at_boundary && !self.html.ends_with(' ') {
                self.html.push(' ');
            }
        }
    }

    /// Starts a new block: drops pending/trailing spaces (outside `<pre>`).
    fn boundary(&mut self) {
        self.pending_space = false;
        if !self.in_pre() {
            while self.html.ends_with(' ') {
                self.html.pop();
            }
        }
        self.at_boundary = true;
    }

    fn plain_break_for(&mut self, name: &str) {
        if !INLINE.contains(&name) {
            self.plain.push(' ');
        }
    }

    fn open(&mut self, name: &str, attrs: &[(String, String)], self_closing: bool) {
        let block = !INLINE.contains(&name);
        let in_math = self.in_math();
        let keep = if in_math {
            MATHML_ALLOWED.contains(&name)
        } else {
            PRESERVED.contains(&name)
        };

        if block {
            self.plain.push(' ');
            self.boundary();
        }
        if !keep {
            return;
        }
        if !block {
            self.flush_space();
        }

        self.html.push('<');
        self.html.push_str(name);
        if !in_math {
            write_attrs(&mut self.html, name, attrs, self.allow_data_images);
        }
        self.html.push('>');

        if VOID.contains(&name) {
            if name == "img" {
                self.at_boundary = false;
            }
            return;
        }
        if self_closing {
            self.html.push_str("</");
            self.html.push_str(name);
            self.html.push('>');
        } else {
            self.open.push(name.to_string());
        }
    }

    fn close(&mut self, name: &str) {
        let block = !INLINE.contains(&name);
        if block {
            self.plain.push(' ');
            self.boundary();
        } else {
            self.flush_space();
        }

        // Close any still-open descendants first so the output stays well formed.
        if let Some(pos) = self.open.iter().rposition(|n| n.as_str() == name) {
            while self.open.len() > pos {
                if let Some(top) = self.open.pop() {
                    self.html.push_str("</");
                    self.html.push_str(&top);
                    self.html.push('>');
                }
            }
            if block {
                self.at_boundary = true;
            }
        }
    }

    fn finish(mut self) -> (String, String) {
        while let Some(top) = self.open.pop() {
            self.html.push_str("</");
            self.html.push_str(&top);
            self.html.push('>');
        }
        (self.html.trim().to_string(), self.plain)
    }
}

fn push_escaped(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if ch == '<' {
            out.push_str("&lt;");
        } else {
            out.push(ch);
        }
    }
}

fn write_attrs(out: &mut String, name: &str, attrs: &[(String, String)], allow_data_images: bool) {
    let mut written: Vec<&str> = Vec::new();
    for (key, value) in attrs {
        let key = key.as_str();
        if written.contains(&key) {
            continue;
        }
        let keep = match (name, key) {
            ("a", "href") => safe_href(value),
            ("img", "src") => safe_img_src(value, allow_data_images),
            ("img", "alt" | "title") => true,
            ("td" | "th", "colspan" | "rowspan") => is_small_integer(value),
            _ => false,
        };
        if keep {
            written.push(key);
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            for ch in value.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '"' => out.push_str("&quot;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
    }
}

/// Rejects script-capable schemes on `<a href>`. Browsers ignore ASCII whitespace and control
/// characters inside a scheme, so those are stripped before the check.
fn safe_href(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    !(normalized.starts_with("javascript:")
        || normalized.starts_with("vbscript:")
        || normalized.starts_with("data:"))
}

/// Permits only local/relative image paths or bounded (`<= 64 KiB`) base64-encoded raster
/// `data:image/{png,jpeg,gif,webp};base64,` URIs. Rejects external `http(s):`, protocol-relative
/// `//`, script schemes, SVG data URIs, and oversized data URIs.
fn safe_img_src(value: &str, allow_data_images: bool) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized: String = trimmed
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.starts_with("//")
        || normalized.starts_with("/\\")
        || normalized.starts_with('\\')
    {
        return false;
    }
    if normalized.starts_with("data:") {
        if !allow_data_images
            || value.len() > MAX_DATA_IMAGE_URI_BYTES
            || normalized.len() > MAX_DATA_IMAGE_URI_BYTES
        {
            return false;
        }
        const ALLOWED_DATA_PREFIXES: &[&str] = &[
            "data:image/png;base64,",
            "data:image/jpeg;base64,",
            "data:image/gif;base64,",
            "data:image/webp;base64,",
        ];
        return ALLOWED_DATA_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix) && normalized.len() > prefix.len());
    }
    let before_delim = normalized.split(['/', '?', '#']).next().unwrap_or("");
    !before_delim.contains(':')
}

fn is_small_integer(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4 && value.bytes().all(|b| b.is_ascii_digit())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(input: &str) -> String {
        distill_html(input).html
    }

    /// Builds a Wikipedia-style page: heavy head scripts, inline styles, site
    /// chrome, editor links, tracking attributes and comments around real prose.
    fn wiki_like_page(paragraphs: usize) -> String {
        let mut page = String::new();
        page.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">");
        page.push_str("<title>Rust (programming language) - Wikipedia</title>");
        page.push_str("<style>.mw-body{margin:0}.vector-menu{font-size:0.875em}.mw-parser-output p{margin:0.4em 0 0.5em 0}");
        for i in 0..80 {
            page.push_str(&format!(".mw-rule-{i}{{color:#{i:03x};padding:{i}px}}"));
        }
        page.push_str("</style>");
        page.push_str("<script>window.RLCONF={wgBreakFrames:false,wgPageName:\"Rust\"};");
        for i in 0..80 {
            page.push_str(&format!(
                "RLQ.push(function(){{mw.loader.implement('ext.{i}',[]);}});"
            ));
        }
        page.push_str("</script></head><body class=\"skin-vector mediawiki ltr\">");
        page.push_str("<div id=\"mw-page-base\" class=\"noprint\"></div>");
        page.push_str("<nav id=\"mw-panel\" class=\"vector-menu\"><ul>");
        for item in ["Main page", "Contents", "Random article", "Donate"] {
            page.push_str(&format!(
                "<li class=\"mw-list-item\" data-x=\"{item}\"><a href=\"/wiki/{item}\" title=\"{item}\">{item}</a></li>"
            ));
        }
        page.push_str("</ul></nav>");
        page.push_str("<div class=\"mw-body\" id=\"content\"><h1 id=\"firstHeading\" class=\"firstHeading\" data-x=\"1\">Rust</h1>");
        page.push_str(
            "<div class=\"infobox\" style=\"width:22em\"><table class=\"infobox-table\">\
             <tr><th colspan=\"2\" class=\"infobox-title\">Rust</th></tr>\
             <tr><td class=\"infobox-label\">Developer</td><td class=\"infobox-data\">The Rust Project</td></tr>\
             </table></div>",
        );
        for i in 0..paragraphs {
            page.push_str(&format!(
                "<!-- NewPP limit report {i} -->\n<div class=\"mw-parser-output\">\
                 <p class=\"para\" style=\"margin:0.5em 0\">Rust is a multi-paradigm systems language focused on \
                 <a href=\"/wiki/Memory_safety\" title=\"Memory safety\" class=\"mw-redirect\" data-mw=\"x\" onclick=\"track('link')\">memory safety</a>. \
                 <sup id=\"cite_ref-{i}\" class=\"reference\"><a href=\"#cite_note-{i}\">[{i}]</a></sup> \
                 <span class=\"mw-editsection\"><span class=\"mw-editsection-bracket\">[</span>\
                 <a href=\"/w/index.php?title=Rust&amp;action=edit&amp;section={i}\" title=\"Edit section\">edit</a>\
                 <span class=\"mw-editsection-bracket\">]</span></span></p></div>\n"
            ));
        }
        page.push_str("<aside class=\"sidebar\"><p>Related: Go, C++, Zig</p></aside>");
        page.push_str(
            "<footer id=\"footer\" class=\"mw-footer\"><ul><li>Privacy policy</li></ul></footer>",
        );
        page.push_str("<script async src=\"/load.php?modules=site\"></script></body></html>");
        page
    }

    #[test]
    fn strips_script_and_style_with_their_content() {
        let out = html(
            "<p>keep</p><script>alert('<p>nope</p>')</script><style>p { color: red; }</style><p>also</p>",
        );
        assert_eq!(out, "<p>keep</p><p>also</p>");
    }

    #[test]
    fn strips_script_and_style_case_insensitively() {
        let out = html(
            "<SCRIPT type=text/javascript>var x = 1 < 2;</SCRIPT><Style>body{}</Style><p>ok</p>",
        );
        assert_eq!(out, "<p>ok</p>");
    }

    #[test]
    fn strips_site_chrome_elements_with_their_content() {
        let out = html(
            "<nav><a href=\"/\">Home</a></nav><p>body</p><aside>Related</aside>\
             <footer>Corp</footer><form><input name=q>Search</form>\
             <noscript>Enable JS</noscript><iframe src=\"https://ads.example\">fallback</iframe><p>end</p>",
        );
        assert_eq!(out, "<p>body</p><p>end</p>");
    }

    #[test]
    fn strips_nested_blocked_elements_by_depth() {
        assert_eq!(
            html("<p>a</p><nav>x<nav>y</nav>z</nav><p>b</p>"),
            "<p>a</p><p>b</p>"
        );
    }

    #[test]
    fn unterminated_blocked_element_fails_closed() {
        assert_eq!(html("<p>a</p><nav>menu<p>lost</p>"), "<p>a</p>");
    }

    #[test]
    fn strips_html_comments() {
        assert_eq!(html("<p>a<!-- hidden <b>x</b> -->b</p>"), "<p>ab</p>");
        assert_eq!(html("<p>a</p><!--unterminated <p>x</p>"), "<p>a</p>");
    }

    #[test]
    fn drops_bloat_attributes() {
        let out = html(
            r#"<p class="lead" id="x" style="color:red" data-track="1" onclick="go()" role="note">Text</p>"#,
        );
        assert_eq!(out, "<p>Text</p>");
    }

    #[test]
    fn rejects_script_capable_hrefs() {
        let out = html(concat!(
            r#"<a href="javascript:alert(1)">a</a>"#,
            r#"<a href="JaVaScRiPt:alert(2)">b</a>"#,
            r#"<a href="java&#x09;script:alert(3)">c</a>"#,
            r#"<a href="&#106;avascript:alert(4)">d</a>"#,
            r#"<a href="  javascript:alert(5)">e</a>"#,
            r#"<a href="vbscript:msgbox">f</a>"#,
            r#"<a href="data:text/html,<script>x</script>">g</a>"#,
            r#"<a href="/wiki/Rust?x=1&amp;y=2">h</a>"#,
        ));
        assert_eq!(
            out,
            "<a>a</a><a>b</a><a>c</a><a>d</a><a>e</a><a>f</a><a>g</a>\
             <a href=\"/wiki/Rust?x=1&amp;y=2\">h</a>"
        );
    }

    #[test]
    fn preserves_headings_lists_and_tables_with_spans() {
        let input = "<h2 class=x>Title</h2><ul><li>one</li><li>two</li></ul>\
            <ol><li>first</li></ol>\
            <table class=\"t\"><thead><tr><th colspan=\"2\" style=\"x\">H</th></tr></thead>\
            <tbody><tr><td rowspan=\"3\" class=\"c\">A</td><td colspan=\"x\">B</td></tr></tbody></table>";
        assert_eq!(
            html(input),
            "<h2>Title</h2><ul><li>one</li><li>two</li></ul><ol><li>first</li></ol>\
             <table><thead><tr><th colspan=\"2\">H</th></tr></thead>\
             <tbody><tr><td rowspan=\"3\">A</td><td>B</td></tr></tbody></table>"
        );
    }

    #[test]
    fn preserves_images_with_safe_attributes_only() {
        let out = html(
            r#"<img src="/img/a.png" alt="Diagram of &quot;x&quot;" title="t" onerror="bad()" class="thumb" width="300"><img src="javascript:bad()" alt="z">"#,
        );
        assert_eq!(
            out,
            r#"<img src="/img/a.png" alt="Diagram of &quot;x&quot;" title="t"><img alt="z">"#
        );
    }

    #[test]
    fn preserves_pre_and_code_verbatim() {
        let input = "<p>Run:</p>\n<pre><code class=\"rust\">fn main() {\n    println!(\"hi\");\n\tdone();\n}</code></pre>\n<p>  after   </p>";
        let out = html(input);
        assert!(
            out.contains(
                "<pre><code>fn main() {\n    println!(\"hi\");\n\tdone();\n}</code></pre>"
            ),
            "{out}"
        );
        assert!(out.ends_with("<p>after</p>"), "{out}");
    }

    #[test]
    fn unwraps_unknown_wrappers_but_keeps_their_content() {
        assert_eq!(
            html("<div><span>one</span> <span class=\"x\">two</span></div>"),
            "one two"
        );
    }

    #[test]
    fn collapses_whitespace_outside_pre() {
        assert_eq!(
            html("<p>  a \n\t b  </p>\n\n\n<p>c</p>"),
            "<p>a b</p><p>c</p>"
        );
    }

    #[test]
    fn escapes_literal_less_than_in_text() {
        assert_eq!(
            html("<p>1 < 2 &amp; 3 > 2</p>"),
            "<p>1 &lt; 2 &amp; 3 > 2</p>"
        );
    }

    #[test]
    fn closes_unbalanced_preserved_tags() {
        assert_eq!(
            html("<ul><li>one<li>two</ul><p>tail"),
            "<ul><li>one<li>two</li></li></ul><p>tail</p>"
        );
    }

    #[test]
    fn document_wrappers_are_unwrapped() {
        assert_eq!(
            html("<html><head><title>T</title></head><body><p>x</p></body></html>"),
            "<p>x</p>"
        );
    }

    #[test]
    fn preserves_math_markup_with_attributes_stripped() {
        assert_eq!(
            html(
                r#"<p><math display="block" class="x"><mi>x</mi><mo>=</mo><mfrac><mn>1</mn><mn>2</mn></mfrac></math></p>"#
            ),
            "<p><math><mi>x</mi><mo>=</mo><mfrac><mn>1</mn><mn>2</mn></mfrac></math></p>"
        );
    }

    #[test]
    fn plain_text_decodes_entities_and_separates_blocks() {
        let out = distill_html(
            "<h1>Fish&amp;Chips</h1><p>Tom&#39;s &quot;best&quot;&nbsp;&lt;3</p><p>x</p>",
        );
        assert_eq!(out.plain_text, "Fish&Chips Tom's \"best\" <3 x");
        assert_eq!(out.word_count, 5);
    }

    #[test]
    fn plain_text_excludes_stripped_content() {
        let out = distill_html(
            "<nav>Menu items</nav><script>var a;</script><p>Real words here</p><!-- c -->",
        );
        assert_eq!(out.plain_text, "Real words here");
        assert_eq!(out.word_count, 3);
    }

    #[test]
    fn word_count_is_zero_for_empty_input() {
        let out = distill_html("   ");
        assert_eq!(out, DistilledHtml::default());
    }

    #[test]
    fn reduces_bloated_wikipedia_style_page_by_over_half() {
        let input = wiki_like_page(40);
        let out = distill_html(&input);

        assert!(
            out.html.len() * 2 < input.len(),
            "expected >50% reduction, got {} -> {}",
            input.len(),
            out.html.len()
        );
        assert!(out.html.starts_with("<h1>Rust</h1>"), "{}", out.html);
        assert!(
            out.html
                .contains("<a href=\"/wiki/Memory_safety\">memory safety</a>"),
            "{}",
            out.html
        );
        assert!(
            out.html
                .contains("<table><tr><th colspan=\"2\">Rust</th></tr>")
        );
        assert!(!out.html.contains("mw-editsection"));
        assert!(!out.html.contains("NewPP"));
        assert!(!out.html.contains("Related:"));
        assert!(!out.html.contains("Privacy policy"));
        assert!(!out.html.contains("RLCONF"));
        assert!(!out.html.contains("track("));
        assert!(
            out.plain_text
                .starts_with("Rust Rust Developer The Rust Project")
        );
        assert!(out.word_count > 40 * 5);
    }

    #[test]
    fn mathml_allowlist_neutralizes_mxss_tags_inside_mtext() {
        let out = html(
            r#"<math><mtext><textarea><img src=x onerror=alert(1)></textarea><plaintext>plain</plaintext><title>evil</title><img src="a.png"></mtext></math><p>safe</p>"#,
        );
        assert!(!out.contains("<textarea"), "{out}");
        assert!(!out.contains("<plaintext"), "{out}");
        assert!(!out.contains("<title"), "{out}");
        assert!(!out.contains("<img"), "{out}");
        assert!(!out.contains("onerror"), "{out}");
        assert!(out.contains("<p>safe</p>"), "{out}");
    }

    #[test]
    fn raw_text_end_tag_scanning_handles_fake_closers_and_self_closing_syntax() {
        let out = distill_html(
            r#"<p>before</p><script>var s="</script_x>"; var t="<script>";</script><p>middle</p><script/>leaked()</script><style/>body{color:red}</style><iframe/>x</iframe><title/>t</title><textarea/>ta</textarea><p>after</p>"#,
        );
        assert_eq!(out.html, "<p>before</p><p>middle</p><p>after</p>");
        assert_eq!(out.plain_text, "before middle after");
    }

    #[test]
    fn img_src_restricts_external_urls_and_bounds_raster_data_uris() {
        let tiny_png = "data:image/png;base64,iVBORw0KGgo=";
        let huge_png = format!("data:image/png;base64,{}", "A".repeat(70 * 1024));
        let input = format!(
            concat!(
                r#"<img src="https://tracker.example/pixel.gif" alt="ext">"#,
                r#"<img src="http://tracker.example/a.png" alt="http">"#,
                r#"<img src="//tracker.example/b.png" alt="proto-rel">"#,
                r#"<img src="/\tracker.example/p.gif" alt="slash-backslash">"#,
                r#"<img src="\\tracker.example/q.gif" alt="double-backslash">"#,
                r#"<img src="data:image/svg+xml;base64,PHN2Zz4=" alt="svg-data">"#,
                r#"<img src="{tiny_png}" alt="ok-data">"#,
                r#"<img src="{huge_png}" alt="too-big">"#,
                r#"<img src="images/diagram.svg" alt="rel">"#,
            ),
            tiny_png = tiny_png,
            huge_png = huge_png,
        );
        let out = html(&input);
        assert!(!out.contains("tracker.example"), "{out}");
        assert!(!out.contains("data:image/svg+xml"), "{out}");
        assert!(!out.contains("AAAA"), "{out}");
        assert!(out.contains(&format!("src=\"{tiny_png}\"")), "{out}");
        assert!(out.contains("src=\"images/diagram.svg\""), "{out}");

        // Text-tier mode drops data: URIs too while keeping alt text.
        let text_only = distill_html_with_data_images(&input, false).html;
        assert!(!text_only.contains("data:image/png"), "{text_only}");
        assert!(text_only.contains("alt=\"ok-data\""), "{text_only}");
    }
}
