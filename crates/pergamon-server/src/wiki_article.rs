//! Dedicated Wiki Article HTML formatter and Table-of-Contents extractor.
//!
//! Offline wiki packs (Wikipedia, WikiMed, MDWiki, Gardenology, etc.) are
//! distilled at build time into clean semantic HTML without CSS class
//! attributes. At render time this module restores encyclopedia presentation
//! for [`DocType::Article`](pergamon_core::DocType::Article) documents:
//!
//! - Strips leading empty anchor/paragraph noise and duplicate leading `<h1>`
//!   headings that repeat the article title.
//! - Detects MediaWiki infobox / taxobox / drugbox tables in the lead section
//!   (before the first `<h2>`) — tracking nested `<table>` depth accurately —
//!   and wraps them in `<aside class="wiki-infobox-wrap"><table class="wiki-infobox">`
//!   so they float cleanly on the right beside the lead prose.
//! - Wraps non-infobox body tables in `<div class="wiki-table-wrap">` for
//!   horizontal overflow scrolling without breaking page layout.
//! - Classifies `<figure>` thumbnails (with `<img>` vs. text-only stripped
//!   stubs) and compact reference lists under "References" / "Notes" headings.
//! - Ensures every `<h2>`/`<h3>` heading has a deterministic `id` attribute
//!   and extracts a hierarchical Table of Contents for the article sidebar.

use std::collections::HashSet;

/// A single heading entry extracted for the Wiki Article sidebar Contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiTocEntry {
    /// Heading level (`2` for `<h2>`, `3` for `<h3>`).
    pub level: u8,
    /// Anchor `id` on the heading element (without leading `#`).
    pub id: String,
    /// Plain-text heading title.
    pub title: String,
}

/// Output of [`format_wiki_article_html`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedWikiArticle {
    /// Enriched HTML fragment ready for `.wiki-prose`.
    pub body_html: String,
    /// Hierarchical `<h2>`/`<h3>` Table of Contents extracted from the body.
    pub auto_toc: Vec<WikiTocEntry>,
    /// True if at least one lead infobox table was detected and floated.
    pub has_infobox: bool,
}

/// Formats a distilled wiki article body for Pergamon's dedicated Wiki Article View.
#[must_use]
pub fn format_wiki_article_html(raw_html: &str, doc_title: &str) -> FormattedWikiArticle {
    let cleaned = strip_leading_wiki_noise(raw_html, doc_title);
    let cleaned = strip_trailing_hidden_categories(&cleaned);
    let (with_tables, has_infobox) = classify_wiki_tables(&cleaned);
    let with_figures = classify_wiki_figures(&with_tables);
    let (with_headings, auto_toc) = ensure_heading_ids_and_extract_toc(&with_figures);
    let with_refs = mark_references_lists(&with_headings);
    let final_html = tag_external_links(&with_refs);

    FormattedWikiArticle {
        body_html: final_html,
        auto_toc,
        has_infobox,
    }
}

/// Strips MediaWiki ZIM `Hidden categories:<ul>...</ul>` editor maintenance noise
/// (e.g. "Articles with short description", "Use dmy dates from...") that Kiwix ZIMs
/// append to WikiMed and MDWiki articles.
fn strip_trailing_hidden_categories(html: &str) -> String {
    let marker = "Hidden categories:";
    let Some(start) = html.rfind(marker) else {
        return html.to_owned();
    };
    let after = &html[start + marker.len()..];
    let trimmed = after.trim_start();
    if let Some(ul_end_rel) = trimmed.find("</ul>")
        && trimmed.starts_with("<ul")
    {
        let ws_len = after.len() - trimmed.len();
        let remove_end = start + marker.len() + ws_len + ul_end_rel + "</ul>".len();
        let mut out = String::with_capacity(html.len());
        out.push_str(&html[..start]);
        out.push_str(&html[remove_end..]);
        return out;
    }
    html.to_owned()
}

