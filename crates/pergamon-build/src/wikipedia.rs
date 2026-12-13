//! Wikimedia XML dump packager (`build wikipedia`, PGM-204).
//!
//! Streams a MediaWiki XML export (`<mediawiki><page>...`), keeps mainspace
//! articles, converts their wikitext into semantic HTML, and packs the result
//! through [`make_html_document`]. The reader holds one page at a time; the
//! pack writer buffers documents until it finishes.

use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use quick_xml::Reader;
use quick_xml::events::Event;

use pergamon_core::error::{PergamonError, Result};
use pergamon_core::pack::types::{DocType, DocumentInput, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{BuildOptions, BuildStats, make_html_document, slugify, unique_slug};

/// Inline tags that survive conversion (emitted without attributes).
const KEEP_TAGS: &[&str] = &[
    "b", "i", "em", "strong", "sup", "sub", "small", "u", "s", "code", "br",
];

/// Tags whose markup is dropped while their text content is kept.
const DROP_TAGS: &[&str] = &["span", "div", "p", "font", "center", "big", "nowiki"];

/// Behaviour switches that carry no rendered content.
const MAGIC_WORDS: &[&str] = &[
    "__NOTOC__",
    "__TOC__",
    "__FORCETOC__",
    "__NOEDITSECTION__",
    "__NOGALLERY__",
    "__NOCONTENTCONVERT__",
    "__NOTITLECONVERT__",
];

/// Streams a MediaWiki XML dump and writes its mainspace articles to a `.perg` pack.
///
/// Pages outside namespace 0, redirects, and pages whose wikitext is empty or
/// converts to no content are counted in [`BuildStats::skipped_files`]. Building
/// stops once `options.max_documents` articles have been packed.
///
/// # Errors
///
/// Returns an error if the dump cannot be opened, is malformed XML, or the pack
/// cannot be written.
pub fn build_wikipedia_pack(
    dump_path: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    let BuildOptions {
        solid_block,
        default_taxonomy,
        max_documents,
        ..
    } = options;
    let pack_id = meta.pack_id.clone();
    let language = meta.language.clone();

    let mut xml = Reader::from_reader(BufReader::new(File::open(dump_path)?));
    let mut writer = PackWriter::create(output_path, meta, solid_block)?;

    let mut seen_slugs = HashSet::new();
    let mut draft = PageDraft::default();
    let mut field: Option<Field> = None;
    let mut in_page = false;
    let mut packed = 0usize;
    let mut skipped = 0usize;
    let mut buf = Vec::new();

    loop {
        if max_documents.is_some_and(|max| packed >= max) {
            break;
        }
        match xml.read_event_into(&mut buf).map_err(xml_error)? {
            Event::Start(start) => match start.name().as_ref() {
                b"page" => {
                    in_page = true;
                    draft = PageDraft::default();
                }
                b"title" if in_page => {
                    draft.title.clear();
                    field = Some(Field::Title);
                }
                b"ns" if in_page => {
                    draft.ns.clear();
                    field = Some(Field::Ns);
                }
                b"text" if in_page => {
                    draft.text.clear();
                    field = Some(Field::Text);
                }
                b"redirect" if in_page => draft.redirect = true,
                _ => {}
            },
            Event::Empty(start) => {
                if in_page && start.name().as_ref() == b"redirect" {
                    draft.redirect = true;
                }
            }
            Event::Text(text) => {
                if let Some(current) = field {
                    let value = text.unescape().map_err(xml_error)?;
                    draft.push(current, &value);
                }
            }
            Event::CData(data) => {
                if let Some(current) = field {
                    let value = data.decode().map_err(xml_error)?;
                    draft.push(current, &value);
                }
            }
            Event::End(end) => match end.name().as_ref() {
                b"page" if in_page => {
                    in_page = false;
                    field = None;
                    let article = if draft.ns.trim() == "0" && !draft.redirect {
                        article_document(
                            &draft.title,
                            &draft.text,
                            &pack_id,
                            &language,
                            &default_taxonomy,
                            &mut seen_slugs,
                        )
                    } else {
                        None
                    };
                    match article {
                        Some(doc) => {
                            writer.add_document(doc);
                            packed += 1;
                        }
                        None => skipped += 1,
                    }
                }
                b"title" | b"ns" | b"text" => field = None,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    let meta = writer.finish()?;
    Ok(BuildStats {
        meta,
        blobs_stored: 0,
        blobs_dropped: 0,
        skipped_files: skipped,
    })
}

/// Converts MediaWiki wikitext into a semantic HTML fragment.
///
/// Returns `(html, categories)` where `categories` lists the names from every
/// `[[Category:...]]` link, in order of appearance. Those links are removed from
/// the body. Comments, `<ref>` notes, galleries, tables, and templates are dropped.
/// Internal links point at `/read/{pack_id}/{slug}`. The HTML is meant for
/// [`make_html_document`], which distills it and classifies the taxonomy.
#[must_use]
pub fn wikitext_to_html(wikitext: &str, pack_id: &str) -> (String, Vec<String>) {
    let mut text = strip_comments(wikitext);
    for element in ["ref", "references", "gallery", "imagemap"] {
        text = strip_xml_element(&text, element);
    }
    text = strip_balanced(&text, "{{", "}}", true);
    text = strip_balanced(&text, "{|", "|}", false);
    for &magic in MAGIC_WORDS {
        text = text.replace(magic, "");
    }
    let (text, categories) = extract_categories(&text);
    (render_blocks(&text, pack_id), categories)
}

/// Builds the document for one article, or `None` if it has no content after conversion.
fn article_document(
    title: &str,
    wikitext: &str,
    pack_id: &str,
    language: &str,
    default_taxonomy: &[String],
    seen_slugs: &mut HashSet<String>,
) -> Option<DocumentInput> {
    if wikitext.trim().is_empty() {
        return None;
    }
    let (html, categories) = wikitext_to_html(wikitext, pack_id);
    if html.is_empty() {
        return None;
    }
    let hints: Vec<&str> = categories.iter().map(String::as_str).collect();
    let slug = unique_slug(&slugify(title), seen_slugs);
    Some(make_html_document(
        slug,
        None,
        DocType::Article,
        title,
        None,
        None,
        None,
        language,
        &html,
        &hints,
        default_taxonomy,
        None,
    ))
}

#[derive(Default)]
struct PageDraft {
    title: String,
    ns: String,
    redirect: bool,
    text: String,
}

impl PageDraft {
    fn push(&mut self, field: Field, value: &str) {
        match field {
            Field::Title => self.title.push_str(value),
            Field::Ns => self.ns.push_str(value),
            Field::Text => self.text.push_str(value),
        }
    }
}

#[derive(Clone, Copy)]
enum Field {
    Title,
    Ns,
    Text,
}

fn xml_error(err: impl std::fmt::Display) -> PergamonError {
    PergamonError::InvalidPack(format!("malformed Wikimedia XML dump: {err}"))
}

// ---------------------------------------------------------------------------
// Wikitext pre-processing
// ---------------------------------------------------------------------------

/// Removes `<!-- ... -->` comments. An unterminated comment swallows the rest.
fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Removes `<name ...>...</name>` and self-closing `<name .../>` elements (case-insensitive).
fn strip_xml_element(input: &str, name: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find(&open) {
        let start = pos + rel;
        let after = start + open.len();
        let boundary = matches!(
            lower.as_bytes().get(after),
            Some(b' ' | b'>' | b'/' | b'\t' | b'\n')
        );
        if !boundary {
            out.push_str(&input[pos..after]);
            pos = after;
            continue;
        }
        let Some(gt_rel) = lower[after..].find('>') else {
            break;
        };
        let gt = after + gt_rel;
        out.push_str(&input[pos..start]);
        if lower.as_bytes()[gt - 1] == b'/' {
            pos = gt + 1;
            continue;
        }
        pos = match lower[gt + 1..].find(&close) {
            Some(end) => gt + 1 + end + close.len(),
            None => input.len(),
        };
    }
    out.push_str(&input[pos..]);
    out
}

/// Removes `open ... close` spans, honouring nesting. Unterminated spans are dropped.
///
/// With `triple_closer`, a stray extra `}` after a closing `}}` is consumed too,
/// so `{{{param}}}` leaves nothing behind.
fn strip_balanced(input: &str, open: &str, close: &str, triple_closer: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut depth = 0usize;

    loop {
        let next_open = rest.find(open);
        let next_close = rest.find(close);
        let (idx, is_open) = match (next_open, next_close) {
            (None, None) => break,
            (Some(o), None) => (o, true),
            (None, Some(c)) => (c, false),
            (Some(o), Some(c)) if o < c => (o, true),
            (Some(_), Some(c)) => (c, false),
        };

        if depth == 0 {
            if !is_open {
                // A stray closer outside any span is ordinary text.
                out.push_str(&rest[..idx + close.len()]);
                rest = &rest[idx + close.len()..];
                continue;
            }
            out.push_str(&rest[..idx]);
        }

        if is_open {
            depth += 1;
            rest = &rest[idx + open.len()..];
        } else {
            depth -= 1;
            rest = &rest[idx + close.len()..];
            if depth == 0 && triple_closer && rest.starts_with('}') {
                rest = &rest[1..];
            }
        }
    }

    if depth == 0 {
        out.push_str(rest);
    }
    out
}

/// Lifts `[[Category:...]]` links out of `text`, returning the remaining text and the category names.
fn extract_categories(text: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(text.len());
    let mut categories = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find("[[") {
        let Some(end) = find_link_end(rest, start) else {
            break;
        };
        out.push_str(&rest[..start]);
        match category_name(&rest[start + 2..end - 2]) {
            Some(name) => {
                if !categories.contains(&name) {
                    categories.push(name);
                }
            }
            None => out.push_str(&rest[start..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    (out, categories)
}

fn category_name(inner: &str) -> Option<String> {
    let target = split_top_level(inner, b'|').into_iter().next()?.trim();
    let (prefix, name) = target.split_at_checked(9)?;
    if !prefix.eq_ignore_ascii_case("category:") {
        return None;
    }
    let name = name.trim().replace('_', " ");
    (!name.is_empty()).then_some(name)
}

/// Given `s[start..]` beginning with `[[`, returns the index just past the matching `]]`.
fn find_link_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'[', b'[') => {
                depth += 1;
                i += 2;
            }
            (b']', b']') => {
                depth = depth.saturating_sub(1);
                i += 2;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Splits `s` on `sep` (an ASCII byte), ignoring separators inside `[[...]]`.
fn split_top_level(s: &str, sep: u8) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' && bytes.get(i + 1) == Some(&b'[') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b']' && bytes.get(i + 1) == Some(&b']') {
            depth = depth.saturating_sub(1);
            i += 2;
        } else if bytes[i] == sep && depth == 0 {
            parts.push(&s[last..i]);
            i += 1;
            last = i;
        } else {
            i += 1;
        }
    }
    parts.push(&s[last..]);
    parts
}

// ---------------------------------------------------------------------------
// Block-level rendering
// ---------------------------------------------------------------------------

fn render_blocks(text: &str, pack_id: &str) -> String {
    let mut out = String::new();
    let mut lists: Vec<u8> = Vec::new();
    let mut para: Vec<&str> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_paragraph(&mut out, &mut para, pack_id);
            close_lists(&mut out, &mut lists);
        } else if let Some((level, inner)) = parse_heading(trimmed) {
            flush_paragraph(&mut out, &mut para, pack_id);
            close_lists(&mut out, &mut lists);
            out.push_str(&format!(
                "<h{level}>{}</h{level}>\n",
                render_inline(&collapse_spaces(inner), pack_id)
            ));
        } else if is_rule(trimmed) {
            flush_paragraph(&mut out, &mut para, pack_id);
            close_lists(&mut out, &mut lists);
            out.push_str("<hr>\n");
        } else if let Some(marker_len) = list_marker_len(trimmed) {
            flush_paragraph(&mut out, &mut para, pack_id);
            let (marker, content) = trimmed.split_at(marker_len);
            open_list_item(&mut out, &mut lists, marker.as_bytes());
            out.push_str(&render_inline(&collapse_spaces(content), pack_id));
        } else {
            close_lists(&mut out, &mut lists);
            para.push(trimmed.trim_start_matches([':', ';']).trim_start());
        }
    }
    flush_paragraph(&mut out, &mut para, pack_id);
    close_lists(&mut out, &mut lists);
    out.trim_end().to_string()
}

/// Parses `== Heading ==` into `(2, "Heading")`. `===` maps to level 3, and so on, capped at 6.
fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let lead = line.bytes().take_while(|&b| b == b'=').count();
    let trail = line.bytes().rev().take_while(|&b| b == b'=').count();
    if lead < 2 || lead != trail || line.len() < 2 * lead + 1 {
        return None;
    }
    let inner = line[lead..line.len() - trail].trim();
    (!inner.is_empty()).then_some((lead.min(6), inner))
}

fn is_rule(line: &str) -> bool {
    line.len() >= 4 && line.bytes().all(|b| b == b'-')
}

/// Length of the leading run of `*` / `#` list markers, if any.
fn list_marker_len(line: &str) -> Option<usize> {
    let n = line
        .bytes()
        .take_while(|&b| matches!(b, b'*' | b'#'))
        .count();
    (n > 0).then_some(n)
}

fn flush_paragraph(out: &mut String, para: &mut Vec<&str>, pack_id: &str) {
    if para.is_empty() {
        return;
    }
    let joined = collapse_spaces(&para.join(" "));
    para.clear();
    let rendered = render_inline(&joined, pack_id);
    if !rendered.is_empty() {
        out.push_str(&format!("<p>{rendered}</p>\n"));
    }
}

fn list_tag(kind: u8) -> &'static str {
    if kind == b'#' { "ol" } else { "ul" }
}

