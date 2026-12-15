//! Pure-Rust, deterministic, zero-LLM extractors for hybrid per-pack FTS5 indexing.
//!
//! Full document bodies are always stored unmodified in `solid_blocks`; only the
//! `fts_documents.body_text` column is reduced when [`IndexMode::Keywords`] or
//! [`IndexMode::Metadata`] is active.

use std::collections::{HashMap, HashSet};

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::pack::types::{ContentFormat, IndexMode};

/// Default number of high-salience body terms retained in [`IndexMode::Keywords`].
pub const DEFAULT_KEYWORDS_TOP_K: usize = 64;

/// Default number of theme keywords retained in [`IndexMode::Metadata`].
pub const DEFAULT_METADATA_TOP_K: usize = 24;

/// Maximum byte length of a generic `<td>` or Markdown table cell retained as key-value text.
const MAX_TABLE_CELL_BYTES: usize = 160;

/// Maximum byte length of a `<th>` header cell retained as key-value text.
const MAX_TH_CELL_BYTES: usize = 200;

/// Sorted ASCII English stopword list for binary search.
const STOPWORDS: &[&str] = &[
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "also",
    "although",
    "among",
    "and",
    "another",
    "any",
    "are",
    "around",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "can",
    "could",
    "did",
    "does",
    "doing",
    "done",
    "down",
    "during",
    "each",
    "either",
    "else",
    "etc",
    "even",
    "ever",
    "every",
    "few",
    "first",
    "for",
    "from",
    "further",
    "get",
    "got",
    "had",
    "has",
    "have",
    "having",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "however",
    "into",
    "its",
    "itself",
    "just",
    "like",
    "made",
    "make",
    "many",
    "may",
    "might",
    "more",
    "most",
    "much",
    "must",
    "neither",
    "new",
    "nor",
    "not",
    "now",
    "off",
    "often",
    "once",
    "one",
    "only",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "per",
    "same",
    "second",
    "see",
    "several",
    "she",
    "should",
    "since",
    "some",
    "still",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "third",
    "this",
    "those",
    "though",
    "through",
    "time",
    "too",
    "two",
    "under",
    "until",
    "upon",
    "use",
    "used",
    "using",
    "very",
    "via",
    "was",
    "way",
    "well",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "within",
    "without",
    "would",
    "year",
    "years",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

#[derive(Default)]
struct ExtractedStructure {
    headings: Vec<String>,
    bolds: Vec<String>,
    table_cells: Vec<String>,
    plain_text: String,
}

/// Builds the reduced (or full) FTS5 `body_text` string for a document under `mode`.
///
/// - [`IndexMode::Full`] returns `plain_body.to_owned()` unchanged.
/// - [`IndexMode::Keywords`] extracts headings, bold spans, infobox/table key-value cells,
///   taxonomy labels, and top-K high-salience terms.
/// - [`IndexMode::Metadata`] extracts title, author/source metadata, taxonomy tags, chapter
///   headings, and top-K theme keywords.
#[must_use]
pub fn build_fts_body_for_mode(
    mode: IndexMode,
    title: &str,
    raw_body: &str,
    plain_body: &str,
    format: ContentFormat,
    taxonomy: &[String],
    author_or_meta: Option<&str>,
) -> String {
    match mode {
        IndexMode::Full => plain_body.to_owned(),
        IndexMode::Keywords => {
            extract_keywords_fts_body(title, raw_body, format, taxonomy, DEFAULT_KEYWORDS_TOP_K)
        }
        IndexMode::Metadata => extract_metadata_fts_body(
            title,
            raw_body,
            format,
            taxonomy,
            author_or_meta,
            DEFAULT_METADATA_TOP_K,
        ),
    }
}

/// Extracts a keyword-focused FTS5 body from `raw_body`, keeping headings (`h1`/`h2`/`h3`),
/// bolded terms (`<strong>`/`<b>` or `**bold**`), infobox/table key-value text, taxonomy
/// slugs/labels, and `top_k` high-salience body terms.
#[must_use]
pub fn extract_keywords_fts_body(
    title: &str,
    raw_body: &str,
    format: ContentFormat,
    taxonomy: &[String],
    top_k: usize,
) -> String {
    let structure = extract_structure(raw_body, format);
    let top_terms = extract_top_k_terms(&structure.plain_text, top_k);

    let mut segments = Vec::new();
    let mut seen = HashSet::new();

    push_unique_segment(&mut segments, &mut seen, title);
    for tag in taxonomy {
        push_unique_segment(&mut segments, &mut seen, tag);
    }
    for h in structure.headings {
        push_unique_segment(&mut segments, &mut seen, &h);
    }
    for b in structure.bolds {
        push_unique_segment(&mut segments, &mut seen, &b);
    }
    for cell in structure.table_cells {
        push_unique_segment(&mut segments, &mut seen, &cell);
    }
    for term in top_terms {
        push_unique_segment(&mut segments, &mut seen, &term);
    }

    segments.join(" ")
}

/// Extracts a metadata-focused FTS5 body from `raw_body`, keeping title, optional author/source
/// metadata, taxonomy tags, `h1`/`h2`/`h3` chapter headings, and `top_k` theme keywords.
#[must_use]
pub fn extract_metadata_fts_body(
    title: &str,
    raw_body: &str,
    format: ContentFormat,
    taxonomy: &[String],
    author_or_meta: Option<&str>,
    top_k: usize,
) -> String {
    let structure = extract_structure(raw_body, format);
    let top_terms = extract_top_k_terms(&structure.plain_text, top_k);

    let mut segments = Vec::new();
    let mut seen = HashSet::new();

    push_unique_segment(&mut segments, &mut seen, title);
    if let Some(meta) = author_or_meta {
        push_unique_segment(&mut segments, &mut seen, meta);
    }
    for tag in taxonomy {
        push_unique_segment(&mut segments, &mut seen, tag);
    }
    for h in structure.headings {
        push_unique_segment(&mut segments, &mut seen, &h);
    }
    for term in top_terms {
        push_unique_segment(&mut segments, &mut seen, &term);
    }

    segments.join(" ")
}

fn extract_structure(raw_body: &str, format: ContentFormat) -> ExtractedStructure {
    if raw_body.is_empty() {
        return ExtractedStructure::default();
    }
    match format {
        ContentFormat::Html | ContentFormat::PdfRef | ContentFormat::VideoRef => {
            extract_html_structure(raw_body)
        }
        ContentFormat::Markdown => extract_markdown_structure(raw_body),
    }
}

fn push_unique_segment(segments: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    let normalized = collapse_whitespace(raw);
    if normalized.is_empty() {
        return;
    }
    let key = normalized.to_ascii_lowercase();
    if seen.insert(key) {
        segments.push(normalized);
    }
}

fn is_stopword(token: &str) -> bool {
    STOPWORDS.binary_search(&token).is_ok()
}

/// Extracts the top `top_k` high-salience terms from `plain_text` deterministically.
fn extract_top_k_terms(plain_text: &str, top_k: usize) -> Vec<String> {
    if top_k == 0 || plain_text.is_empty() {
        return Vec::new();
    }

    let mut counts: HashMap<String, (u32, bool)> = HashMap::new();
    let mut start: Option<usize> = None;

    for (idx, ch) in plain_text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            record_token(&plain_text[s..idx], &mut counts);
        }
    }
    if let Some(s) = start {
        record_token(&plain_text[s..], &mut counts);
    }

    struct ScoredTerm {
        token: String,
        score: f64,
    }

    let mut scored: Vec<ScoredTerm> = counts
        .into_iter()
        .map(|(token, (tf, has_upper))| {
            let char_len = token.chars().count();
            let contains_digit = token.bytes().any(|b| b.is_ascii_digit());
            let mut salience_weight = 1.0_f64;
            if char_len >= 7 {
                salience_weight += 0.35;
            }
            if char_len >= 10 {
                salience_weight += 0.35;
            }
            if contains_digit {
                salience_weight += 0.6;
            }
            if has_upper {
                salience_weight += 0.35;
            }
            ScoredTerm {
                token,
                score: f64::from(tf) * salience_weight,
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.token.cmp(&b.token))
    });
    scored.truncate(top_k);
    scored.into_iter().map(|s| s.token).collect()
}