/// Strips leading empty `<a></a>` / `<p></p>` / whitespace noise and any
/// leading `<h1>` whose plain text matches `doc_title`.
fn strip_leading_wiki_noise(html: &str, doc_title: &str) -> String {
    let mut rest = html;
    let target_title = normalize_plain_text(doc_title);

    loop {
        let trimmed = rest.trim_start();
        if trimmed.len() != rest.len() {
            rest = trimmed;
        }
        // Strip empty leading `<a></a>` or `<a ...></a>`
        if let Some(after) = strip_empty_tag_prefix(rest, "a") {
            rest = after;
            continue;
        }
        // Strip empty leading `<p></p>`
        if let Some(after) = strip_empty_tag_prefix(rest, "p") {
            rest = after;
            continue;
        }
        // Strip leading `<h1>...</h1>` matching doc_title
        if let Some(after) = strip_matching_h1_prefix(rest, &target_title) {
            rest = after;
            continue;
        }
        break;
    }

    // Also handle `<section><p></p>...` where empty `<p></p>` or matching `<h1>`
    // sits immediately inside a leading `<section>` wrapper.
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("<section") {
        if let Some(open_end) = rest.find('>') {
            let open_tag = &rest[..=open_end];
            let mut inner = &rest[open_end + 1..];
            let mut changed = false;
            loop {
                let trimmed = inner.trim_start();
                if let Some(after) = strip_empty_tag_prefix(trimmed, "a") {
                    inner = after;
                    changed = true;
                    continue;
                }
                if let Some(after) = strip_empty_tag_prefix(trimmed, "p") {
                    inner = after;
                    changed = true;
                    continue;
                }
                if let Some(after) = strip_matching_h1_prefix(trimmed, &target_title) {
                    inner = after;
                    changed = true;
                    continue;
                }
                break;
            }
            if changed {
                let mut out = String::with_capacity(open_tag.len() + inner.len());
                out.push_str(open_tag);
                out.push_str(inner);
                return out;
            }
        }
    }

    rest.to_owned()
}

fn strip_empty_tag_prefix<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let lower = s.to_ascii_lowercase();
    let open_prefix = format!("<{tag}");
    if !lower.starts_with(&open_prefix) {
        return None;
    }
    let next_byte = lower.as_bytes().get(open_prefix.len())?;
    if !matches!(next_byte, b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/') {
        return None;
    }
    let open_end = s.find('>')?;
    let after_open = &s[open_end + 1..];
    let close_tag = format!("</{tag}>");
    let after_ws = after_open.trim_start();
    if after_ws.len() >= close_tag.len()
        && after_ws[..close_tag.len()].eq_ignore_ascii_case(&close_tag)
    {
        return Some(&after_ws[close_tag.len()..]);
    }
    None
}

fn strip_matching_h1_prefix<'a>(s: &'a str, target_title_norm: &str) -> Option<&'a str> {
    if target_title_norm.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if !lower.starts_with("<h1") {
        return None;
    }
    let next_byte = lower.as_bytes().get(3)?;
    if !matches!(next_byte, b'>' | b' ' | b'\t' | b'\n' | b'\r') {
        return None;
    }
    let open_end = s.find('>')?;
    let rest = &s[open_end + 1..];
    let rest_lower = rest.to_ascii_lowercase();
    let close_pos = rest_lower.find("</h1>")?;
    let inner_norm = normalize_plain_text(&strip_tags(&rest[..close_pos]));
    if inner_norm == target_title_norm {
        Some(rest[close_pos + 5..].trim_start())
    } else {
        None
    }
}

/// Scans top-level `<table>...</table>` elements (accurately tracking nested
/// `<table>` depth). Any infobox-shaped table appearing before the first `<h2>`
/// is wrapped in `<aside class="wiki-infobox-wrap"><table class="wiki-infobox">`.
/// All other top-level tables are wrapped in `<div class="wiki-table-wrap"><table class="wiki-table">`.
fn classify_wiki_tables(html: &str) -> (String, bool) {
    let lower = html.to_ascii_lowercase();
    let first_h2_pos = find_first_tag(&lower, "h2").unwrap_or(html.len());

    let mut out = String::with_capacity(html.len() + 256);
    let mut cursor = 0usize;
    let mut has_infobox = false;
    let mut lead_infobox_count = 0usize;

    while let Some((tbl_start, tbl_open_end, tbl_end)) = find_next_top_level_table(html, &lower, cursor) {
        out.push_str(&html[cursor..tbl_start]);

        let open_tag = &html[tbl_start..=tbl_open_end];
        let inner = &html[tbl_open_end + 1..tbl_end - 8]; // exclude trailing </table>
        let in_lead = tbl_start < first_h2_pos;

        let is_lead_infobox = in_lead && lead_infobox_count < 3 && looks_like_infobox(inner);
        let is_section_sidebar = !in_lead && looks_like_section_sidebar(inner);

        if is_lead_infobox || is_section_sidebar {
            has_infobox = true;
            if in_lead {
                lead_infobox_count += 1;
            }
            out.push_str("<aside class=\"wiki-infobox-wrap\">");
            out.push_str(&inject_class(open_tag, "wiki-infobox"));
            out.push_str(inner);
            out.push_str("</table></aside>");
        } else {
            out.push_str("<div class=\"wiki-table-wrap\">");
            out.push_str(&inject_class(open_tag, "wiki-table"));
            out.push_str(inner);
            out.push_str("</table></div>");
        }

        cursor = tbl_end;
    }

    out.push_str(&html[cursor..]);
    (out, has_infobox)
}