/// Opens or continues list items so the open lists match `marker` (a run of `*`/`#`).
///
/// `stack` holds one entry per open list level; each level's `<li>` stays open
/// until the next sibling or the list's end.
fn open_list_item(out: &mut String, stack: &mut Vec<u8>, marker: &[u8]) {
    let depth = marker.len();
    let common = stack
        .iter()
        .zip(marker.iter())
        .take_while(|(a, b)| a == b)
        .count();

    close_lists_to(out, stack, common);
    if common == depth {
        out.push_str("</li><li>");
    } else {
        for &kind in &marker[common..] {
            out.push_str(&format!("<{}><li>", list_tag(kind)));
            stack.push(kind);
        }
    }
}

fn close_lists_to(out: &mut String, stack: &mut Vec<u8>, keep: usize) {
    while stack.len() > keep {
        if let Some(kind) = stack.pop() {
            out.push_str(&format!("</li></{}>", list_tag(kind)));
        }
    }
}

fn close_lists(out: &mut String, stack: &mut Vec<u8>) {
    close_lists_to(out, stack, 0);
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Inline rendering
// ---------------------------------------------------------------------------

#[derive(Default)]
struct InlineState {
    bold: bool,
    italic: bool,
}

/// Converts inline wikitext (links, emphasis, allowed tags, entities) to HTML.
/// Emphasis is closed at the end of each call, so every call's output is balanced.
fn render_inline(text: &str, pack_id: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 16);
    let mut state = InlineState::default();
    let mut run = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if !matches!(bytes[i], b'\'' | b'[' | b'<' | b'&' | b'>') {
            i += 1;
            continue;
        }
        out.push_str(&text[run..i]);
        i = match bytes[i] {
            b'\'' => apostrophes(text, i, &mut state, &mut out),
            b'[' => bracket(text, i, pack_id, &mut out),
            b'<' => markup(text, i, &mut out),
            b'&' => entity(text, i, &mut out),
            _ => {
                out.push_str("&gt;");
                i + 1
            }
        };
        run = i;
    }
    out.push_str(&text[run..]);

    if state.italic {
        out.push_str("</em>");
    }
    if state.bold {
        out.push_str("</strong>");
    }
    out
}

