//! Fast single-pass HTML book paginator for Kindle-style reading.
//!
//! Splits distilled book HTML cleanly on top-level block boundaries (`<p>`, `<h2>`,
//! `<blockquote>`, `<ul>`, `<ol>`, `<table>`, `<pre>`, etc.) into comfortable
//! ~420-word pages, starting new pages on `<h2>` chapter headings and mapping
//! every `id="..."` heading anchor to its exact 1-based page number for TOC links.

use std::collections::HashMap;

/// Target words per server-side book section (~8-10 screen pages of instant
/// CSS-column page turning in the Kindle reader, ~16 KiB HTML per section).
pub const TARGET_WORDS_PER_PAGE: usize = 2500;

/// Minimum words on the current page before a new `<h2>` chapter forces a page break.
const MIN_WORDS_BEFORE_CHAPTER_BREAK: usize = 40;

/// Reading speed used for remaining-time estimates (words per minute).
const READING_WPM: usize = 250;

/// Auto-discovered heading entry for the Contents popover.
#[derive(Debug, Clone)]
pub struct BookTocEntry {
    pub id: String,
    pub title: String,
    pub page: usize,
}

/// Result of paginating a book's HTML body for a requested 1-based page.
#[derive(Debug, Clone)]
pub struct PagedBook {
    pub page: usize,
    pub total_pages: usize,
    pub page_html: String,
    pub percent: u8,
    pub time_left_label: String,
    pub heading_pages: HashMap<String, usize>,
    pub auto_toc: Vec<BookTocEntry>,
}

/// Enhances raw book HTML (especially Project Gutenberg plain-text conversions) for
/// clean e-reader typography:
/// - Converts ASCII divider lines (`====`, `----`, `****`, `* * *`) into `<hr class="book-rule">`.
/// - Promotes standalone structural headings (`CHAPTER`, `ACT`, `SCENE`, `PROLOGUE`, short ALL-CAPS)
///   inside `<p>` tags into styled `<h2>` / `<h3>` headings.
/// - Converts Project Gutenberg `_italicized_` markers inside text nodes into `<em>italicized</em>`
///   without touching HTML tags or attributes.
#[must_use]
pub fn format_book_html(html: &str) -> String {
    let blocks = split_top_level_blocks(html);
    if blocks.is_empty() {
        return format_inline_in_html(html);
    }

    let mut formatted_blocks: Vec<String> = Vec::with_capacity(blocks.len());
    let mut auto_id_counter = 0usize;
    for blk in blocks {
        let trimmed = blk.html;
        let mut piece = String::new();
        if let Some(inner) = strip_simple_p(trimmed) {
            format_paragraph_block(inner, &mut auto_id_counter, &mut piece);
        } else {
            piece.push_str(&format_inline_in_html(trimmed));
            piece.push('\n');
        }
        for line_blk in split_top_level_blocks(&piece) {
            formatted_blocks.push(line_blk.html.to_owned());
        }
    }

    // Demote runs of 4+ consecutive heading blocks (e.g. an inline Table of Contents
    // listing CHAPTER I, CHAPTER II, ... with no prose between them) into compact
    // `.book-toc-line` entries, keeping the opening "Contents" heading as an <h2>.
    let is_h = |s: &str| {
        let lp: String = s.chars().take(4).map(|c| c.to_ascii_lowercase()).collect();
        lp.starts_with("<h")
            && lp.as_bytes().get(2).is_some_and(|&b| matches!(b, b'1'..=b'6'))
            && lp
                .as_bytes()
                .get(3)
                .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
    };
    let mut idx = 0usize;
    while idx < formatted_blocks.len() {
        if is_h(&formatted_blocks[idx]) {
            let run_start = idx;
            while idx < formatted_blocks.len() && is_h(&formatted_blocks[idx]) {
                idx += 1;
            }
            let run_len = idx - run_start;
            if run_len >= 4 {
                // Keep the first heading if it's a title like "Contents" or "Table of Contents";
                // demote the list entries beneath it.
                let first_lower = formatted_blocks[run_start].to_ascii_lowercase();
                let demote_start = if first_lower.contains("contents") {
                    run_start + 1
                } else {
                    run_start
                };
                for item in &mut formatted_blocks[demote_start..idx] {
                    if let Some(demoted) = demote_heading_to_toc_line(item) {
                        *item = demoted;
                    }
                }
            }
        } else {
            idx += 1;
        }
    }

    let mut out = String::with_capacity(html.len() + html.len() / 16);
    for blk in formatted_blocks {
        out.push_str(&blk);
        out.push('\n');
    }
    out
}