/// Finds the next top-level `<table>...</table>` starting at or after `from`,
/// returning `(start_byte, open_tag_gt_byte, end_byte_exclusive)`.
fn find_next_top_level_table(html: &str, lower: &str, from: usize) -> Option<(usize, usize, usize)> {
    let tbl_start = find_tag_from(lower, "table", from)?;
    let open_end = html[tbl_start..].find('>')? + tbl_start;

    let mut depth = 1usize;
    let mut pos = open_end + 1;
    while pos < lower.len() {
        let next_open = find_tag_from(lower, "table", pos);
        let next_close = lower[pos..].find("</table>").map(|i| pos + i);

        match (next_open, next_close) {
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                pos = html[o..].find('>').map_or(o + 6, |gt| o + gt + 1);
            }
            (_, Some(c)) => {
                depth -= 1;
                pos = c + 8;
                if depth == 0 {
                    return Some((tbl_start, open_end, pos));
                }
            }
            _ => {
                // Unclosed table — treat rest of string as table body
                return None;
            }
        }
    }
    None
}

/// Heuristic for whether a lead-section `<table>` is a MediaWiki infobox,
/// taxobox, drugbox, chembox, or summary sidebar rather than a wide data table.
fn looks_like_infobox(inner_html: &str) -> bool {
    let (row_count, max_cells_in_row, has_caption, has_colspan_two, has_kv_row) =
        inspect_table_shape(inner_html);

    if row_count == 0 {
        return false;
    }

    // Wide multi-column tables (4+ columns in a single row) are data tables, not infoboxes.
    if max_cells_in_row >= 4 {
        return false;
    }

    // Classic infobox signatures:
    // 1. Caption or colspan="2" header/image row with <= 3 columns per row
    // 2. Key-value vertical table (<th>label</th><td>value</td>) with >= 2 rows
    // 3. Compact 1-or-2 column lead summary box (e.g., taxobox / sidebar) with >= 2 rows
    has_caption || has_colspan_two || has_kv_row || (max_cells_in_row <= 2 && row_count >= 2)
}

/// Heuristic for whether a body-section `<table>` (after the first `<h2>`) is a
/// 1-column vertical MediaWiki sidebar box (e.g., `Timelines of World War II`,
/// campaignbox, or series navbox) rather than a multi-column data table.
fn looks_like_section_sidebar(inner_html: &str) -> bool {
    let (row_count, max_cells_in_row, _, _, _) = inspect_table_shape(inner_html);
    max_cells_in_row == 1 && row_count >= 2
}

fn inspect_table_shape(inner_html: &str) -> (usize, usize, bool, bool, bool) {
    let lower = inner_html.to_ascii_lowercase();

    // Strip any nested <table>...</table> before inspecting top-level columns/rows
    let stripped_nested = strip_nested_tables(&lower);

    // Count top-level rows and maximum direct cell count per row
    let mut row_count = 0usize;
    let mut max_cells_in_row = 0usize;
    let mut has_colspan_two = false;
    let mut has_kv_row = false;

    let mut pos = 0usize;
    while let Some(tr_start) = find_tag_from(&stripped_nested, "tr", pos) {
        let Some(tr_gt) = stripped_nested[tr_start..].find('>') else {
            break;
        };
        let row_body_start = tr_start + tr_gt + 1;
        let row_end = stripped_nested[row_body_start..]
            .find("</tr>")
            .map_or(stripped_nested.len(), |i| row_body_start + i);
        let row = &stripped_nested[row_body_start..row_end];
        row_count += 1;

        let th_count = count_tag_occurrences(row, "th");
        let td_count = count_tag_occurrences(row, "td");
        let cell_count = th_count + td_count;
        if cell_count > max_cells_in_row {
            max_cells_in_row = cell_count;
        }
        if th_count == 1 && td_count == 1 {
            has_kv_row = true;
        }
        if row.contains("colspan=\"2\"") || row.contains("colspan='2'") || row.contains("colspan=2") {
            has_colspan_two = true;
        }

        pos = if row_end + 5 <= stripped_nested.len() {
            row_end + 5
        } else {
            stripped_nested.len()
        };
    }

    let has_caption = find_first_tag(&stripped_nested, "caption").is_some();
    (
        row_count,
        max_cells_in_row,
        has_caption,
        has_colspan_two,
        has_kv_row,
    )
}