/// Handles a run of `'` characters: 2 toggles italic, 3 toggles bold, 5 toggles both.
fn apostrophes(text: &str, i: usize, state: &mut InlineState, out: &mut String) -> usize {
    let run = text.as_bytes()[i..]
        .iter()
        .take_while(|&&b| b == b'\'')
        .count();
    match run {
        1 => out.push('\''),
        2 => toggle_italic(state, out),
        3 => toggle_bold(state, out),
        4 => {
            out.push('\'');
            toggle_bold(state, out);
        }
        _ => {
            for _ in 0..run - 5 {
                out.push('\'');
            }
            if state.bold && state.italic {
                out.push_str("</em></strong>");
                state.bold = false;
                state.italic = false;
            } else if !state.bold && !state.italic {
                out.push_str("<strong><em>");
                state.bold = true;
                state.italic = true;
            } else {
                toggle_bold(state, out);
                toggle_italic(state, out);
            }
        }
    }
    i + run
}

fn toggle_bold(state: &mut InlineState, out: &mut String) {
    out.push_str(if state.bold { "</strong>" } else { "<strong>" });
    state.bold = !state.bold;
}

fn toggle_italic(state: &mut InlineState, out: &mut String) {
    out.push_str(if state.italic { "</em>" } else { "<em>" });
    state.italic = !state.italic;
}