fn demote_heading_to_toc_line(heading_html: &str) -> Option<String> {
    let gt = heading_html.find('>')?;
    let close = heading_html.rfind("</")?;
    if close <= gt {
        return None;
    }
    let inner = heading_html[gt + 1..close].trim();
    if inner.is_empty() {
        return None;
    }
    // Preserve any id="..." attribute on the demoted TOC line.
    let id_attr = extract_element_ids(&heading_html[..=gt])
        .into_iter()
        .next()
        .map(|id| format!(" id=\"{id}\""))
        .unwrap_or_default();
    Some(format!("<p class=\"book-toc-line\"{id_attr}>{inner}</p>"))
}

fn strip_simple_p(block: &str) -> Option<&str> {
    if block.len() < 7 {
        return None;
    }
    let bytes = block.as_bytes();
    if bytes[0] == b'<'
        && bytes[1].eq_ignore_ascii_case(&b'p')
        && bytes[2] == b'>'
        && block.len() >= 7
    {
        let tail = &block[block.len() - 4..];
        if tail.eq_ignore_ascii_case("</p>") {
            let inner = &block[3..block.len() - 4];
            // Only transform simple text paragraphs (no nested block tags).
            if !inner.contains("<p") && !inner.contains("<table") && !inner.contains("<pre") {
                return Some(inner);
            }
        }
    }
    None
}

fn is_ascii_rule_line(line: &str) -> bool {
    let t = line.trim();
    if t.len() < 3 {
        return false;
    }
    let non_space: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
    if non_space.len() < 3 {
        return false;
    }
    let first = non_space[0];
    matches!(first, '=' | '-' | '*' | '_' | '~' | '—' | '–')
        && non_space.iter().all(|&c| c == first)
        && (non_space.len() >= 4 || t.contains(' '))
}

fn classify_heading_line(plain: &str) -> Option<&'static str> {
    let t = plain.trim();
    if t.is_empty() || t.len() > 88 || t.contains('\n') {
        return None;
    }
    let upper = t.to_ascii_uppercase();

    // Explicit major chapter/book/act/frontmatter headings -> h2
    const MAJOR_PREFIXES: &[&str] = &[
        "CHAPTER ",
        "BOOK ",
        "PART ",
        "ACT ",
        "VOLUME ",
        "CANTO ",
        "LETTER ",
        "SECTION ",
    ];
    const MAJOR_EXACT: &[&str] = &[
        "PROLOGUE",
        "EPILOGUE",
        "PREFACE",
        "INTRODUCTION",
        "CONTENTS",
        "TABLE OF CONTENTS",
        "FOREWORD",
        "AFTERWORD",
        "APPENDIX",
        "DRAMATIS PERSONAE",
        "DRAMATIS PERSONÆ",
    ];
    if MAJOR_EXACT.contains(&upper.trim_end_matches('.'))
        || MAJOR_PREFIXES.iter().any(|p| upper.starts_with(p))
    {
        return Some("h2");
    }

    // Scene headings -> h3
    if upper.starts_with("SCENE ") || upper.starts_with("SCENA ") {
        return Some("h3");
    }

    // Short ALL-CAPS standalone titles (e.g. "THE TEMPEST", "TO THE READER") -> h3
    if t.len() >= 3 && t.len() <= 68 {
        let mut upper_alpha = 0usize;
        let mut lower_alpha = 0usize;
        for ch in t.chars() {
            if ch.is_uppercase() {
                upper_alpha += 1;
            } else if ch.is_lowercase() {
                lower_alpha += 1;
            }
        }
        if upper_alpha >= 3 && lower_alpha == 0 && !t.ends_with(',') && !t.ends_with(';') {
            return Some("h3");
        }
    }

    None
}