fn strip_nested_tables(lower: &str) -> String {
    let mut out = String::with_capacity(lower.len());
    let mut cursor = 0usize;
    while let Some((start, _, end)) = find_next_top_level_table(lower, lower, cursor) {
        out.push_str(&lower[cursor..start]);
        cursor = end;
    }
    out.push_str(&lower[cursor..]);
    out
}

/// Classifies `<figure>` elements outside infoboxes as `.wiki-thumb` (when they
/// contain an `<img>`) or `.wiki-thumb-empty` (text-only stripped image stubs).
fn classify_wiki_figures(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 128);
    let mut cursor = 0usize;
    let mut in_infobox_aside = 0usize;

    while cursor < html.len() {
        let next_fig = find_tag_from(&lower, "figure", cursor);
        let next_aside_open = lower[cursor..]
            .find("<aside class=\"wiki-infobox-wrap\">")
            .map(|i| cursor + i);
        let next_aside_close = lower[cursor..].find("</aside>").map(|i| cursor + i);

        // Pick earliest event
        let mut earliest: Option<(usize, u8)> = None;
        for (pos, kind) in [
            (next_fig, 0u8),
            (next_aside_open, 1u8),
            (next_aside_close, 2u8),
        ] {
            if let Some(p) = pos {
                if earliest.is_none_or(|(ep, _)| p < ep) {
                    earliest = Some((p, kind));
                }
            }
        }

        let Some((pos, kind)) = earliest else {
            out.push_str(&html[cursor..]);
            break;
        };

        match kind {
            1 => {
                let end = pos + "<aside class=\"wiki-infobox-wrap\">".len();
                out.push_str(&html[cursor..end]);
                in_infobox_aside += 1;
                cursor = end;
            }
            2 => {
                let end = pos + "</aside>".len();
                out.push_str(&html[cursor..end]);
                in_infobox_aside = in_infobox_aside.saturating_sub(1);
                cursor = end;
            }
            _ => {
                out.push_str(&html[cursor..pos]);
                let Some(gt_rel) = html[pos..].find('>') else {
                    out.push_str(&html[pos..]);
                    break;
                };
                let open_end = pos + gt_rel;
                let Some(close_rel) = lower[open_end + 1..].find("</figure>") else {
                    out.push_str(&html[pos..]);
                    break;
                };
                let fig_end = open_end + 1 + close_rel + 9;
                if in_infobox_aside > 0 {
                    out.push_str(&html[pos..fig_end]);
                } else {
                    let open_tag = &html[pos..=open_end];
                    let inner = &html[open_end + 1..fig_end - 9];
                    let inner_lower = &lower[open_end + 1..fig_end - 9];
                    let has_img = find_first_tag(inner_lower, "img").is_some();
                    let cls = if has_img {
                        "wiki-thumb"
                    } else {
                        "wiki-thumb-empty"
                    };
                    out.push_str(&inject_class(open_tag, cls));
                    out.push_str(inner);
                    out.push_str("</figure>");
                }
                cursor = fig_end;
            }
        }
    }

    out
}