/// Handles `[[wikilink]]` and `[http(s)://url label]`. Other `[` characters are literal.
fn bracket(text: &str, i: usize, pack_id: &str, out: &mut String) -> usize {
    let rest = &text[i..];
    if rest.starts_with("[[") {
        if let Some(end) = find_link_end(text, i) {
            out.push_str(&render_wikilink(&text[i + 2..end - 2], pack_id));
            return end;
        }
        out.push_str("[[");
        return i + 2;
    }

    let body = &rest[1..];
    if body.starts_with("http://") || body.starts_with("https://") {
        if let Some(close) = body.find(']') {
            let inner = &body[..close];
            let (url, label) = match inner.split_once(char::is_whitespace) {
                Some((url, label)) => (url, label.trim()),
                None => (inner, ""),
            };
            let label = if label.is_empty() { url } else { label };
            out.push_str(&format!(
                "<a href=\"{}\">{}</a>",
                escape_attr(url),
                render_inline(label, pack_id)
            ));
            return i + 1 + close + 1;
        }
    }

    out.push('[');
    i + 1
}

/// Renders the inside of a `[[...]]` link.
///
/// Category links are removed earlier. `File:`/`Image:`/`Media:` links keep only
/// their caption. Links to non-article namespaces keep their label as plain text.
fn render_wikilink(inner: &str, pack_id: &str) -> String {
    let segments = split_top_level(inner, b'|');
    let target = segments[0].trim();
    let lower = target.to_ascii_lowercase();

    if lower.starts_with("file:") || lower.starts_with("image:") || lower.starts_with("media:") {
        let caption = segments[1..]
            .iter()
            .rev()
            .map(|segment| segment.trim())
            .find(|segment| !segment.is_empty() && !is_media_option(segment));
        return caption.map_or_else(String::new, |c| render_inline(c, pack_id));
    }

    let label = match segments.get(1).map(|s| s.trim()) {
        Some(explicit) if !explicit.is_empty() => explicit.to_string(),
        Some(_) => strip_disambiguation(target).to_string(),
        None => target.to_string(),
    };

    let base = target
        .split('#')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches(':')
        .trim();
    if base.is_empty() {
        return render_inline(&label, pack_id);
    }

    let namespace = base.split_once(':').map(|(ns, _)| ns.to_ascii_lowercase());
    if matches!(
        namespace.as_deref(),
        Some(
            "special"
                | "wikipedia"
                | "wp"
                | "help"
                | "portal"
                | "template"
                | "draft"
                | "talk"
                | "user"
                | "category"
                | "project"
        )
    ) {
        return render_inline(&label, pack_id);
    }

    let href = format!("/read/{pack_id}/{}", slugify(base));
    format!(
        "<a href=\"{}\">{}</a>",
        escape_attr(&href),
        render_inline(&label, pack_id)
    )
}