fn is_bracket_note(trimmed: &str) -> bool {
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') || trimmed.len() < 6 {
        return false;
    }
    let upper = trimmed[1..trimmed.len().min(20)].to_ascii_uppercase();
    upper.starts_with("ILLUSTRATION")
        || upper.starts_with("FOOTNOTE")
        || upper.starts_with("TRANSCRIBER")
        || upper.starts_with("EDITOR")
        || upper.starts_with("SIDENOTE")
        || upper.starts_with("MARGINAL")
}

fn is_verse_block(trimmed: &str) -> bool {
    if !trimmed.contains('\n') || trimmed.contains('<') {
        return false;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 3 {
        return false;
    }
    let short_lines = lines.iter().filter(|l| l.len() <= 68).count();
    if short_lines * 4 < lines.len() * 3 {
        return false;
    }
    let cap_or_punct = lines
        .iter()
        .filter(|l| {
            l.chars()
                .find(|c| c.is_alphabetic())
                .is_some_and(|c| c.is_uppercase())
        })
        .count();
    cap_or_punct * 2 >= lines.len()
}

fn format_play_speaker_prefix(line: &str) -> String {
    let trimmed = line.trim_start();
    // Match 1..=3 ALL-CAPS words ending in `.` (e.g. "HAMLET. To be..." or "KING LEAR. ...")
    if let Some(dot_idx) = trimmed.find('.')
        && dot_idx >= 2
        && dot_idx <= 28
    {
        let prefix = &trimmed[..dot_idx];
        let rest = &trimmed[dot_idx + 1..];
        let word_count = prefix.split_whitespace().count();
        let has_upper = prefix.chars().any(|c| c.is_uppercase());
        let has_lower = prefix.chars().any(|c| c.is_lowercase());
        let valid_chars = prefix
            .chars()
            .all(|c| c.is_uppercase() || c.is_ascii_digit() || c == ' ' || c == '-' || c == '\'');
        if word_count >= 1
            && word_count <= 3
            && has_upper
            && !has_lower
            && valid_chars
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return format!(
                "<span class=\"book-speaker\">{prefix}.</span>{}",
                format_inline_in_text(rest)
            );
        }
    }
    format_inline_in_text(line)
}

fn format_paragraph_block(inner: &str, auto_id_counter: &mut usize, out: &mut String) {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return;
    }
    if is_ascii_rule_line(trimmed) {
        out.push_str("<hr class=\"book-rule\">\n");
        return;
    }

    // Check if the paragraph contains embedded ASCII rule lines (multi-line PG paragraphs).
    if trimmed.contains('\n') && trimmed.lines().any(is_ascii_rule_line) {
        let mut buf: Vec<&str> = Vec::new();
        for line in trimmed.lines() {
            if is_ascii_rule_line(line) {
                if !buf.is_empty() {
                    let seg = buf.join("\n");
                    format_paragraph_block(&seg, auto_id_counter, out);
                    buf.clear();
                }
                out.push_str("<hr class=\"book-rule\">\n");
            } else {
                buf.push(line);
            }
        }
        if !buf.is_empty() {
            let seg = buf.join("\n");
            format_paragraph_block(&seg, auto_id_counter, out);
        }
        return;
    }

    if !trimmed.contains('<') && is_bracket_note(trimmed) {
        out.push_str("<p class=\"book-note\">");
        out.push_str(&format_inline_in_text(trimmed));
        out.push_str("</p>\n");
        return;
    }

    if !trimmed.contains('<')
        && let Some(tag) = classify_heading_line(trimmed)
    {
        let cls = if tag == "h2" {
            "book-heading"
        } else {
            "book-subhead"
        };
        let formatted = format_inline_in_text(trimmed);
        if tag == "h2" {
            *auto_id_counter += 1;
            out.push_str(&format!(
                "<h2 id=\"bk-h-{}\" class=\"{cls}\">{formatted}</h2>\n",
                *auto_id_counter
            ));
        } else {
            out.push_str(&format!("<{tag} class=\"{cls}\">{formatted}</{tag}>\n"));
        }
        return;
    }

    if is_verse_block(trimmed) {
        out.push_str("<p class=\"book-verse\">");
        for (idx, line) in trimmed.lines().enumerate() {
            if idx > 0 {
                out.push_str("<br>\n");
            }
            out.push_str(&format_play_speaker_prefix(line.trim()));
        }
        out.push_str("</p>\n");
        return;
    }

    out.push_str("<p>");
    if !trimmed.contains('<') {
        out.push_str(&format_play_speaker_prefix(trimmed));
    } else {
        out.push_str(&format_inline_in_html(trimmed));
    }
    out.push_str("</p>\n");
}