/// Ensures every `<h2>` and `<h3>` heading (outside tables) has a unique `id`
/// attribute and extracts a hierarchical [`WikiTocEntry`] list.
fn ensure_heading_ids_and_extract_toc(html: &str) -> (String, Vec<WikiTocEntry>) {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 256);
    let mut toc = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut cursor = 0usize;
    let mut table_depth = 0usize;

    while cursor < html.len() {
        let next_h2 = find_tag_from(&lower, "h2", cursor);
        let next_h3 = find_tag_from(&lower, "h3", cursor);
        let next_tbl_open = find_tag_from(&lower, "table", cursor);
        let next_tbl_close = lower[cursor..].find("</table>").map(|i| cursor + i);

        let mut earliest: Option<(usize, u8)> = None;
        for (pos, kind) in [
            (next_h2, 2u8),
            (next_h3, 3u8),
            (next_tbl_open, 10u8),
            (next_tbl_close, 11u8),
        ] {
            if let Some(p) = pos {
                if earliest.is_none_or(|(ep, _)| p < ep) {
                    earliest = Some((p, kind));
                }
            }
        }

        let Some((pos, kind)) = earliest else {
            out.push_str(&html[cursor..]);
            break;
        };

        match kind {
            10 => {
                let end = html[pos..].find('>').map_or(html.len(), |gt| pos + gt + 1);
                out.push_str(&html[cursor..end]);
                table_depth += 1;
                cursor = end;
            }
            11 => {
                let end = pos + 8;
                out.push_str(&html[cursor..end]);
                table_depth = table_depth.saturating_sub(1);
                cursor = end;
            }
            level @ (2 | 3) => {
                out.push_str(&html[cursor..pos]);
                let Some(gt_rel) = html[pos..].find('>') else {
                    out.push_str(&html[pos..]);
                    break;
                };
                let open_end = pos + gt_rel;
                let close_tag = if level == 2 { "</h2>" } else { "</h3>" };
                let Some(close_rel) = lower[open_end + 1..].find(close_tag) else {
                    out.push_str(&html[pos..]);
                    break;
                };
                let heading_end = open_end + 1 + close_rel + close_tag.len();
                let open_tag = &html[pos..=open_end];
                let inner = &html[open_end + 1..heading_end - close_tag.len()];

                if table_depth > 0 {
                    out.push_str(&html[pos..heading_end]);
                    cursor = heading_end;
                    continue;
                }

                let title = decode_basic_entities(&strip_tags(inner)).trim().to_owned();
                if title.is_empty() {
                    out.push_str(&html[pos..heading_end]);
                    cursor = heading_end;
                    continue;
                }

                let existing_id = extract_attr(open_tag, "id");
                let id = if let Some(eid) = existing_id.filter(|s| !s.is_empty()) {
                    used_ids.insert(eid.clone());
                    out.push_str(open_tag);
                    eid
                } else {
                    let base = slugify_heading(&title);
                    let unique = make_unique_id(&base, &mut used_ids);
                    out.push_str(&inject_id(open_tag, &unique));
                    unique
                };

                out.push_str(inner);
                out.push_str(close_tag);
                toc.push(WikiTocEntry { level, id, title });
                cursor = heading_end;
            }
            _ => unreachable!(),
        }
    }

    (out, toc)
}

/// Tags `<ol>` elements immediately following a "References", "Notes",
/// "Citations", or "Footnotes" `<h2>` heading with `class="wiki-references"`.
fn mark_references_lists(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 64);
    let mut cursor = 0usize;

    while let Some(h2_pos) = find_tag_from(&lower, "h2", cursor) {
        let Some(gt_rel) = html[h2_pos..].find('>') else {
            break;
        };
        let open_end = h2_pos + gt_rel;
        let Some(close_rel) = lower[open_end + 1..].find("</h2>") else {
            break;
        };
        let h2_end = open_end + 1 + close_rel + 5;
        let title_norm = normalize_plain_text(&strip_tags(&html[open_end + 1..h2_end - 5]));

        out.push_str(&html[cursor..h2_end]);
        cursor = h2_end;

        if matches!(
            title_norm.as_str(),
            "references" | "notes" | "citations" | "footnotes" | "notes and references"
        ) {
            // Look ahead past whitespace for an immediate `<ol>`
            let after_ws_len = html[cursor..].len() - html[cursor..].trim_start().len();
            let ol_start = cursor + after_ws_len;
            if lower[ol_start..].starts_with("<ol")
                && lower
                    .as_bytes()
                    .get(ol_start + 3)
                    .is_some_and(|b| matches!(b, b'>' | b' ' | b'\t' | b'\n' | b'\r'))
            {
                if let Some(ol_gt_rel) = html[ol_start..].find('>') {
                    let ol_open_end = ol_start + ol_gt_rel;
                    out.push_str(&html[cursor..ol_start]);
                    out.push_str(&inject_class(&html[ol_start..=ol_open_end], "wiki-references"));
                    cursor = ol_open_end + 1;
                }
            }
        }
    }

    out.push_str(&html[cursor..]);
    out
}

