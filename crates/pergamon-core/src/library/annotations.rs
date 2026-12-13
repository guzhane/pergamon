//! Text highlights and margin notes stored in `library.db`, plus HTML-safe inline highlight rendering.

use std::io::{Error as IoError, ErrorKind};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{LibraryDb, utc_now_iso8601, uuidv7};

/// Supported highlight color names.
pub const ALLOWED_COLORS: [&str; 4] = ["yellow", "green", "blue", "rose"];

/// Maximum allowed character length for a pack identifier.
pub const MAX_PACK_ID_CHARS: usize = 256;

/// Maximum allowed character length for a document slug.
pub const MAX_SLUG_CHARS: usize = 256;

/// Maximum allowed character length for a document title.
pub const MAX_DOC_TITLE_CHARS: usize = 500;

/// Maximum allowed character length for a highlighted text quote.
pub const MAX_TEXT_QUOTE_CHARS: usize = 2000;

/// Maximum allowed character length for prefix/suffix disambiguation context.
pub const MAX_CONTEXT_CHARS: usize = 200;

/// Maximum allowed character length for a margin note body.
pub const MAX_NOTE_BODY_CHARS: usize = 8000;

/// Maximum number of annotations highlighted inline in a single document render pass.
pub const MAX_INLINE_HIGHLIGHTS: usize = 200;

/// Maximum rows returned by `list_annotations_for_doc` and `list_annotations_for_profile`.
pub const MAX_ANNOTATIONS_QUERY_LIMIT: usize = 500;

/// A persisted text highlight and/or margin note attached to a document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub annotation_id: String,
    pub profile_id: String,
    pub pack_id: String,
    pub slug: String,
    pub doc_title: String,
    pub text_quote: String,
    pub prefix: String,
    pub suffix: String,
    pub note_body: String,
    pub color: String,
    pub is_public: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// Input payload for creating a new text highlight or margin note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAnnotation {
    pub profile_id: String,
    pub pack_id: String,
    pub slug: String,
    pub doc_title: String,
    pub text_quote: String,
    pub prefix: String,
    pub suffix: String,
    pub note_body: String,
    pub color: String,
    pub is_public: bool,
}

/// Normalizes a highlight color to one of `"yellow"`, `"green"`, `"blue"`, or `"rose"`.
/// Unknown or empty values default to `"yellow"`.
#[must_use]
pub fn normalize_color(color: &str) -> &'static str {
    match color.trim().to_ascii_lowercase().as_str() {
        "yellow" => "yellow",
        "green" => "green",
        "blue" => "blue",
        "rose" => "rose",
        _ => "yellow",
    }
}

impl LibraryDb {
    /// Creates a new highlight and/or margin note in `library.db`.
    pub fn create_annotation(&self, input: NewAnnotation) -> Result<Annotation> {
        let profile_id = input.profile_id.trim();
        let pack_id = input.pack_id.trim();
        let slug = input.slug.trim();
        let text_quote = input.text_quote.trim();
        let prefix = if input.prefix.trim().is_empty() {
            ""
        } else {
            input.prefix.trim_start()
        };
        let suffix = if input.suffix.trim().is_empty() {
            ""
        } else {
            input.suffix.trim_end()
        };
        let note_body = input.note_body.trim();

        if profile_id.is_empty() {
            return Err(invalid_input("profile_id must not be empty"));
        }
        if pack_id.is_empty() {
            return Err(invalid_input("pack_id must not be empty"));
        }
        if pack_id.chars().count() > MAX_PACK_ID_CHARS {
            return Err(invalid_input("pack_id must be 256 characters or fewer"));
        }
        if slug.is_empty() {
            return Err(invalid_input("slug must not be empty"));
        }
        if slug.chars().count() > MAX_SLUG_CHARS {
            return Err(invalid_input("slug must be 256 characters or fewer"));
        }
        if text_quote.is_empty() && note_body.is_empty() {
            return Err(invalid_input(
                "either text_quote or note_body must be provided",
            ));
        }
        if text_quote.chars().count() > MAX_TEXT_QUOTE_CHARS {
            return Err(invalid_input("text_quote must be 2000 characters or fewer"));
        }
        if prefix.chars().count() > MAX_CONTEXT_CHARS {
            return Err(invalid_input("prefix must be 200 characters or fewer"));
        }
        if suffix.chars().count() > MAX_CONTEXT_CHARS {
            return Err(invalid_input("suffix must be 200 characters or fewer"));
        }
        if note_body.chars().count() > MAX_NOTE_BODY_CHARS {
            return Err(invalid_input("note_body must be 8000 characters or fewer"));
        }

        let doc_title = {
            let trimmed = input.doc_title.trim();
            if trimmed.is_empty() {
                slug.to_owned()
            } else {
                if trimmed.chars().count() > MAX_DOC_TITLE_CHARS {
                    return Err(invalid_input("doc_title must be 500 characters or fewer"));
                }
                trimmed.to_owned()
            }
        };
        let color = normalize_color(&input.color).to_owned();
        let annotation_id = uuidv7();
        let now = utc_now_iso8601();

        let conn = self.conn();
        conn.execute(
            "INSERT INTO annotations \
             (annotation_id, profile_id, pack_id, slug, doc_title, text_quote, prefix, suffix, \
              note_body, color, is_public, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                annotation_id,
                profile_id,
                pack_id,
                slug,
                doc_title,
                text_quote,
                prefix,
                suffix,
                note_body,
                color,
                i64::from(input.is_public),
                now,
                now,
            ],
        )?;