/// Returns `true` for media-markup options such as `thumb`, `left`, `200px`, or `alt=...`.
fn is_media_option(segment: &str) -> bool {
    const WORDS: &[&str] = &[
        "thumb",
        "thumbnail",
        "frame",
        "frameless",
        "border",
        "left",
        "right",
        "center",
        "centre",
        "none",
        "baseline",
        "middle",
        "sub",
        "super",
        "top",
        "bottom",
        "text-top",
        "text-bottom",
    ];
    let lower = segment.to_ascii_lowercase();
    WORDS.contains(&lower.as_str())
        || lower.ends_with("px")
        || lower.starts_with("upright")
        || lower.contains('=')
}

/// Strips a trailing disambiguation, so `[[Fleming (scientist)|]]` displays as `Fleming`.
fn strip_disambiguation(target: &str) -> &str {
    if let Some(stripped) = target.strip_suffix(')') {
        if let Some(idx) = stripped.rfind(" (") {
            return stripped[..idx].trim_end();
        }
    }
    target
}

/// Handles `<tag>` / `</tag>` markup. Allowed tags pass through bare; known wrappers are dropped.
/// Anything else is escaped as text.
fn markup(text: &str, i: usize, out: &mut String) -> usize {
    let rest = &text[i..];
    let closing = rest.starts_with("</");
    let name_start = if closing { 2 } else { 1 };
    let name_end = name_start
        + rest[name_start..]
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
    let name = rest[name_start..name_end].to_ascii_lowercase();
    let known = KEEP_TAGS.contains(&name.as_str()) || DROP_TAGS.contains(&name.as_str());

    match rest[name_end..].find('>').map(|gt| name_end + gt) {
        Some(gt) if known => {
            let tail = rest[name_end..gt].trim();
            if name == "br" {
                if !closing {
                    out.push_str("<br>");
                }
            } else if KEEP_TAGS.contains(&name.as_str()) {
                if closing {
                    out.push_str(&format!("</{name}>"));
                } else if !tail.ends_with('/') {
                    out.push_str(&format!("<{name}>"));
                }
            }
            i + gt + 1
        }
        _ => {
            out.push_str("&lt;");
            i + 1
        }
    }
}

/// Keeps well-formed entity references (`&amp;`, `&#160;`, `&#x2014;`) and escapes any other `&`.
fn entity(text: &str, i: usize, out: &mut String) -> usize {
    let rest = &text[i + 1..];
    if let Some(semi) = rest.find(';').filter(|&s| s <= 10) {
        let body = &rest[..semi];
        if is_entity_body(body) {
            out.push('&');
            out.push_str(body);
            out.push(';');
            return i + 1 + semi + 1;
        }
    }
    out.push_str("&amp;");
    i + 1
}