/// Applies Gutenberg inline formatting (`_italics_`, `=bold=`, `--` em-dash)
/// only inside text nodes, leaving HTML tags and attributes untouched.
fn format_inline_in_html(html: &str) -> String {
    if !html.contains('_') && !html.contains('=') && !html.contains("--") {
        return html.to_owned();
    }
    let mut out = String::with_capacity(html.len() + 16);
    let mut pos = 0usize;
    while pos < html.len() {
        if let Some(rel) = html[pos..].find('<') {
            let lt = pos + rel;
            if lt > pos {
                out.push_str(&format_inline_in_text(&html[pos..lt]));
            }
            if let Some(gt_rel) = html[lt..].find('>') {
                let gt = lt + gt_rel;
                out.push_str(&html[lt..=gt]);
                pos = gt + 1;
            } else {
                out.push_str(&html[lt..]);
                break;
            }
        } else {
            out.push_str(&format_inline_in_text(&html[pos..]));
            break;
        }
    }
    out
}

fn format_inline_in_text(text: &str) -> String {
    let with_dashes = if text.contains("--") {
        text.replace("--", "—")
    } else {
        text.to_owned()
    };
    let with_italics = convert_delimited_marker(&with_dashes, b'_', "<em>", "</em>");
    convert_delimited_marker(&with_italics, b'=', "<strong>", "</strong>")
}