        Ok(Annotation {
            annotation_id,
            profile_id: profile_id.to_owned(),
            pack_id: pack_id.to_owned(),
            slug: slug.to_owned(),
            doc_title,
            text_quote: text_quote.to_owned(),
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
            note_body: note_body.to_owned(),
            color,
            is_public: input.is_public,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Updates an existing annotation owned by `profile_id`.
    ///
    /// Returns `Ok(true)` if a matching row was updated, or `Ok(false)` if not found
    /// or owned by another profile.
    pub fn update_annotation(
        &self,
        profile_id: &str,
        annotation_id: &str,
        note_body: &str,
        color: &str,
        is_public: bool,
    ) -> Result<bool> {
        let trimmed_body = note_body.trim();
        if trimmed_body.chars().count() > MAX_NOTE_BODY_CHARS {
            return Err(invalid_input("note_body must be 8000 characters or fewer"));
        }

        let annotation_id = annotation_id.trim();
        let profile_id = profile_id.trim();
        let normalized_color = normalize_color(color);
        let updated_at = utc_now_iso8601();

        let conn = self.conn();
        if trimmed_body.is_empty() {
            let existing_quote: Option<String> = conn
                .query_row(
                    "SELECT text_quote FROM annotations \
                     WHERE annotation_id = ?1 AND profile_id = ?2",
                    params![annotation_id, profile_id],
                    |row| row.get(0),
                )
                .optional()?;
            match existing_quote {
                None => return Ok(false),
                Some(quote) if quote.trim().is_empty() => {
                    return Err(invalid_input(
                        "either text_quote or note_body must be provided",
                    ));
                }
                Some(_) => {}
            }
        }

        let changed = conn.execute(
            "UPDATE annotations \
             SET note_body = ?1, color = ?2, is_public = ?3, updated_at = ?4 \
             WHERE annotation_id = ?5 AND profile_id = ?6",
            params![
                trimmed_body,
                normalized_color,
                i64::from(is_public),
                updated_at,
                annotation_id,
                profile_id,
            ],
        )?;

        Ok(changed > 0)
    }

    /// Deletes an annotation owned by `profile_id`.
    ///
    /// Returns `Ok(true)` if a row was deleted, or `Ok(false)` if not found
    /// or owned by another profile.
    pub fn delete_annotation(&self, profile_id: &str, annotation_id: &str) -> Result<bool> {
        let conn = self.conn();
        let changed = conn.execute(
            "DELETE FROM annotations WHERE annotation_id = ?1 AND profile_id = ?2",
            params![annotation_id.trim(), profile_id.trim()],
        )?;
        Ok(changed > 0)
    }

    /// Lists annotations for a document `(pack_id, slug)` visible to `profile_id`:
    /// those owned by `profile_id` or marked `is_public = 1`, ordered oldest-first,
    /// capped at [`MAX_ANNOTATIONS_QUERY_LIMIT`] (500).
    pub fn list_annotations_for_doc(
        &self,
        profile_id: &str,
        pack_id: &str,
        slug: &str,
    ) -> Result<Vec<Annotation>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT annotation_id, profile_id, pack_id, slug, doc_title, text_quote, \
                    prefix, suffix, note_body, color, is_public, created_at, updated_at \
             FROM annotations \
             WHERE pack_id = ?1 AND slug = ?2 AND (profile_id = ?3 OR is_public = 1) \
             ORDER BY created_at ASC, annotation_id ASC \
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                pack_id.trim(),
                slug.trim(),
                profile_id.trim(),
                MAX_ANNOTATIONS_QUERY_LIMIT as i64,
            ],
            map_annotation_row,
        )?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists annotations owned by `profile_id`, newest `updated_at` first, capped at
    /// [`MAX_ANNOTATIONS_QUERY_LIMIT`] (500).
    ///
    /// When `query` is non-empty, filters by case-insensitive substring match over
    /// `doc_title`, `text_quote`, and `note_body`.
    pub fn list_annotations_for_profile(
        &self,
        profile_id: &str,
        query: Option<&str>,
    ) -> Result<Vec<Annotation>> {
        let needle = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let sql_limit = if needle.is_some() {
            (MAX_ANNOTATIONS_QUERY_LIMIT * 10) as i64
        } else {
            MAX_ANNOTATIONS_QUERY_LIMIT as i64
        };

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT annotation_id, profile_id, pack_id, slug, doc_title, text_quote, \
                    prefix, suffix, note_body, color, is_public, created_at, updated_at \
             FROM annotations \
             WHERE profile_id = ?1 \
             ORDER BY updated_at DESC, annotation_id DESC \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![profile_id.trim(), sql_limit], map_annotation_row)?;

        let mut out = Vec::new();
        for row in rows {
            let ann = row?;
            if let Some(ref q) = needle {
                let matched = ann.doc_title.to_lowercase().contains(q)
                    || ann.text_quote.to_lowercase().contains(q)
                    || ann.note_body.to_lowercase().contains(q);
                if !matched {
                    continue;
                }
            }
            out.push(ann);
            if out.len() >= MAX_ANNOTATIONS_QUERY_LIMIT {
                break;
            }
        }
        Ok(out)
    }
}