fn is_entity_body(body: &str) -> bool {
    if body.is_empty() {
        return false;
    }
    match body.strip_prefix('#') {
        Some(num) => match num.strip_prefix(['x', 'X']) {
            Some(hex) => !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            None => !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()),
        },
        None => body.bytes().all(|b| b.is_ascii_alphanumeric()),
    }
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::MediaTier;
    use pergamon_core::pack::verify::verify_pack;

    use super::*;

    const PACK_ID: &str = "field-pack";

    fn html(wikitext: &str) -> String {
        wikitext_to_html(wikitext, PACK_ID).0
    }

    #[test]
    fn headings_map_to_h2_through_h4() {
        assert_eq!(
            html("== Uses ==\nText\n=== Dosage ===\nMore\n==== Notes ====\nEnd"),
            "<h2>Uses</h2>\n<p>Text</p>\n<h3>Dosage</h3>\n<p>More</p>\n<h4>Notes</h4>\n<p>End</p>"
        );
    }

    #[test]
    fn nested_templates_are_removed_entirely() {
        assert_eq!(
            html("Lead {{Infobox drug|name={{nowrap|Penicillin}}|x=1}} text {{cite|a}} end."),
            "<p>Lead text end.</p>"
        );
        assert_eq!(html("x{{a|{{b|{{c}}}}}}y"), "<p>xy</p>");
        assert_eq!(html("a{{{param|default}}}b"), "<p>ab</p>");
    }

    #[test]
    fn unbalanced_template_is_dropped_and_stray_closer_kept() {
        assert_eq!(html("text {{unclosed and more"), "<p>text</p>");
        assert_eq!(html("a }} b"), "<p>a }} b</p>");
    }

    #[test]
    fn category_links_are_extracted_and_removed() {
        let (out, categories) = wikitext_to_html(
            "Penicillin is an antibiotic.\n\n[[Category:Medicine]]\n[[category:Antibiotics|sort key]]\n[[Category:Foo_Bar]]",
            PACK_ID,
        );
        assert_eq!(out, "<p>Penicillin is an antibiotic.</p>");
        assert_eq!(categories, vec!["Medicine", "Antibiotics", "Foo Bar"]);
    }

    #[test]
    fn wikilinks_rewrite_to_read_routes() {
        assert_eq!(
            html("See [[Penicillin|penicillin G]] and [[Solar water disinfection]]."),
            "<p>See <a href=\"/read/field-pack/penicillin\">penicillin G</a> and \
             <a href=\"/read/field-pack/solar-water-disinfection\">Solar water disinfection</a>.</p>"
        );
    }

    #[test]
    fn pipe_trick_drops_disambiguation_and_files_keep_caption() {
        assert_eq!(
            html(
                "[[Fleming (scientist)|]] met [[File:Mold.jpg|thumb|220px|A [[Penicillium]] colony]]"
            ),
            "<p><a href=\"/read/field-pack/fleming-scientist\">Fleming</a> met A \
             <a href=\"/read/field-pack/penicillium\">Penicillium</a> colony</p>"
        );
        assert_eq!(html("[[Image:Lab.png|thumb]]"), "");
    }

    #[test]
    fn lists_nest_and_switch_types() {
        assert_eq!(
            html("* one\n* two\n** nested\n* three\n# first\n# second"),
            "<ul><li>one</li><li>two<ul><li>nested</li></ul></li><li>three</li></ul>\
             <ol><li>first</li><li>second</li></ol>"
        );
    }

    #[test]
    fn bold_and_italic_convert_to_strong_and_em() {
        assert_eq!(
            html("'''Penicillin''' is an ''antibiotic'' and '''''both'''''. Fleming's note."),
            "<p><strong>Penicillin</strong> is an <em>antibiotic</em> and \
             <strong><em>both</em></strong>. Fleming's note.</p>"
        );
    }

    #[test]
    fn external_links_are_rewritten_and_unsafe_brackets_stay_literal() {
        assert_eq!(
            html(
                "See [https://example.org/history History of penicillin] and [http://x.test] and [javascript:alert(1) bad]."
            ),
            "<p>See <a href=\"https://example.org/history\">History of penicillin</a> and \
             <a href=\"http://x.test\">http://x.test</a> and [javascript:alert(1) bad].</p>"
        );
    }

    #[test]
    fn comments_and_ref_notes_are_removed() {
        assert_eq!(
            html(
                "Text<!-- hidden [[Category:Nope]] -->here<ref name=a>Source {{cite}}</ref><ref name=b/> end"
            ),
            "<p>Texthere end</p>"
        );
        let (_, categories) = wikitext_to_html("<!-- [[Category:Nope]] -->x", PACK_ID);
        assert!(categories.is_empty());
    }

    #[test]
    fn paragraphs_split_on_blank_lines_and_lines_join() {
        assert_eq!(
            html("First line\nstill first.\n\nSecond."),
            "<p>First line still first.</p>\n<p>Second.</p>"
        );
    }

    #[test]
    fn tables_galleries_and_magic_words_are_dropped() {
        assert_eq!(
            html(
                "__NOTOC__\n{| class=\"wikitable\"\n|a\n|}\n<gallery>\nFile:a.jpg|cap\n</gallery>\nAfter table."
            ),
            "<p>After table.</p>"
        );
    }

    #[test]
    fn literal_angle_brackets_and_entities_are_escaped_or_kept() {
        assert_eq!(
            html("1 < 2 & 3 &amp; 4 &nbsp;x"),
            "<p>1 &lt; 2 &amp; 3 &amp; 4 &nbsp;x</p>"
        );
    }

    #[test]
    fn non_ascii_text_survives_conversion() {
        let out = html("Ümlaut '''ß''' [[Zürich|Zürich]]");
        assert!(out.contains("Ümlaut"), "{out}");
        assert!(out.contains("<strong>ß</strong>"), "{out}");
        assert!(out.contains("href=\"/read/field-pack/z-rich\""), "{out}");
    }

    #[test]
    fn category_hints_feed_taxonomy() {
        let body = "Clear PET bottles filled with water are left in direct sunlight for six hours.";
        let mut seen = HashSet::new();
        let with_category = article_document(
            "Solar Water Disinfection",
            &format!("{body}\n[[Category:Agriculture]]"),
            PACK_ID,
            "en",
            &[],
            &mut seen,
        )
        .expect("article has content");
        assert!(
            with_category.taxonomy.contains(&"agriculture".to_string()),
            "{:?}",
            with_category.taxonomy
        );

        let without_category = article_document(
            "Solar Water Disinfection",
            body,
            PACK_ID,
            "en",
            &[],
            &mut seen,
        )
        .expect("article has content");
        assert!(
            !without_category
                .taxonomy
                .contains(&"agriculture".to_string()),
            "{:?}",
            without_category.taxonomy
        );
    }

    struct RemoveOnDrop(PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pergamon-wiki-{name}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn meta_input() -> PackMetaInput {
        PackMetaInput {
            pack_id: PACK_ID.to_string(),
            title: "Field Wikipedia".to_string(),
            description: "Test extract".to_string(),
            source_url: "https://en.wikipedia.org".to_string(),
            license: "CC-BY-SA-4.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_string(),
        }
    }

    const DUMP_FIXTURE: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.11/" version="0.11" xml:lang="en">
  <siteinfo>
    <sitename>Wikipedia</sitename>
    <dbname>enwiki</dbname>
    <generator>MediaWiki 1.44.0</generator>
    <case>first-letter</case>
    <namespaces>
      <namespace key="0" case="first-letter" />
      <namespace key="1" case="first-letter">Talk</namespace>
      <namespace key="10" case="first-letter">Template</namespace>
    </namespaces>
  </siteinfo>
  <page>
    <title>Penicillin</title>
    <ns>0</ns>
    <id>1</id>
    <revision>
      <id>100</id>
      <timestamp>2026-01-01T00:00:00Z</timestamp>
      <contributor><username>Editor</username><id>7</id></contributor>
      <comment>old revision</comment>
      <model>wikitext</model>
      <format>text/x-wiki</format>
      <text xml:space="preserve">{{Short description|Group of antibiotics}}
{{Infobox drug|name=Penicillin|class={{nowrap|Antibiotic}}}}
'''Penicillin''' is a group of [[antibiotic]]s derived from [[Penicillium]] fungi.&lt;ref&gt;Fleming 1929&lt;/ref&gt; It was discovered in 1928 by [[Alexander Fleming|Fleming]].&lt;!-- do not remove --&gt;

== Discovery ==
Alexander Fleming noticed that a mold killed bacteria on a culture plate.

=== Clinical use ===
* Treats [[bacterial infection]]s
** Including [[pneumonia]]
* Requires a [[medical prescription|prescription]] in many countries

[[File:Penicillium chrysogenum.jpg|thumb|A [[Penicillium]] colony]]
[https://example.org/history History of penicillin]

[[Category:Medicine]]
[[Category:Antibiotics|sort key]]
</text>
    </revision>
  </page>
  <page>
    <title>Talk:Penicillin</title>
    <ns>1</ns>
    <id>2</id>
    <revision>
      <id>101</id>
      <text xml:space="preserve">Discussion about penicillin dosage in children.</text>
    </revision>
  </page>
  <page>
    <title>Penicillin G</title>
    <ns>0</ns>
    <id>3</id>
    <redirect title="Penicillin" />
    <revision>
      <id>102</id>
      <text xml:space="preserve">#REDIRECT [[Penicillin]]</text>
    </revision>
  </page>
  <page>
    <title>Template:Infobox drug</title>
    <ns>10</ns>
    <id>4</id>
    <revision>
      <id>103</id>
      <text xml:space="preserve"><includeonly>{{{name}}}</includeonly></text>
    </revision>
  </page>
  <page>
    <title>Solar Water Disinfection</title>
    <ns>0</ns>
    <id>5</id>
    <revision>
      <id>104</id>
      <text xml:space="preserve">'''Solar water disinfection''' (SODIS) is a low-cost method of [[water treatment|treating water]] using sunlight.

== Method ==
Clear [[PET]] bottles filled with water are left in direct sunlight for six hours. Ultraviolet radiation inactivates pathogens.

== See also ==
* [[Penicillin]]
* [[Water purification]]

[[Category:Agriculture]]
[[Category:Water supply]]
</text>
    </revision>
  </page>
</mediawiki>
"##;

    #[test]
    fn builds_verifiable_pack_from_multi_page_dump() {
        let dump = RemoveOnDrop(temp_path("dump.xml"));
        let pack = RemoveOnDrop(temp_path("pack.perg"));
        std::fs::write(&dump.0, DUMP_FIXTURE).expect("write dump fixture");

        let stats = build_wikipedia_pack(&dump.0, &pack.0, meta_input(), BuildOptions::default())
            .expect("build wikipedia pack");
        assert_eq!(stats.skipped_files, 3);
        assert_eq!(stats.meta.document_count, 2);

        let report = verify_pack(&pack.0).expect("verify pack");
        assert!(report.is_ok(), "{:?}", report.errors);

        let reader = PackReader::open(&pack.0, 4096, 4).expect("open pack");
        for slug in ["talk-penicillin", "penicillin-g", "template-infobox-drug"] {
            assert!(
                reader.get_document_by_slug(slug).is_err(),
                "{slug} must not be packed"
            );
        }

        let penicillin = reader
            .get_document_by_slug("penicillin")
            .expect("penicillin article");
        assert_eq!(penicillin.title, "Penicillin");
        let body = String::from_utf8(
            reader
                .read_document_body(&penicillin)
                .expect("penicillin body"),
        )
        .expect("utf8 body");
        assert!(
            body.contains("href=\"/read/field-pack/antibiotic\""),
            "{body}"
        );
        assert!(
            body.contains("href=\"/read/field-pack/penicillium\""),
            "{body}"
        );
        assert!(
            body.contains("<h2 id=\"discovery\">Discovery</h2>"),
            "{body}"
        );
        assert!(!body.contains("Infobox"), "{body}");
        assert!(!body.contains("Fleming 1929"), "{body}");
        assert!(!body.contains("do not remove"), "{body}");
        assert!(!body.contains("Category"), "{body}");

        let antibiotic_hits: Vec<String> = reader
            .search_fts("antibiotic", 10)
            .expect("search antibiotic")
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        assert!(
            antibiotic_hits.contains(&"penicillin".to_string()),
            "{antibiotic_hits:?}"
        );

        let sunlight_hits: Vec<String> = reader
            .search_fts("sunlight", 10)
            .expect("search sunlight")
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        assert!(
            sunlight_hits.contains(&"solar-water-disinfection".to_string()),
            "{sunlight_hits:?}"
        );

        assert!(
            reader
                .search_fts("dosage", 10)
                .expect("search dosage")
                .is_empty(),
            "talk page text must not be indexed"
        );

        let medicine_hits: Vec<String> = reader
            .search_fts("tags:medicine", 10)
            .expect("search medicine tag")
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        assert!(
            medicine_hits.contains(&"penicillin".to_string()),
            "{medicine_hits:?}"
        );

        let agriculture_hits: Vec<String> = reader
            .search_fts("tags:agriculture", 10)
            .expect("search agriculture tag")
            .into_iter()
            .map(|hit| hit.slug)
            .collect();
        assert!(
            agriculture_hits.contains(&"solar-water-disinfection".to_string()),
            "{agriculture_hits:?}"
        );
    }

    #[test]
    fn stops_once_max_documents_is_reached() {
        let dump = RemoveOnDrop(temp_path("limit-dump.xml"));
        let pack = RemoveOnDrop(temp_path("limit-pack.perg"));
        std::fs::write(&dump.0, DUMP_FIXTURE).expect("write dump fixture");

        let options = BuildOptions {
            max_documents: Some(1),
            ..BuildOptions::default()
        };
        let stats = build_wikipedia_pack(&dump.0, &pack.0, meta_input(), options)
            .expect("build limited pack");
        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.skipped_files, 0);
    }
}