fn record_token(raw_token: &str, counts: &mut HashMap<String, (u32, bool)>) {
    let has_upper = raw_token.chars().any(char::is_uppercase);
    let token = raw_token.to_lowercase();
    let contains_digit = token.bytes().any(|b| b.is_ascii_digit());
    let char_len = token.chars().count();

    if char_len < 3 && !contains_digit {
        return;
    }
    if is_stopword(&token) {
        return;
    }

    let entry = counts.entry(token).or_insert((0, false));
    entry.0 = entry.0.saturating_add(1);
    entry.1 |= has_upper;
}

fn extract_html_structure(html: &str) -> ExtractedStructure {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = ExtractedStructure {
        plain_text: String::with_capacity(len),
        ..ExtractedStructure::default()
    };

    let mut heading_depth: usize = 0;
    let mut heading_buf = String::new();
    let mut bold_depth: usize = 0;
    let mut bold_buf = String::new();
    let mut th_depth: usize = 0;
    let mut th_buf = String::new();
    let mut td_depth: usize = 0;
    let mut td_buf = String::new();
    let mut infobox_stack: Vec<bool> = Vec::new();
    let mut infobox_depth: usize = 0;

    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                if let Some(rel) = html[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                    out.plain_text.push(' ');
                    continue;
                }
                break;
            }

            if i + 1 < len
                && matches!(
                    bytes[i + 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'/' | b'!' | b'?'
                )
            {
                let is_closing = bytes[i + 1] == b'/';
                let tag_name_start = if is_closing { i + 2 } else { i + 1 };
                let mut name_end = tag_name_start;
                while name_end < len && bytes[name_end].is_ascii_alphanumeric() {
                    name_end += 1;
                }
                let tag_name = &html[tag_name_start..name_end];
                let is_tag_delim = name_end < len
                    && (bytes[name_end] == b'>'
                        || bytes[name_end] == b'/'
                        || bytes[name_end].is_ascii_whitespace());

                let Some(tag_end) = find_html_tag_end(bytes, i) else {
                    break;
                };
                let self_closing = tag_end > i && bytes[tag_end - 1] == b'/';
                let attrs = &html[name_end..tag_end];
                i = tag_end + 1;

                if is_tag_delim {
                    if !is_closing
                        && (tag_name.eq_ignore_ascii_case("script")
                            || tag_name.eq_ignore_ascii_case("style"))
                    {
                        let close_name = if tag_name.eq_ignore_ascii_case("script") {
                            "script"
                        } else {
                            "style"
                        };
                        out.plain_text.push(' ');
                        match find_closing_raw_tag(html, i, close_name) {
                            Some(after_close) => i = after_close,
                            None => break,
                        }
                        continue;
                    }

                    let is_inline = is_inline_phrasing_tag(tag_name);
                    if !is_inline {
                        out.plain_text.push(' ');
                        if heading_depth > 0 {
                            heading_buf.push(' ');
                        }
                        if th_depth > 0 {
                            th_buf.push(' ');
                        }
                        if td_depth > 0 {
                            td_buf.push(' ');
                        }
                    }

                    if !self_closing {
                        update_html_tag_state(
                            tag_name,
                            attrs,
                            is_closing,
                            &mut heading_depth,
                            &mut heading_buf,
                            &mut bold_depth,
                            &mut bold_buf,
                            &mut th_depth,
                            &mut th_buf,
                            &mut td_depth,
                            &mut td_buf,
                            &mut infobox_stack,
                            &mut infobox_depth,
                            &mut out,
                        );
                    }
                }
                continue;
            }

            push_to_active_buffers(
                "<",
                &mut out.plain_text,
                heading_depth,
                &mut heading_buf,
                bold_depth,
                &mut bold_buf,
                th_depth,
                &mut th_buf,
                td_depth,
                &mut td_buf,
            );
            i += 1;
            continue;
        }

        let next_lt = bytes[i..]
            .iter()
            .position(|&b| b == b'<')
            .map_or(len, |rel| i + rel);
        let decoded = decode_html_entities(&html[i..next_lt]);
        push_to_active_buffers(
            &decoded,
            &mut out.plain_text,
            heading_depth,
            &mut heading_buf,
            bold_depth,
            &mut bold_buf,
            th_depth,
            &mut th_buf,
            td_depth,
            &mut td_buf,
        );
        i = next_lt;
    }

    flush_non_empty(&mut heading_buf, &mut out.headings, usize::MAX);
    flush_non_empty(&mut bold_buf, &mut out.bolds, usize::MAX);
    flush_non_empty(&mut th_buf, &mut out.table_cells, MAX_TH_CELL_BYTES);
    let td_cap = if infobox_depth > 0 {
        usize::MAX
    } else {
        MAX_TABLE_CELL_BYTES
    };
    flush_non_empty(&mut td_buf, &mut out.table_cells, td_cap);
    out.plain_text = collapse_whitespace(&out.plain_text);
    out
}