fn map_annotation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Annotation> {
    let is_public_int: i64 = row.get(10)?;
    Ok(Annotation {
        annotation_id: row.get(0)?,
        profile_id: row.get(1)?,
        pack_id: row.get(2)?,
        slug: row.get(3)?,
        doc_title: row.get(4)?,
        text_quote: row.get(5)?,
        prefix: row.get(6)?,
        suffix: row.get(7)?,
        note_body: row.get(8)?,
        color: row.get(9)?,
        is_public: is_public_int != 0,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn invalid_input(msg: &str) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg))
}

#[derive(Clone, Debug)]
enum HtmlToken {
    Tag(String),
    Text {
        content: String,
        highlightable: bool,
    },
}

struct TextTokenView {
    tok_idx: usize,
    plain_start: usize,
    plain_end: usize,
    decoded_view: DecodedText,
    highlightable: bool,
    /// Non-overlapping accepted raw highlight spans `(raw_start, raw_end, ann_idx)` sorted by `raw_start`.
    spans: Vec<(usize, usize, usize)>,
}

/// Safely wraps matching `text_quote` occurrences inside HTML text segments with
/// `<mark class="hl hl-{color}" data-annotation-id="{id}">...</mark>`.
///
/// HTML tags, attributes, comments, `<script>`/`<style>`/`<textarea>`/`<svg>`/`<math>` blocks,
/// and already-highlighted `<mark>` spans are never corrupted. `tokenize_html` and entity
/// decoding run once per document (`O(doc_len + N)`), capped at [`MAX_INLINE_HIGHLIGHTS`] (200)
/// annotations.
#[must_use]
pub fn apply_inline_highlights(html: &str, annotations: &[Annotation]) -> String {
    if html.is_empty() || annotations.is_empty() {
        return html.to_owned();
    }

    let tokens = tokenize_html(html);

    // Precompute entity-decoded plain text and boundary maps ONCE across the entire document.
    let mut plain = String::with_capacity(html.len());
    let mut token_views: Vec<TextTokenView> = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if let HtmlToken::Text {
            content,
            highlightable,
        } = tok
        {
            let decoded_view = decode_html_text(content);
            let plain_start = plain.len();
            plain.push_str(&decoded_view.decoded);
            let plain_end = plain.len();
            token_views.push(TextTokenView {
                tok_idx: idx,
                plain_start,
                plain_end,
                decoded_view,
                highlightable: *highlightable,
                spans: Vec::new(),
            });
        }
    }

    if token_views.is_empty() {
        return html.to_owned();
    }

    let mut applied_count = 0usize;
    for (ann_idx, ann) in annotations.iter().enumerate() {
        if applied_count >= MAX_INLINE_HIGHLIGHTS {
            break;
        }
        let quote = ann.text_quote.as_str();
        if quote.is_empty() {
            continue;
        }

        let mut best: Option<(usize, usize, usize, u8)> = None; // (view_idx, raw_start, raw_end, score)
        let mut search_from = 0usize;
        while let Some(rel) = plain[search_from..].find(quote) {
            let global_start = search_from + rel;
            let global_end = global_start + quote.len();

            let view_idx = token_views
                .partition_point(|v| v.plain_start <= global_start)
                .saturating_sub(1);
            let view = &token_views[view_idx];

            if view.highlightable && global_end <= view.plain_end {
                let local_dec_start = global_start - view.plain_start;
                let local_dec_end = global_end - view.plain_start;

                if let (Some(raw_start), Some(raw_end)) = (
                    view.decoded_view.boundary_to_raw[local_dec_start],
                    view.decoded_view.boundary_to_raw[local_dec_end],
                ) && !span_overlaps(&view.spans, raw_start, raw_end)
                {
                    let before = &plain[..global_start];
                    let after = &plain[global_end..];

                    let mut score: u8 = 0;
                    if !ann.prefix.is_empty() {
                        if before.ends_with(&ann.prefix) {
                            score += 2;
                        } else if before.trim_end().ends_with(ann.prefix.trim()) {
                            score += 1;
                        }
                    }
                    if !ann.suffix.is_empty() {
                        if after.starts_with(&ann.suffix) {
                            score += 2;
                        } else if after.trim_start().starts_with(ann.suffix.trim()) {
                            score += 1;
                        }
                    }

                    let is_better = match best {
                        None => true,
                        Some((_, _, _, best_score)) => score > best_score,
                    };
                    if is_better {
                        best = Some((view_idx, raw_start, raw_end, score));
                        if score == 4 {
                            break;
                        }
                    }
                }
            }

            let step = plain[global_start..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            search_from = global_start + step;
        }

        if let Some((view_idx, raw_start, raw_end, _)) = best {
            let spans = &mut token_views[view_idx].spans;
            let insert_at = spans.partition_point(|s| s.0 < raw_start);
            spans.insert(insert_at, (raw_start, raw_end, ann_idx));
            applied_count += 1;
        }
    }

    let mut out = String::with_capacity(html.len() + applied_count * 64);
    let mut view_cursor = 0usize;
    for (tok_idx, tok) in tokens.into_iter().enumerate() {
        match tok {
            HtmlToken::Tag(s) => out.push_str(&s),
            HtmlToken::Text { content, .. } => {
                let maybe_spans = if view_cursor < token_views.len()
                    && token_views[view_cursor].tok_idx == tok_idx
                {
                    let spans = &token_views[view_cursor].spans;
                    view_cursor += 1;
                    spans.as_slice()
                } else {
                    &[]
                };

                if maybe_spans.is_empty() {
                    out.push_str(&content);
                } else {
                    let mut pos = 0usize;
                    for &(raw_start, raw_end, ann_idx) in maybe_spans {
                        if raw_start > pos {
                            out.push_str(&content[pos..raw_start]);
                        }
                        let ann = &annotations[ann_idx];
                        let color = normalize_color(&ann.color);
                        let escaped_id = escape_html_attr(&ann.annotation_id);
                        out.push_str(r#"<mark class="hl hl-"#);
                        out.push_str(color);
                        out.push_str(r#"" data-annotation-id=""#);
                        out.push_str(&escaped_id);
                        out.push_str(r#"">"#);
                        out.push_str(&content[raw_start..raw_end]);
                        out.push_str("</mark>");
                        pos = raw_end;
                    }
                    if pos < content.len() {
                        out.push_str(&content[pos..]);
                    }
                }
            }
        }
    }
    out
}

fn span_overlaps(spans: &[(usize, usize, usize)], start: usize, end: usize) -> bool {
    let idx = spans.partition_point(|s| s.1 <= start);
    if let Some(&(s_start, _, _)) = spans.get(idx) {
        return s_start < end;
    }
    false
}

struct DecodedText {
    decoded: String,
    /// Maps valid split boundaries in `decoded` (0..=decoded.len()) to byte offsets in raw HTML text.
    /// Interior offsets of multi-byte characters or atomic entities are `None`.
    boundary_to_raw: Vec<Option<usize>>,
}

fn decode_html_text(raw: &str) -> DecodedText {
    let mut decoded = String::with_capacity(raw.len());
    let mut boundary_to_raw = Vec::with_capacity(raw.len() + 1);
    boundary_to_raw.push(Some(0));

    let bytes = raw.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'&'
            && let Some((entity_len, replacement)) = parse_html_entity(&raw[pos..])
        {
            decoded.push_str(&replacement);
            pos += entity_len;
            for _ in 1..replacement.len() {
                boundary_to_raw.push(None);
            }
            boundary_to_raw.push(Some(pos));
            continue;
        }

        let ch = raw[pos..].chars().next().expect("valid utf-8 char");
        let ch_len = ch.len_utf8();
        decoded.push(ch);
        pos += ch_len;
        for _ in 1..ch_len {
            boundary_to_raw.push(None);
        }
        boundary_to_raw.push(Some(pos));
    }

    DecodedText {
        decoded,
        boundary_to_raw,
    }
}

/// Parses an HTML character reference at the start of `s` (which must start with `'&'`).
///
/// Returns `Some((raw_byte_len, decoded_string))` for recognized named/numeric entities
/// as well as unrecognized `&name;` spans (returned verbatim as atomic unsplittable units).
fn parse_html_entity(s: &str) -> Option<(usize, String)> {
    let max_scan = s.len().min(34);
    let semi_rel = s.as_bytes()[1..max_scan].iter().position(|&b| b == b';')? + 1;
    let inner = &s[1..semi_rel];
    let total_len = semi_rel + 1;

    if let Some(num) = inner.strip_prefix('#') {
        let code_point = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
        {
            if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            if num.is_empty() || num.len() > 7 || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            num.parse::<u32>().ok()?
        };

        if code_point == 0 {
            return None;
        }
        let ch = char::from_u32(code_point)?;
        return Some((total_len, ch.to_string()));
    }

    if !inner.is_empty()
        && inner.len() <= 31
        && inner.as_bytes()[0].is_ascii_alphabetic()
        && inner.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        let decoded = match inner {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => "\u{00A0}",
            "deg" => "°",
            // Keep unrecognized named entities atomic so matching never splits `&name;`.
            _ => &s[..total_len],
        };
        return Some((total_len, decoded.to_owned()));
    }

    None
}

fn tokenize_html(html: &str) -> Vec<HtmlToken> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut pos = 0;
    let mut text_start = 0;
    let mut raw_text_end_tag: Option<&'static str> = None;
    let mut mark_depth: usize = 0;
    let mut svg_depth: usize = 0;
    let mut math_depth: usize = 0;

    while pos < len {
        if let Some(end_tag_name) = raw_text_end_tag {
            if let Some(end_offset) = find_rawtext_closing_tag(&html[pos..], end_tag_name) {
                let tag_end = pos + end_offset;
                tokens.push(HtmlToken::Tag(html[text_start..tag_end].to_owned()));
                pos = tag_end;
                text_start = pos;
                raw_text_end_tag = None;
                continue;
            } else {
                tokens.push(HtmlToken::Tag(html[text_start..].to_owned()));
                return tokens;
            }
        }

        if bytes[pos] == b'<' && is_tag_start(bytes, pos) {
            if pos > text_start {
                tokens.push(HtmlToken::Text {
                    content: html[text_start..pos].to_owned(),
                    highlightable: mark_depth == 0 && svg_depth == 0 && math_depth == 0,
                });
            }

            // HTML comment: <!-- ... -->
            if html[pos..].starts_with("<!--") {
                let end = html[pos + 4..]
                    .find("-->")
                    .map(|rel| pos + 4 + rel + 3)
                    .unwrap_or(len);
                tokens.push(HtmlToken::Tag(html[pos..end].to_owned()));
                pos = end;
                text_start = pos;
                continue;
            }

            // Standard HTML tag, respecting quoted attribute values.
            let mut scan = pos + 1;
            let mut quote_char: Option<u8> = None;
            while scan < len {
                let b = bytes[scan];
                if let Some(q) = quote_char {
                    if b == q {
                        quote_char = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote_char = Some(b);
                } else if b == b'>' {
                    scan += 1;
                    break;
                }
                scan += 1;
            }

            let tag_str = &html[pos..scan];
            if let Some((tag_name, is_closing, is_self_closing)) = parse_tag_name(tag_str) {
                if tag_name.eq_ignore_ascii_case("mark") {
                    if is_closing {
                        mark_depth = mark_depth.saturating_sub(1);
                    } else if !is_self_closing {
                        mark_depth += 1;
                    }
                } else if tag_name.eq_ignore_ascii_case("svg") {
                    if is_closing {
                        svg_depth = svg_depth.saturating_sub(1);
                    } else if !is_self_closing {
                        svg_depth += 1;
                    }
                } else if tag_name.eq_ignore_ascii_case("math") {
                    if is_closing {
                        math_depth = math_depth.saturating_sub(1);
                    } else if !is_self_closing {
                        math_depth += 1;
                    }
                } else if !is_closing {
                    if tag_name.eq_ignore_ascii_case("script") {
                        raw_text_end_tag = Some("script");
                    } else if tag_name.eq_ignore_ascii_case("style") {
                        raw_text_end_tag = Some("style");
                    } else if tag_name.eq_ignore_ascii_case("textarea") {
                        raw_text_end_tag = Some("textarea");
                    }
                }
            }

            tokens.push(HtmlToken::Tag(tag_str.to_owned()));
            pos = scan;
            text_start = pos;
            continue;
        }

        pos += 1;
    }

    if text_start < len {
        tokens.push(HtmlToken::Text {
            content: html[text_start..].to_owned(),
            highlightable: mark_depth == 0 && svg_depth == 0 && math_depth == 0,
        });
    }

    tokens
}

fn is_tag_start(bytes: &[u8], pos: usize) -> bool {
    let Some(&next) = bytes.get(pos + 1) else {
        return false;
    };
    next.is_ascii_alphabetic() || next == b'/' || next == b'!' || next == b'?'
}

fn parse_tag_name(tag: &str) -> Option<(&str, bool, bool)> {
    let inner = tag.strip_prefix('<')?.strip_suffix('>')?.trim();
    if inner.is_empty() || inner.starts_with('!') || inner.starts_with('?') {
        return None;
    }
    let is_self_closing = inner.ends_with('/');
    let (is_closing, rest) = match inner.strip_prefix('/') {
        Some(r) => (true, r.trim_start()),
        None => (false, inner),
    };
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() {
        None
    } else {
        Some((name, is_closing, is_self_closing))
    }
}

fn find_rawtext_closing_tag(haystack: &str, tag_name: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = tag_name.as_bytes();
    let min_len = 2 + n.len() + 1;
    if n.is_empty() || h.len() < min_len {
        return None;
    }
    let mut i = 0usize;
    while i + min_len <= h.len() {
        if h[i] == b'<' && h[i + 1] == b'/' && h[i + 2..i + 2 + n.len()].eq_ignore_ascii_case(n) {
            let after_name = i + 2 + n.len();
            if after_name < h.len()
                && (h[after_name] == b'>'
                    || h[after_name].is_ascii_whitespace()
                    || h[after_name] == b'/')
                && let Some(gt_rel) = h[after_name..].iter().position(|&b| b == b'>')
            {
                return Some(after_name + gt_rel + 1);
            }
        }
        i += 1;
    }
    None
}

fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_new_annotation(profile_id: &str) -> NewAnnotation {
        NewAnnotation {
            profile_id: profile_id.to_owned(),
            pack_id: "med-pack".to_owned(),
            slug: "wound-irrigation".to_owned(),
            doc_title: "Emergency Wound Water Care".to_owned(),
            text_quote: "clean boiled water".to_owned(),
            prefix: "Use ".to_owned(),
            suffix: " for wound".to_owned(),
            note_body: "Boil for at least 1 minute at sea level.".to_owned(),
            color: "green".to_owned(),
            is_public: false,
        }
    }

    #[test]
    fn create_update_delete_and_color_normalization() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db.create_profile("alice", "Alice", None).expect("alice");

        let mut input = sample_new_annotation(&alice.profile_id);
        input.color = "purple-invalid".to_owned();
        let created = db.create_annotation(input).expect("create annotation");

        assert_eq!(created.annotation_id.len(), 36);
        assert_eq!(created.color, "yellow", "unknown color must normalize");
        assert!(!created.is_public);
        assert_eq!(created.created_at, created.updated_at);

        let updated = db
            .update_annotation(
                &alice.profile_id,
                &created.annotation_id,
                "Updated field dosage note.",
                "ROSE",
                true,
            )
            .expect("update annotation");
        assert!(updated);

        let list = db
            .list_annotations_for_profile(&alice.profile_id, None)
            .expect("list for profile");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].note_body, "Updated field dosage note.");
        assert_eq!(list[0].color, "rose");
        assert!(list[0].is_public);

        let deleted = db
            .delete_annotation(&alice.profile_id, &created.annotation_id)
            .expect("delete annotation");
        assert!(deleted);
        assert!(
            !db.delete_annotation(&alice.profile_id, &created.annotation_id)
                .expect("second delete")
        );
        assert!(
            db.list_annotations_for_profile(&alice.profile_id, None)
                .expect("list empty")
                .is_empty()
        );
    }

    #[test]
    fn validation_enforces_required_fields_and_length_bounds() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db.create_profile("alice", "Alice", None).expect("alice");

        // Both text_quote and note_body empty -> rejected.
        let mut empty_content = sample_new_annotation(&alice.profile_id);
        empty_content.text_quote.clear();
        empty_content.note_body.clear();
        assert!(db.create_annotation(empty_content).is_err());

        // Empty pack_id or slug -> rejected.
        let mut empty_pack = sample_new_annotation(&alice.profile_id);
        empty_pack.pack_id = "   ".to_owned();
        assert!(db.create_annotation(empty_pack).is_err());

        let mut empty_slug = sample_new_annotation(&alice.profile_id);
        empty_slug.slug.clear();
        assert!(db.create_annotation(empty_slug).is_err());

        // Oversized pack_id, slug, doc_title -> rejected with InvalidInput.
        let mut long_pack = sample_new_annotation(&alice.profile_id);
        long_pack.pack_id = "p".repeat(MAX_PACK_ID_CHARS + 1);
        assert!(matches!(
            db.create_annotation(long_pack),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        let mut long_slug = sample_new_annotation(&alice.profile_id);
        long_slug.slug = "s".repeat(MAX_SLUG_CHARS + 1);
        assert!(matches!(
            db.create_annotation(long_slug),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        let mut long_title = sample_new_annotation(&alice.profile_id);
        long_title.doc_title = "t".repeat(MAX_DOC_TITLE_CHARS + 1);
        assert!(matches!(
            db.create_annotation(long_title),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        // Oversized fields -> rejected.
        let mut long_quote = sample_new_annotation(&alice.profile_id);
        long_quote.text_quote = "a".repeat(MAX_TEXT_QUOTE_CHARS + 1);
        assert!(db.create_annotation(long_quote).is_err());

        let mut long_prefix = sample_new_annotation(&alice.profile_id);
        long_prefix.prefix = "p".repeat(MAX_CONTEXT_CHARS + 1);
        assert!(db.create_annotation(long_prefix).is_err());

        let mut long_suffix = sample_new_annotation(&alice.profile_id);
        long_suffix.suffix = "s".repeat(MAX_CONTEXT_CHARS + 1);
        assert!(db.create_annotation(long_suffix).is_err());

        let mut long_note = sample_new_annotation(&alice.profile_id);
        long_note.note_body = "n".repeat(MAX_NOTE_BODY_CHARS + 1);
        assert!(db.create_annotation(long_note).is_err());

        // Prefix/suffix preserve quote-adjacent whitespace while collapsing whitespace-only to "".
        let mut ws_context = sample_new_annotation(&alice.profile_id);
        ws_context.prefix = "  Use ".to_owned();
        ws_context.suffix = " for wound  ".to_owned();
        let saved_ws = db.create_annotation(ws_context).expect("ws context");
        assert_eq!(saved_ws.prefix, "Use ");
        assert_eq!(saved_ws.suffix, " for wound");

        let mut blank_context = sample_new_annotation(&alice.profile_id);
        blank_context.prefix = "   ".to_owned();
        blank_context.suffix = "\t ".to_owned();
        let saved_blank = db.create_annotation(blank_context).expect("blank context");
        assert_eq!(saved_blank.prefix, "");
        assert_eq!(saved_blank.suffix, "");

        // Note-only annotation (empty text_quote) succeeds, but clearing its note_body is rejected.
        let mut note_only = sample_new_annotation(&alice.profile_id);
        note_only.text_quote.clear();
        note_only.note_body = "General document reminder".to_owned();
        let created = db
            .create_annotation(note_only)
            .expect("note-only annotation should succeed");
        assert!(created.text_quote.is_empty());
        assert_eq!(created.note_body, "General document reminder");

        let ghost_err = db
            .update_annotation(
                &alice.profile_id,
                &created.annotation_id,
                "   ",
                "blue",
                false,
            )
            .expect_err("clearing note_body when text_quote is empty must fail");
        assert!(matches!(
            ghost_err,
            PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput
        ));

        // Clearing note_body on a missing/unowned annotation returns Ok(false), not an error.
        assert!(
            !db.update_annotation(&alice.profile_id, "nonexistent-id", "", "blue", false)
                .expect("missing row returns Ok(false)")
        );

        // Clearing note_body when text_quote is non-empty succeeds (highlight-only annotation).
        assert!(
            db.update_annotation(
                &alice.profile_id,
                &saved_ws.annotation_id,
                "",
                "blue",
                false
            )
            .expect("clearing note_body on quoted highlight succeeds")
        );
    }

    #[test]
    fn profile_isolation_and_public_note_visibility() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db.create_profile("alice", "Alice", None).expect("alice");
        let bob = db.create_profile("bob", "Bob", None).expect("bob");

        let mut private_note = sample_new_annotation(&alice.profile_id);
        private_note.is_public = false;
        private_note.note_body = "Alice private note".to_owned();
        let priv_ann = db.create_annotation(private_note).expect("create private");

        let mut public_note = sample_new_annotation(&alice.profile_id);
        public_note.is_public = true;
        public_note.note_body = "Alice shared field tip".to_owned();
        let pub_ann = db.create_annotation(public_note).expect("create public");

        // Bob cannot update or delete Alice's annotations.
        assert!(
            !db.update_annotation(
                &bob.profile_id,
                &priv_ann.annotation_id,
                "Hijack",
                "blue",
                true
            )
            .expect("cross-profile update")
        );
        assert!(
            !db.delete_annotation(&bob.profile_id, &priv_ann.annotation_id)
                .expect("cross-profile delete")
        );

        // On the document view, Alice sees both; Bob sees only the public one.
        let alice_doc = db
            .list_annotations_for_doc(&alice.profile_id, "med-pack", "wound-irrigation")
            .expect("alice doc annotations");
        assert_eq!(alice_doc.len(), 2);

        let bob_doc = db
            .list_annotations_for_doc(&bob.profile_id, "med-pack", "wound-irrigation")
            .expect("bob doc annotations");
        assert_eq!(bob_doc.len(), 1);
        assert_eq!(bob_doc[0].annotation_id, pub_ann.annotation_id);

        // Anonymous viewer (empty profile_id) also sees only public notes.
        let anon_doc = db
            .list_annotations_for_doc("", "med-pack", "wound-irrigation")
            .expect("anon doc annotations");
        assert_eq!(anon_doc.len(), 1);
        assert_eq!(anon_doc[0].annotation_id, pub_ann.annotation_id);
    }

    #[test]
    fn profile_search_filters_across_title_quote_and_note_body() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = db.create_profile("alice", "Alice", None).expect("alice");

        let mut a1 = sample_new_annotation(&alice.profile_id);
        a1.doc_title = "Solar Distillation".to_owned();
        a1.text_quote = "condensation tray".to_owned();
        a1.note_body = "Use dark cloth".to_owned();
        let ann1 = db.create_annotation(a1).expect("ann1");

        let mut a2 = sample_new_annotation(&alice.profile_id);
        a2.slug = "splint".to_owned();
        a2.doc_title = "Field Splinting".to_owned();
        a2.text_quote = "immobilize the joint".to_owned();
        a2.note_body = "Check capillary refill".to_owned();
        let ann2 = db.create_annotation(a2).expect("ann2");

        // Match by doc_title (case-insensitive)
        let by_title = db
            .list_annotations_for_profile(&alice.profile_id, Some("DISTILLATION"))
            .expect("search title");
        assert_eq!(by_title.len(), 1);
        assert_eq!(by_title[0].annotation_id, ann1.annotation_id);

        // Match by text_quote
        let by_quote = db
            .list_annotations_for_profile(&alice.profile_id, Some("joint"))
            .expect("search quote");
        assert_eq!(by_quote.len(), 1);
        assert_eq!(by_quote[0].annotation_id, ann2.annotation_id);

        // Match by note_body
        let by_note = db
            .list_annotations_for_profile(&alice.profile_id, Some("CAPILLARY"))
            .expect("search note");
        assert_eq!(by_note.len(), 1);
        assert_eq!(by_note[0].annotation_id, ann2.annotation_id);

        // Empty/whitespace query returns all, newest first
        let all = db
            .list_annotations_for_profile(&alice.profile_id, Some("   "))
            .expect("search empty");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].annotation_id, ann2.annotation_id);
    }

    #[test]
    fn apply_inline_highlights_preserves_html_tags_and_disambiguates_prefix_suffix() {
        let html = r#"<p class="water" data-info="water">Boil water first. Cool water before pouring.<!-- water --></p>"#;
        let ann = Annotation {
            annotation_id: "ann-42".to_owned(),
            profile_id: "p1".to_owned(),
            pack_id: "med-pack".to_owned(),
            slug: "water".to_owned(),
            doc_title: "Water".to_owned(),
            text_quote: "water".to_owned(),
            prefix: "Cool ".to_owned(),
            suffix: " before".to_owned(),
            note_body: "Important".to_owned(),
            color: "blue".to_owned(),
            is_public: false,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
            updated_at: "2026-12-13T00:00:00Z".to_owned(),
        };

        let rendered = apply_inline_highlights(html, &[ann]);
        assert_eq!(
            rendered,
            r#"<p class="water" data-info="water">Boil water first. Cool <mark class="hl hl-blue" data-annotation-id="ann-42">water</mark> before pouring.<!-- water --></p>"#
        );
    }

    #[test]
    fn apply_inline_highlights_handles_multiple_annotations_and_skips_scripts_and_nested_marks() {
        let html = "<script>const water = 'water';</script><p>Filter water and store salt.</p>";
        let ann1 = Annotation {
            annotation_id: "a1".to_owned(),
            profile_id: "p1".to_owned(),
            pack_id: "p".to_owned(),
            slug: "s".to_owned(),
            doc_title: "T".to_owned(),
            text_quote: "water".to_owned(),
            prefix: String::new(),
            suffix: String::new(),
            note_body: String::new(),
            color: "green".to_owned(),
            is_public: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let ann2 = Annotation {
            annotation_id: "a2".to_owned(),
            color: "invalid".to_owned(),
            text_quote: "salt".to_owned(),
            ..ann1.clone()
        };
        // Duplicate quote targeting already-highlighted text must not nest <mark>.
        let ann3 = Annotation {
            annotation_id: "a3".to_owned(),
            color: "rose".to_owned(),
            text_quote: "water".to_owned(),
            ..ann1.clone()
        };

        let rendered = apply_inline_highlights(html, &[ann1, ann2, ann3]);
        assert_eq!(
            rendered,
            r#"<script>const water = 'water';</script><p>Filter <mark class="hl hl-green" data-annotation-id="a1">water</mark> and store <mark class="hl hl-yellow" data-annotation-id="a2">salt</mark>.</p>"#
        );
    }

    #[test]
    fn apply_inline_highlights_is_entity_aware_and_never_splits_entities() {
        let html = "<p>Water &amp; Power: check the 15 amp fuse. Boil at 100&deg;C &mdash; don&#39;t skip &customent;.</p>";
        let ann_amp = Annotation {
            annotation_id: "e1".to_owned(),
            profile_id: "p1".to_owned(),
            pack_id: "p".to_owned(),
            slug: "s".to_owned(),
            doc_title: "T".to_owned(),
            text_quote: "amp".to_owned(),
            prefix: String::new(),
            suffix: String::new(),
            note_body: String::new(),
            color: "yellow".to_owned(),
            is_public: false,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let ann_water = Annotation {
            annotation_id: "e2".to_owned(),
            text_quote: "Water & Power".to_owned(),
            color: "green".to_owned(),
            ..ann_amp.clone()
        };
        let ann_deg = Annotation {
            annotation_id: "e3".to_owned(),
            text_quote: "100°C".to_owned(),
            color: "blue".to_owned(),
            ..ann_amp.clone()
        };
        let ann_apos = Annotation {
            annotation_id: "e4".to_owned(),
            text_quote: "don't".to_owned(),
            color: "rose".to_owned(),
            ..ann_amp.clone()
        };
        // Must not split unrecognized `&customent;` entity.
        let ann_unrecognized = Annotation {
            annotation_id: "e5".to_owned(),
            text_quote: "custom".to_owned(),
            color: "yellow".to_owned(),
            ..ann_amp.clone()
        };

        let rendered = apply_inline_highlights(
            html,
            &[ann_amp, ann_water, ann_deg, ann_apos, ann_unrecognized],
        );
        assert_eq!(
            rendered,
            r#"<p><mark class="hl hl-green" data-annotation-id="e2">Water &amp; Power</mark>: check the 15 <mark class="hl hl-yellow" data-annotation-id="e1">amp</mark> fuse. Boil at <mark class="hl hl-blue" data-annotation-id="e3">100&deg;C</mark> &mdash; <mark class="hl hl-rose" data-annotation-id="e4">don&#39;t</mark> skip &customent;.</p>"#
        );
    }

    #[test]
    fn apply_inline_highlights_skips_svg_math_textarea_and_caps_at_200() {
        let html = "<svg><text>water</text></svg><math><mi>water</mi></math><textarea>water</textarea><p>Real water text.</p>";
        let ann = Annotation {
            annotation_id: "s1".to_owned(),
            profile_id: "p1".to_owned(),
            pack_id: "p".to_owned(),
            slug: "s".to_owned(),
            doc_title: "T".to_owned(),
            text_quote: "water".to_owned(),
            prefix: String::new(),
            suffix: String::new(),
            note_body: String::new(),
            color: "yellow".to_owned(),
            is_public: false,
            created_at: String::new(),
            updated_at: String::new(),
        };

        let rendered = apply_inline_highlights(html, std::slice::from_ref(&ann));
        assert_eq!(
            rendered,
            r#"<svg><text>water</text></svg><math><mi>water</mi></math><textarea>water</textarea><p>Real <mark class="hl hl-yellow" data-annotation-id="s1">water</mark> text.</p>"#
        );

        // Cap inline highlights at MAX_INLINE_HIGHLIGHTS (200).
        let mut big_html = String::from("<p>");
        let mut many_anns = Vec::new();
        for i in 0..240 {
            let tok = format!("tok{i:03}");
            big_html.push_str(&tok);
            big_html.push(' ');
            many_anns.push(Annotation {
                annotation_id: format!("a{i}"),
                text_quote: tok,
                ..ann.clone()
            });
        }
        big_html.push_str("</p>");

        let capped = apply_inline_highlights(&big_html, &many_anns);
        assert_eq!(capped.matches("<mark ").count(), MAX_INLINE_HIGHLIGHTS);
        assert!(capped.contains("data-annotation-id=\"a199\""));
        assert!(!capped.contains("data-annotation-id=\"a200\""));
    }
}