/// Marks external `http://` / `https://` links with `class="wiki-ext-link"` so
/// offline readers can distinguish internal wiki links from external web citations.
fn tag_external_links(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() + 256);
    let mut cursor = 0usize;

    while let Some(a_pos) = find_tag_from(&lower, "a", cursor) {
        let Some(gt_rel) = html[a_pos..].find('>') else {
            break;
        };
        let open_end = a_pos + gt_rel;
        let open_tag = &html[a_pos..=open_end];
        let open_lower = &lower[a_pos..=open_end];

        let is_external = open_lower.contains("href=\"http://")
            || open_lower.contains("href=\"https://")
            || open_lower.contains("href='http://")
            || open_lower.contains("href='https://");

        out.push_str(&html[cursor..a_pos]);
        if is_external {
            let tagged = inject_class(open_tag, "wiki-ext-link");
            if let Some(gt) = tagged.rfind('>') {
                out.push_str(&tagged[..gt]);
                out.push_str(" target=\"_blank\" rel=\"noopener noreferrer\">");
            } else {
                out.push_str(&tagged);
            }
        } else {
            out.push_str(open_tag);
        }
        cursor = open_end + 1;
    }

    out.push_str(&html[cursor..]);
    out
}

// ---------------------------------------------------------------------------
// Small HTML string helpers (zero dependencies, byte-safe)
// ---------------------------------------------------------------------------

fn find_first_tag(lower: &str, tag: &str) -> Option<usize> {
    find_tag_from(lower, tag, 0)
}