fn convert_delimited_marker(text: &str, marker: u8, open_tag: &str, close_tag: &str) -> String {
    if !text.as_bytes().contains(&marker) {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut i = 0usize;

    while i < len {
        if bytes[i] == marker {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok =
                i + 1 < len && !bytes[i + 1].is_ascii_whitespace() && bytes[i + 1] != marker;
            if prev_ok && next_ok {
                let search_end = (i + 180).min(len);
                let mut close_idx = None;
                let mut j = i + 1;
                while j < search_end {
                    if bytes[j] == b'\n' {
                        break;
                    }
                    if bytes[j] == marker
                        && j > i + 1
                        && !bytes[j - 1].is_ascii_whitespace()
                        && (j + 1 == len || !bytes[j + 1].is_ascii_alphanumeric())
                    {
                        close_idx = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = close_idx {
                    let inner = &text[i + 1..end];
                    if inner.chars().any(|c| c.is_alphabetic()) {
                        out.push_str(open_tag);
                        out.push_str(inner);
                        out.push_str(close_tag);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

struct HtmlBlock<'a> {
    html: &'a str,
    words: usize,
    is_h2: bool,
    is_heading: bool,
    heading_ids: Vec<String>,
}

/// Paginates `html` into ~420-word pages and returns the requested `requested_page`
/// (clamped to `1..=total_pages`), along with heading-to-page mappings and reading stats.
#[must_use]
pub fn paginate_book_html(html: &str, requested_page: usize) -> PagedBook {
    let blocks = split_top_level_blocks(html);
    if blocks.is_empty() {
        return PagedBook {
            page: 1,
            total_pages: 1,
            page_html: html.to_owned(),
            percent: 100,
            time_left_label: String::new(),
            heading_pages: HashMap::new(),
            auto_toc: Vec::new(),
        };
    }

    // Group block indices into pages: Vec<(start_idx, end_idx_exclusive, word_count)>.
    let mut pages: Vec<(usize, usize, usize)> = Vec::new();
    let mut page_start = 0usize;
    let mut page_words = 0usize;
    let mut i = 0usize;

    while i < blocks.len() {
        let blk = &blocks[i];
        let prev_is_heading = i > page_start && blocks[i - 1].is_heading;
        let next_is_heading = i + 1 < blocks.len() && blocks[i + 1].is_heading;
        // Only start a fresh page for a real chapter heading (not consecutive headings
        // in a Table of Contents, and only once the current page has substantial content).
        let should_break_chapter = blk.is_h2
            && !prev_is_heading
            && !next_is_heading
            && page_words >= MIN_WORDS_BEFORE_CHAPTER_BREAK
            && i > page_start;
        let should_break_length = page_words > 0
            && page_words.saturating_add(blk.words) > TARGET_WORDS_PER_PAGE
            && i > page_start;

        if should_break_chapter || should_break_length {
            // Avoid leaving a heading orphaned at the very end of the previous page,
            // but ONLY if there is actual non-heading content before it on that page.
            let mut split_at = i;
            if blocks[page_start..i].iter().any(|b| !b.is_heading) {
                let mut pull = 0usize;
                while pull < 2
                    && split_at > page_start + 1
                    && blocks[split_at - 1].is_heading
                    && blocks[page_start..split_at - 1].iter().any(|b| !b.is_heading)
                {
                    split_at -= 1;
                    pull += 1;
                }
            }
            let prev_words: usize = blocks[page_start..split_at].iter().map(|b| b.words).sum();
            pages.push((page_start, split_at, prev_words));
            page_start = split_at;
            page_words = 0;
            // Re-evaluate from `split_at` so `page_words` stays exact without cascading.
            i = split_at;
            continue;
        }

        page_words = page_words.saturating_add(blk.words);
        i += 1;
    }
    if page_start < blocks.len() {
        let tail_words: usize = blocks[page_start..].iter().map(|b| b.words).sum();
        pages.push((page_start, blocks.len(), tail_words));
    }

    let total_pages = pages.len().max(1);
    let page = requested_page.clamp(1, total_pages);

    let mut heading_pages = HashMap::new();
    let mut auto_toc = Vec::new();
    for (p_idx, &(start, end, _)) in pages.iter().enumerate() {
        let p_num = p_idx + 1;
        for blk in &blocks[start..end] {
            for id in &blk.heading_ids {
                heading_pages.entry(id.clone()).or_insert(p_num);
            }
            if blk.is_h2
                && auto_toc.len() < 200
                && let Some(id) = blk.heading_ids.first()
            {
                let label = strip_tags_text(blk.html);
                if !label.is_empty() {
                    auto_toc.push(BookTocEntry {
                        id: id.clone(),
                        title: label,
                        page: p_num,
                    });
                }
            }
        }
    }

    let (cur_start, cur_end, _) = pages[page - 1];
    let cap: usize = blocks[cur_start..cur_end]
        .iter()
        .map(|b| b.html.len() + 1)
        .sum();
    let mut page_html = String::with_capacity(cap);
    for blk in &blocks[cur_start..cur_end] {
        page_html.push_str(blk.html);
        page_html.push('\n');
    }

    let percent = if total_pages <= 1 {
        100
    } else {
        ((page * 100) / total_pages).clamp(1, 100) as u8
    };

    let remaining_words: usize = pages[page - 1..].iter().map(|p| p.2).sum();
    let time_left_label = format_time_left(remaining_words);

    PagedBook {
        page,
        total_pages,
        page_html,
        percent,
        time_left_label,
        heading_pages,
        auto_toc,
    }
}

fn strip_tags_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Formats an estimated remaining reading time from `words`.
#[must_use]
pub fn format_time_left(words: usize) -> String {
    if words == 0 {
        return String::new();
    }
    let mins = words.div_ceil(READING_WPM).max(1);
    if mins < 60 {
        format!("~{mins} min left")
    } else {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("~{h}h left")
        } else {
            format!("~{h}h {m}m left")
        }
    }
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "ul"
            | "ol"
            | "dl"
            | "table"
            | "pre"
            | "figure"
            | "section"
            | "article"
            | "div"
            | "aside"
            | "details"
    )
}

fn is_void_block_tag(name: &str) -> bool {
    name == "hr"
}

fn split_top_level_blocks(html: &str) -> Vec<HtmlBlock<'_>> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    let mut block_start: Option<usize> = None;
    let mut depth = 0usize;

    while pos < len {
        if let Some(rel) = html[pos..].find('<') {
            let lt = pos + rel;
            if depth == 0 && block_start.is_none() && !html[pos..lt].trim().is_empty() {
                block_start = Some(pos);
            }
            let Some(gt_rel) = html[lt..].find('>') else {
                break;
            };
            let gt = lt + gt_rel;
            let tag_inner = html[lt + 1..gt].trim();
            if tag_inner.starts_with('!') || tag_inner.starts_with('?') {
                pos = gt + 1;
                continue;
            }
            let is_closing = tag_inner.starts_with('/');
            let is_self_closing = tag_inner.ends_with('/');
            let name_src = if is_closing {
                tag_inner[1..].trim_start()
            } else {
                tag_inner
            };
            let name_end = name_src
                .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .unwrap_or(name_src.len());
            let tag_name = name_src[..name_end].to_ascii_lowercase();

            if is_void_block_tag(&tag_name) && depth == 0 {
                if let Some(start) = block_start.take() {
                    push_block(&mut blocks, &html[start..lt]);
                }
                push_block(&mut blocks, &html[lt..=gt]);
            } else if is_block_tag(&tag_name) {
                if is_closing {
                    if depth > 0 {
                        depth -= 1;
                    }
                    if depth == 0
                        && let Some(start) = block_start.take()
                    {
                        push_block(&mut blocks, &html[start..=gt]);
                    }
                } else {
                    if depth == 0 {
                        if let Some(start) = block_start.take() {
                            push_block(&mut blocks, &html[start..lt]);
                        }
                        block_start = Some(lt);
                    }
                    if !is_self_closing {
                        depth += 1;
                    } else if depth == 0
                        && let Some(start) = block_start.take()
                    {
                        push_block(&mut blocks, &html[start..=gt]);
                    }
                }
            }
            pos = gt + 1;
        } else {
            break;
        }
    }

    if let Some(start) = block_start {
        push_block(&mut blocks, &html[start..]);
    } else if pos < len && !html[pos..].trim().is_empty() {
        push_block(&mut blocks, &html[pos..]);
    }

    blocks
}

fn push_block<'a>(out: &mut Vec<HtmlBlock<'a>>, slice: &'a str) {
    let trimmed = slice.trim();
    if trimmed.is_empty() {
        return;
    }
    let lower_prefix: String = trimmed
        .chars()
        .take(8)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let is_h2 = lower_prefix.starts_with("<h2")
        && lower_prefix
            .as_bytes()
            .get(3)
            .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace());
    let is_heading = lower_prefix.starts_with("<h")
        && lower_prefix
            .as_bytes()
            .get(2)
            .is_some_and(|&b| matches!(b, b'1'..=b'6'))
        && lower_prefix
            .as_bytes()
            .get(3)
            .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace());

    let heading_ids = extract_element_ids(trimmed);
    let words = count_html_words(trimmed);
    out.push(HtmlBlock {
        html: trimmed,
        words,
        is_h2,
        is_heading,
        heading_ids,
    });
}

fn count_html_words(html: &str) -> usize {
    let mut in_tag = false;
    let mut in_word = false;
    let mut count = 0usize;
    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            in_word = false;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            if ch.is_alphanumeric() {
                if !in_word {
                    count += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
            }
        }
    }
    count
}

fn extract_element_ids(html: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = html[pos..].find("id=\"") {
        let start = pos + rel + 4;
        if let Some(end_rel) = html[start..].find('"') {
            let id = &html[start..start + end_rel];
            if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
            pos = start + end_rel + 1;
        } else {
            break;
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginates_chapters_and_maps_heading_ids() {
        let para_1500 = format!("<p>{}</p>", "word ".repeat(1500).trim());
        let html = format!(
            "<h2 id=\"ch-1\">Chapter 1</h2>\n{para_1500}\n{para_1500}\n\
             <h2 id=\"ch-2\">Chapter 2</h2>\n{para_1500}\n"
        );
        let p1 = paginate_book_html(&html, 1);
        assert_eq!(p1.total_pages, 3);
        assert_eq!(p1.page, 1);
        assert!(p1.page_html.contains("Chapter 1"));
        assert!(!p1.page_html.contains("Chapter 2"));
        assert_eq!(p1.heading_pages.get("ch-1").copied(), Some(1));
        assert_eq!(p1.heading_pages.get("ch-2").copied(), Some(3));

        let p3 = paginate_book_html(&html, 3);
        assert_eq!(p3.page, 3);
        assert!(p3.page_html.contains("Chapter 2"));
        assert_eq!(p3.percent, 100);
    }

    #[test]
    fn short_book_stays_single_page() {
        let html = "<p>Just a short poem of ten words or so.</p>";
        let p = paginate_book_html(html, 1);
        assert_eq!(p.total_pages, 1);
        assert_eq!(p.page, 1);
        assert_eq!(p.percent, 100);
    }

    #[test]
    fn formats_gutenberg_rules_italics_and_headings_without_touching_attrs() {
        let raw = concat!(
            "<p>THE TEMPEST</p>\n",
            "<p>====================================================================</p>\n",
            "<p>ACT I</p>\n",
            "<p>SCENE I. On a ship at sea.</p>\n",
            "<p>He spoke with _great emphasis_ and saw a <a href=\"/read/pack_one/doc_two\">_tempest_</a>.</p>\n",
        );
        let formatted = format_book_html(raw);
        assert!(formatted.contains("<h3 class=\"book-subhead\">THE TEMPEST</h3>"), "{formatted}");
        assert!(formatted.contains("<hr class=\"book-rule\">"), "{formatted}");
        assert!(!formatted.contains("===="), "{formatted}");
        assert!(formatted.contains("<h2 id=\"bk-h-1\" class=\"book-heading\">ACT I</h2>"), "{formatted}");
        assert!(formatted.contains("<h3 class=\"book-subhead\">SCENE I. On a ship at sea.</h3>"), "{formatted}");
        assert!(formatted.contains("<em>great emphasis</em>"), "{formatted}");
        assert!(formatted.contains("href=\"/read/pack_one/doc_two\""), "{formatted}");
        assert!(formatted.contains("><em>tempest</em></a>"), "{formatted}");

        let rich = concat!(
            "<p>[Illustration: A storm at sea.]</p>\n",
            "<p>HAMLET. To be--or =not= to be.</p>\n",
            "<p>Shall I compare thee to a summer's day?\nThou art more lovely and more temperate:\nRough winds do shake the darling buds of May,\nAnd summer's lease hath all too short a date.</p>\n",
        );
        let fmt_rich = format_book_html(rich);
        assert!(fmt_rich.contains("<p class=\"book-note\">[Illustration: A storm at sea.]</p>"), "{fmt_rich}");
        assert!(fmt_rich.contains("<span class=\"book-speaker\">HAMLET.</span> To be—or <strong>not</strong> to be."), "{fmt_rich}");
        assert!(fmt_rich.contains("<p class=\"book-verse\">"), "{fmt_rich}");
        assert!(fmt_rich.contains("<br>"), "{fmt_rich}");
    }

    #[test]
    fn consecutive_toc_headings_do_not_create_one_page_per_chapter_title() {
        let mut html = String::from("<h2 class=\"book-heading\">Contents</h2>\n");
        for n in 1..=200 {
            html.push_str(&format!("<h2 id=\"ch-{n}\">CHAPTER {n}</h2>\n"));
        }
        html.push_str("<h2 id=\"real-ch-1\">CHAPTER I</h2>\n");
        html.push_str(&format!("<p>{}</p>\n", "story ".repeat(300).trim()));

        let p1 = paginate_book_html(&html, 1);
        // 200 short TOC headings (~400 words) should fit into 1-2 pages, NOT 200 pages!
        assert!(
            p1.total_pages <= 4,
            "expected <= 4 pages for 200 TOC headings + 1 chapter, got {}",
            p1.total_pages
        );
        assert!(p1.page_html.contains("CHAPTER 1"));
        assert!(p1.page_html.contains("CHAPTER 20"));
    }
}