#[allow(clippy::too_many_arguments)]
fn update_html_tag_state(
    tag_name: &str,
    attrs: &str,
    is_closing: bool,
    heading_depth: &mut usize,
    heading_buf: &mut String,
    bold_depth: &mut usize,
    bold_buf: &mut String,
    th_depth: &mut usize,
    th_buf: &mut String,
    td_depth: &mut usize,
    td_buf: &mut String,
    infobox_stack: &mut Vec<bool>,
    infobox_depth: &mut usize,
    out: &mut ExtractedStructure,
) {
    if tag_name.eq_ignore_ascii_case("h1")
        || tag_name.eq_ignore_ascii_case("h2")
        || tag_name.eq_ignore_ascii_case("h3")
    {
        if is_closing {
            *heading_depth = heading_depth.saturating_sub(1);
            if *heading_depth == 0 {
                flush_non_empty(heading_buf, &mut out.headings, usize::MAX);
            }
        } else {
            *heading_depth += 1;
        }
    } else if tag_name.eq_ignore_ascii_case("strong") || tag_name.eq_ignore_ascii_case("b") {
        if is_closing {
            *bold_depth = bold_depth.saturating_sub(1);
            if *bold_depth == 0 {
                flush_non_empty(bold_buf, &mut out.bolds, usize::MAX);
            }
        } else {
            *bold_depth += 1;
        }
    } else if tag_name.eq_ignore_ascii_case("th") {
        if is_closing {
            *th_depth = th_depth.saturating_sub(1);
            if *th_depth == 0 {
                flush_non_empty(th_buf, &mut out.table_cells, MAX_TH_CELL_BYTES);
            }
        } else {
            *th_depth += 1;
        }
    } else if tag_name.eq_ignore_ascii_case("td") {
        if is_closing {
            *td_depth = td_depth.saturating_sub(1);
            if *td_depth == 0 {
                let cap = if *infobox_depth > 0 {
                    usize::MAX
                } else {
                    MAX_TABLE_CELL_BYTES
                };
                flush_non_empty(td_buf, &mut out.table_cells, cap);
            }
        } else {
            *td_depth += 1;
        }
    } else if tag_name.eq_ignore_ascii_case("table") || tag_name.eq_ignore_ascii_case("div") {
        if is_closing {
            if let Some(was_infobox) = infobox_stack.pop()
                && was_infobox
            {
                *infobox_depth = infobox_depth.saturating_sub(1);
            }
        } else {
            let is_infobox = attrs.to_ascii_lowercase().contains("infobox");
            if is_infobox {
                *infobox_depth += 1;
            }
            infobox_stack.push(is_infobox);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_to_active_buffers(
    text: &str,
    plain_text: &mut String,
    heading_depth: usize,
    heading_buf: &mut String,
    bold_depth: usize,
    bold_buf: &mut String,
    th_depth: usize,
    th_buf: &mut String,
    td_depth: usize,
    td_buf: &mut String,
) {
    plain_text.push_str(text);
    if heading_depth > 0 {
        heading_buf.push_str(text);
    }
    if bold_depth > 0 {
        bold_buf.push_str(text);
    }
    if th_depth > 0 {
        th_buf.push_str(text);
    }
    if td_depth > 0 {
        td_buf.push_str(text);
    }
}

fn flush_non_empty(buf: &mut String, dest: &mut Vec<String>, max_bytes: usize) {
    let cleaned = collapse_whitespace(buf);
    buf.clear();
    if !cleaned.is_empty() && cleaned.len() <= max_bytes {
        dest.push(cleaned);
    }
}

fn extract_markdown_structure(md: &str) -> ExtractedStructure {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut out = ExtractedStructure {
        plain_text: String::with_capacity(md.len()),
        ..ExtractedStructure::default()
    };

    let mut heading_depth: usize = 0;
    let mut heading_buf = String::new();
    let mut bold_depth: usize = 0;
    let mut bold_buf = String::new();
    let mut in_table_head = false;
    let mut in_table_cell = false;
    let mut cell_buf = String::new();

    for event in Parser::new_ext(md, options) {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3,
                ..
            }) => {
                heading_depth += 1;
            }
            Event::End(TagEnd::Heading(HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3)) => {
                heading_depth = heading_depth.saturating_sub(1);
                if heading_depth == 0 {
                    flush_non_empty(&mut heading_buf, &mut out.headings, usize::MAX);
                }
                append_space_if_needed(&mut out.plain_text);
            }
            Event::Start(Tag::Strong) => {
                bold_depth += 1;
            }
            Event::End(TagEnd::Strong) => {
                bold_depth = bold_depth.saturating_sub(1);
                if bold_depth == 0 {
                    flush_non_empty(&mut bold_buf, &mut out.bolds, usize::MAX);
                }
            }
            Event::Start(Tag::TableHead) => {
                in_table_head = true;
            }
            Event::End(TagEnd::TableHead) => {
                in_table_head = false;
                append_space_if_needed(&mut out.plain_text);
            }
            Event::Start(Tag::TableCell) => {
                in_table_cell = true;
            }
            Event::End(TagEnd::TableCell) => {
                in_table_cell = false;
                let cap = if in_table_head {
                    MAX_TH_CELL_BYTES
                } else {
                    MAX_TABLE_CELL_BYTES
                };
                flush_non_empty(&mut cell_buf, &mut out.table_cells, cap);
                append_space_if_needed(&mut out.plain_text);
            }
            Event::Text(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                let s = text.as_ref();
                out.plain_text.push_str(s);
                if heading_depth > 0 {
                    heading_buf.push_str(s);
                }
                if bold_depth > 0 {
                    bold_buf.push_str(s);
                }
                if in_table_cell {
                    cell_buf.push_str(s);
                }
            }
            Event::Code(code) => {
                let s = code.as_ref();
                append_space_if_needed(&mut out.plain_text);
                out.plain_text.push_str(s);
                if heading_depth > 0 {
                    append_space_if_needed(&mut heading_buf);
                    heading_buf.push_str(s);
                }
                if bold_depth > 0 {
                    append_space_if_needed(&mut bold_buf);
                    bold_buf.push_str(s);
                }
                if in_table_cell {
                    append_space_if_needed(&mut cell_buf);
                    cell_buf.push_str(s);
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let nested = extract_html_structure(html.as_ref());
                if !nested.plain_text.is_empty() {
                    append_space_if_needed(&mut out.plain_text);
                    out.plain_text.push_str(&nested.plain_text);
                    out.plain_text.push(' ');
                }
                out.headings.extend(nested.headings);
                out.bolds.extend(nested.bolds);
                out.table_cells.extend(nested.table_cells);
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::Item
                | TagEnd::TableRow,
            ) => {
                append_space_if_needed(&mut out.plain_text);
                if heading_depth > 0 {
                    append_space_if_needed(&mut heading_buf);
                }
                if bold_depth > 0 {
                    append_space_if_needed(&mut bold_buf);
                }
                if in_table_cell {
                    append_space_if_needed(&mut cell_buf);
                }
            }
            _ => {}
        }
    }

    out.plain_text = collapse_whitespace(&out.plain_text);
    out
}

fn append_space_if_needed(buf: &mut String) {
    if !buf.is_empty() && !buf.ends_with(char::is_whitespace) {
        buf.push(' ');
    }
}

fn is_inline_phrasing_tag(tag_name: &str) -> bool {
    const INLINE_TAGS: &[&str] = &[
        "a", "abbr", "b", "cite", "code", "dfn", "em", "i", "kbd", "mark", "q", "s", "samp",
        "small", "span", "strong", "sub", "sup", "time", "u", "var", "wbr",
    ];
    INLINE_TAGS.iter().any(|t| tag_name.eq_ignore_ascii_case(t))
}

fn find_html_tag_end(bytes: &[u8], lt_pos: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut first_raw_gt: Option<usize> = None;
    let mut idx = lt_pos + 1;

    while idx < bytes.len() {
        let b = bytes[idx];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(idx),
                _ => {}
            },
        }
        if first_raw_gt.is_none() && b == b'>' {
            first_raw_gt = Some(idx);
        }
        idx += 1;
    }

    first_raw_gt
}