fn find_tag_from(lower: &str, tag: &str, mut from: usize) -> Option<usize> {
    let needle = format!("<{tag}");
    let bytes = lower.as_bytes();
    while from < lower.len() {
        let rel = lower[from..].find(&needle)?;
        let pos = from + rel;
        let after = pos + needle.len();
        if bytes
            .get(after)
            .is_some_and(|b| matches!(b, b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/'))
        {
            return Some(pos);
        }
        from = after;
    }
    None
}

fn count_tag_occurrences(lower: &str, tag: &str) -> usize {
    let mut count = 0usize;
    let mut from = 0usize;
    while let Some(pos) = find_tag_from(lower, tag, from) {
        count += 1;
        from = pos + tag.len() + 1;
    }
    count
}

fn inject_class(open_tag: &str, cls: &str) -> String {
    let lower = open_tag.to_ascii_lowercase();
    if let Some(cpos) = lower.find("class=\"") {
        let insert_at = cpos + 7;
        let mut out = String::with_capacity(open_tag.len() + cls.len() + 1);
        out.push_str(&open_tag[..insert_at]);
        out.push_str(cls);
        out.push(' ');
        out.push_str(&open_tag[insert_at..]);
        return out;
    }
    if let Some(gt) = open_tag.rfind('>') {
        let mut out = String::with_capacity(open_tag.len() + cls.len() + 9);
        out.push_str(&open_tag[..gt]);
        out.push_str(" class=\"");
        out.push_str(cls);
        out.push_str("\">");
        return out;
    }
    open_tag.to_owned()
}

fn inject_id(open_tag: &str, id: &str) -> String {
    if let Some(gt) = open_tag.rfind('>') {
        let mut out = String::with_capacity(open_tag.len() + id.len() + 6);
        out.push_str(&open_tag[..gt]);
        out.push_str(" id=\"");
        out.push_str(id);
        out.push_str("\">");
        return out;
    }
    open_tag.to_owned()
}

fn extract_attr(open_tag: &str, attr: &str) -> Option<String> {
    let lower = open_tag.to_ascii_lowercase();
    let needle = format!("{attr}=\"");
    let start = lower.find(&needle)? + needle.len();
    let end = open_tag[start..].find('"')? + start;
    Some(open_tag[start..end].to_owned())
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}

fn normalize_plain_text(s: &str) -> String {
    decode_basic_entities(s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn slugify_heading(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "section".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn make_unique_id(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut n = 2usize;
    loop {
        let cand = format!("{base}-{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_floats_lead_infobox_with_nested_table() {
        let html = r#"<a></a><section><p></p><table><caption>Acetylsalicylic acid</caption><tbody><tr><td colspan="2"><table><tbody><tr><td><img src="/asset/x.png"></td></tr></tbody></table></td></tr><tr><th>Trade names</th><td>Bayer Aspirin</td></tr></tbody></table><p>Aspirin is a medication.</p><h2 id="medical-uses">Medical uses</h2><table><thead><tr><th>A</th><th>B</th><th>C</th><th>D</th></tr></thead><tbody><tr><td>1</td><td>2</td><td>3</td><td>4</td></tr></tbody></table></section>"#;
        let res = format_wiki_article_html(html, "Aspirin");
        assert!(res.has_infobox);
        assert!(res.body_html.contains(r#"<aside class="wiki-infobox-wrap"><table class="wiki-infobox"><caption>Acetylsalicylic acid</caption>"#));
        // Nested table inside infobox should NOT be wrapped as a body table
        assert!(!res.body_html.contains(r#"<div class="wiki-table-wrap"><table class="wiki-table"><tbody><tr><td><img"#));
        // Body table after h2 IS wrapped in wiki-table-wrap
        assert!(res.body_html.contains(r#"<div class="wiki-table-wrap"><table class="wiki-table"><thead>"#));
        assert_eq!(res.auto_toc.len(), 1);
        assert_eq!(res.auto_toc[0].id, "medical-uses");
        assert_eq!(res.auto_toc[0].title, "Medical uses");
    }

    #[test]
    fn strips_leading_anchor_and_duplicate_h1() {
        let html = r#"<a></a><h1 id="botany">Botany</h1><p><b>Botany</b> is the scientific study of plant life.</p><h2>History</h2><h3>Ancient era</h3><p>Text.</p>"#;
        let res = format_wiki_article_html(html, "Botany");
        assert!(!res.has_infobox);
        assert!(!res.body_html.contains("<h1"));
        assert!(res.body_html.starts_with("<p><b>Botany</b>"));
        assert_eq!(res.auto_toc.len(), 2);
        assert_eq!(res.auto_toc[0], WikiTocEntry { level: 2, id: "history".into(), title: "History".into() });
        assert_eq!(res.auto_toc[1], WikiTocEntry { level: 3, id: "ancient-era".into(), title: "Ancient era".into() });
        assert!(res.body_html.contains(r#"<h2 id="history">History</h2>"#));
        assert!(res.body_html.contains(r#"<h3 id="ancient-era">Ancient era</h3>"#));
    }

    #[test]
    fn classifies_figures_and_references_list() {
        let html = r#"<figure><img src="/asset/a.png"><figcaption>Real image</figcaption></figure><figure><figcaption>Missing image</figcaption></figure><h2 id="references">References</h2><ol><li>Ref 1</li></ol>"#;
        let res = format_wiki_article_html(html, "Test");
        assert!(res.body_html.contains(r#"<figure class="wiki-thumb"><img"#));
        assert!(res.body_html.contains(r#"<figure class="wiki-thumb-empty"><figcaption>Missing image"#));
        assert!(res.body_html.contains(r#"<ol class="wiki-references"><li>Ref 1</li></ol>"#));
    }

    #[test]
    fn wide_lead_table_is_not_treated_as_infobox() {
        let html = r#"<table><tr><th>Col1</th><th>Col2</th><th>Col3</th><th>Col4</th></tr><tr><td>1</td><td>2</td><td>3</td><td>4</td></tr></table><p>Intro</p>"#;
        let res = format_wiki_article_html(html, "Wide Table");
        assert!(!res.has_infobox);
        assert!(res.body_html.contains(r#"<div class="wiki-table-wrap"><table class="wiki-table">"#));
    }

    #[test]
    fn floats_one_column_vertical_sidebar_in_later_section() {
        let html = r#"<p>Lead paragraph.</p><h2>Start and end dates</h2><table><tbody><tr><th>Timelines of World War II</th></tr><tr><th>Chronological</th></tr><tr><td>1939–1945</td></tr></tbody></table><p>The war began on 1 September 1939.</p>"#;
        let res = format_wiki_article_html(html, "World War II");
        assert!(res.has_infobox);
        assert!(res.body_html.contains(r#"<aside class="wiki-infobox-wrap"><table class="wiki-infobox"><tbody><tr><th>Timelines of World War II</th></tr>"#));
    }
}