fn find_closing_raw_tag(html: &str, from: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag_name.as_bytes();
    let mut i = from;

    while i + 2 + tag_bytes.len() < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let after_name = i + 2 + tag_bytes.len();
            if bytes[after_name] == b'>' || bytes[after_name].is_ascii_whitespace() {
                let close_gt = find_html_tag_end(bytes, i)?;
                return Some(close_gt + 1);
            }
        }
        i += 1;
    }

    None
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(rel_amp) = rest.find('&') {
            out.push_str(&rest[..rel_amp]);
            let amp_start = i + rel_amp;
            let after_amp = &input[amp_start + 1..];
            if let Some(semi_rel) = after_amp.find(';')
                && semi_rel > 0
                && semi_rel <= 12
            {
                let entity = &after_amp[..semi_rel];
                if let Some(ch) = decode_html_entity(entity) {
                    out.push(ch);
                    i = amp_start + 1 + semi_rel + 1;
                    continue;
                }
            }
            out.push('&');
            i = amp_start + 1;
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

fn decode_html_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let num = entity.strip_prefix('#')?;
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            if code == 0 {
                return None;
            }
            char::from_u32(code)
        }
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_is_deterministic() {
        let html = "<article><h1>Solar Still</h1><h2>Condensation</h2>\
            <p>Distillation removes <strong>salinity</strong> and pathogens.</p>\
            <table class=\"infobox\"><tr><th>Yield</th><td>3.5L</td></tr></table></article>";
        let taxonomy = vec!["survival/water".to_owned(), "solar".to_owned()];

        let a = extract_keywords_fts_body(
            "Solar Still",
            html,
            ContentFormat::Html,
            &taxonomy,
            DEFAULT_KEYWORDS_TOP_K,
        );
        let b = extract_keywords_fts_body(
            "Solar Still",
            html,
            ContentFormat::Html,
            &taxonomy,
            DEFAULT_KEYWORDS_TOP_K,
        );
        assert_eq!(a, b);

        let m1 = extract_metadata_fts_body(
            "Solar Still",
            html,
            ContentFormat::Html,
            &taxonomy,
            Some("Field Guild"),
            DEFAULT_METADATA_TOP_K,
        );
        let m2 = extract_metadata_fts_body(
            "Solar Still",
            html,
            ContentFormat::Html,
            &taxonomy,
            Some("Field Guild"),
            DEFAULT_METADATA_TOP_K,
        );
        assert_eq!(m1, m2);
    }

    #[test]
    fn stopword_and_short_token_filtering() {
        let html = "<p>The quick and brown fox jumps over the lazy dog with H2O and v2 \
            desalination desalination desalination.</p>";
        let out = extract_keywords_fts_body("Test", html, ContentFormat::Html, &[], 5);
        let tokens: Vec<&str> = out.split_whitespace().collect();

        assert!(!tokens.contains(&"the"));
        assert!(!tokens.contains(&"and"));
        assert!(!tokens.contains(&"with"));
        assert!(!tokens.contains(&"over"));
        assert!(tokens.contains(&"desalination"));
        assert!(tokens.contains(&"h2o"));
        assert!(tokens.contains(&"v2"));
    }

    #[test]
    fn html_extracts_headings_bold_and_infobox_cells() {
        let html = r#"
        <article>
            <script>const secret_script_token = 1;</script>
            <style>.hidden_css_token { color: red; }</style>
            <h1>Water Purification</h1>
            <h2>Boiling Protocol</h2>
            <h3>Rolling Boil</h3>
            <table class="infobox">
                <tr><th>Boiling Point</th><td>100C</td></tr>
                <tr><th>Altitude</th><td>Sea Level</td></tr>
            </table>
            <p>Always use <strong>chlorination</strong> or <b>iodine</b> when fuel is scarce.</p>
        </article>"#;

        let out = extract_keywords_fts_body(
            "Water Purification",
            html,
            ContentFormat::Html,
            &["survival/water".to_owned()],
            10,
        );

        assert!(out.contains("Boiling Protocol"));
        assert!(out.contains("Rolling Boil"));
        assert!(out.contains("chlorination"));
        assert!(out.contains("iodine"));
        assert!(out.contains("Boiling Point"));
        assert!(out.contains("100C"));
        assert!(out.contains("Sea Level"));
        assert!(out.contains("survival/water"));
        assert!(!out.contains("secret_script_token"));
        assert!(!out.contains("hidden_css_token"));
    }

    #[test]
    fn markdown_extracts_headings_bold_and_table_cells() {
        let md = "# Biosand Filtration\n\n\
            ## Layering\n\n\
            ### Schmutzdecke\n\n\
            | Layer | Grain |\n\
            | --- | --- |\n\
            | Top | **Fine Sand** |\n\n\
            Use **clean gravel** at the base to prevent clogging.\n";

        let out = extract_keywords_fts_body(
            "Biosand Filtration",
            md,
            ContentFormat::Markdown,
            &["water/filtration".to_owned()],
            10,
        );

        assert!(out.contains("Biosand Filtration"));
        assert!(out.contains("Layering"));
        assert!(out.contains("Schmutzdecke"));
        assert!(out.contains("Fine Sand"));
        assert!(out.contains("clean gravel"));
        assert!(out.contains("water/filtration"));
    }

    #[test]
    fn full_vs_keywords_vs_metadata_modes() {
        let filler = "ordinary routine filler sentence without special emphasis. ".repeat(40);
        let html = format!(
            "<article><h1>Primary Title</h1><h2>Chapter Two</h2>\
             <p>Keystone <strong>cryptography</strong> note.</p>\
             <p>{filler}</p></article>"
        );
        let plain = format!("Primary Title Chapter Two Keystone cryptography note. {filler}");
        let taxonomy = vec!["security/crypto".to_owned()];

        let full = build_fts_body_for_mode(
            IndexMode::Full,
            "Primary Title",
            &html,
            &plain,
            ContentFormat::Html,
            &taxonomy,
            Some("Alice"),
        );
        let keywords = build_fts_body_for_mode(
            IndexMode::Keywords,
            "Primary Title",
            &html,
            &plain,
            ContentFormat::Html,
            &taxonomy,
            Some("Alice"),
        );
        let metadata = build_fts_body_for_mode(
            IndexMode::Metadata,
            "Primary Title",
            &html,
            &plain,
            ContentFormat::Html,
            &taxonomy,
            Some("Alice"),
        );

        assert_eq!(full, plain);
        assert!(keywords.len() < full.len());
        assert!(metadata.len() < full.len());
        assert!(keywords.contains("cryptography"));
        assert!(keywords.contains("Chapter Two"));
        assert!(metadata.contains("Alice"));
        assert!(metadata.contains("Chapter Two"));
        assert!(metadata.contains("security/crypto"));
    }
}
