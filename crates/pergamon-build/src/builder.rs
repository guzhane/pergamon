//! Shared pack-building SDK, document helpers, and media ingestion utilities.

use std::borrow::Cow;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use pergamon_core::error::Result;
use pergamon_core::pack::types::{
    BlobEncoding, CompressionProfile, ContentFormat, DocType, DocumentInput, FtsDetail, IndexMode,
    MediaTier, PackMeta,
};
use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
use pergamon_core::taxonomy::classify_taxonomy;

use crate::distill::distill_html_with_data_images;
use crate::media::{MediaClass, MediaDecision, classify_asset, decide_media_for_asset, minify_svg};

/// Options controlling pack compression, media filtering, and default taxonomy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildOptions {
    pub solid_block: SolidBlockConfig,
    pub media_tier: MediaTier,
    pub default_taxonomy: Vec<String>,
    pub max_documents: Option<usize>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            solid_block: SolidBlockConfig::default(),
            media_tier: MediaTier::Diagrams,
            default_taxonomy: Vec::new(),
            max_documents: None,
        }
    }
}

impl BuildOptions {
    /// Configures `solid_block` from a tiered [`CompressionProfile`] preset.
    #[must_use]
    pub fn with_compression_profile(mut self, profile: CompressionProfile) -> Self {
        self.solid_block = SolidBlockConfig::from_profile(profile);
        self
    }

    /// Overrides the SQLite FTS5 `detail` storage mode on `solid_block`.
    #[must_use]
    pub fn with_fts_detail(mut self, detail: FtsDetail) -> Self {
        self.solid_block.fts_detail = detail;
        self
    }

    /// Overrides the hybrid FTS5 indexing mode on `solid_block`.
    #[must_use]
    pub fn with_index_mode(mut self, mode: IndexMode) -> Self {
        self.solid_block.index_mode = mode;
        self
    }
}

/// Summary statistics returned after building a `.perg` pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildStats {
    pub meta: PackMeta,
    pub blobs_stored: usize,
    pub blobs_dropped: usize,
    pub skipped_files: usize,
}

impl BuildStats {
    /// Returns `raw_bytes / compressed_bytes`, or `1.0` if `compressed_bytes == 0`.
    #[must_use]
    pub fn compression_ratio(&self) -> f64 {
        if self.meta.compressed_bytes == 0 {
            1.0
        } else {
            self.meta.raw_bytes as f64 / self.meta.compressed_bytes as f64
        }
    }
}

/// Table-of-contents heading entry extracted from an HTML document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocEntry {
    pub level: u8,
    pub id: String,
    pub title: String,
}

/// Converts an arbitrary string into a lowercase ASCII URL-safe slug.
///
/// Non-alphanumeric characters are collapsed into single `-` separators,
/// leading/trailing dashes are trimmed, and empty inputs fall back to `"untitled"`.
#[must_use]
pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "untitled".to_string()
    } else {
        out
    }
}

/// Returns a slug not yet present in `seen`, appending `-2`, `-3`, ... on collision.
pub fn unique_slug(base: &str, seen: &mut HashSet<String>) -> String {
    if seen.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Extracts `<h1>` through `<h4>` headings from an HTML fragment into [`TocEntry`] items.
#[must_use]
pub fn extract_toc_from_html(html: &str) -> Vec<TocEntry> {
    inject_heading_ids_and_extract_toc(html).1
}

/// Injects deterministic, deduplicated `id="<slug>"` attributes onto every non-empty
/// `<h1>`–`<h4>` heading in `html` and returns the rewritten HTML together with matching
/// [`TocEntry`] items.
#[must_use]
pub fn inject_heading_ids_and_extract_toc(html: &str) -> (String, Vec<TocEntry>) {
    let mut out = String::with_capacity(html.len() + 64);
    let mut entries = Vec::new();
    let mut seen_ids = HashSet::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    let mut copied = 0usize;

    while let Some(rel_start) = lower[pos..].find("<h") {
        let tag_start = pos + rel_start;
        let Some(level_byte) = lower.as_bytes().get(tag_start + 2).copied() else {
            break;
        };
        if !(b'1'..=b'4').contains(&level_byte) {
            pos = tag_start + 2;
            continue;
        }
        let next_byte = lower.as_bytes().get(tag_start + 3).copied();
        if !matches!(
            next_byte,
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
        ) {
            pos = tag_start + 3;
            continue;
        }

        let Some(gt) = find_tag_end(html, tag_start) else {
            break;
        };
        let open_end = gt + 1;
        let level = level_byte - b'0';
        let close_tag = format!("</h{level}>");
        let Some(rel_close) = lower[open_end..].find(&close_tag) else {
            pos = open_end;
            continue;
        };
        let close_start = open_end + rel_close;

        let attrs_slice = &html[tag_start + 3..gt];
        let inner_html = &html[open_end..close_start];
        let title = normalize_heading_text(inner_html);

        if !title.is_empty() {
            let raw_id = extract_id_attr(attrs_slice).unwrap_or_else(|| slugify(&title));
            let id = unique_slug(&raw_id, &mut seen_ids);

            out.push_str(&html[copied..tag_start]);
            out.push_str("<h");
            out.push(char::from(level_byte));
            out.push_str(" id=\"");
            push_escaped_attr(&mut out, &id);
            out.push('"');
            let rest_attrs = strip_id_attr(attrs_slice);
            if !rest_attrs.is_empty() {
                if !rest_attrs.starts_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(&rest_attrs);
            }
            out.push('>');
            out.push_str(inner_html);
            out.push_str(&html[close_start..close_start + close_tag.len()]);
            copied = close_start + close_tag.len();

            entries.push(TocEntry { level, id, title });
        }

        pos = close_start + close_tag.len();
    }

    out.push_str(&html[copied..]);
    (out, entries)
}

fn strip_id_attr(attrs: &str) -> String {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;
    let mut copied = 0usize;

    while p < len {
        while p < len && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= len {
            break;
        }
        let attr_start = p;
        while p < len && !bytes[p].is_ascii_whitespace() && bytes[p] != b'=' {
            p += 1;
        }
        let attr_name = &attrs[attr_start..p];
        let mut q = p;
        while q < len && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
        if q < len && bytes[q] == b'=' {
            q += 1;
            while q < len && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            if q < len && (bytes[q] == b'"' || bytes[q] == b'\'') {
                let quote = bytes[q];
                q += 1;
                while q < len && bytes[q] != quote {
                    q += 1;
                }
                q = (q + 1).min(len);
            } else {
                while q < len && !bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
            }
            p = q;
        }
        if attr_name.eq_ignore_ascii_case("id") {
            out.push_str(attrs[copied..attr_start].trim_end());
            if p < len && !bytes[p].is_ascii_whitespace() && !out.is_empty() {
                out.push(' ');
            }
            copied = p;
        }
    }
    out.push_str(&attrs[copied..]);
    out
}

/// Extracts a single HTML attribute value from an attribute slice (`attrs`) with exact
/// case-insensitive attribute-name boundary matching, handling spaces around `=`,
/// quoted and unquoted values, trailing `/` on self-closing tags, and basic HTML entities.
pub(crate) fn extract_attr_from_slice(attrs: &str, target_attr: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut p = 0usize;

    while p < len {
        while p < len && (bytes[p].is_ascii_whitespace() || bytes[p] == b'/') {
            p += 1;
        }
        if p >= len {
            break;
        }
        let attr_start = p;
        while p < len && !bytes[p].is_ascii_whitespace() && !matches!(bytes[p], b'=' | b'/') {
            p += 1;
        }
        if p == attr_start {
            p += 1;
            continue;
        }
        let attr_name = &attrs[attr_start..p];

        let mut q = p;
        while q < len && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
        let mut raw_val: Option<&str> = None;
        if q < len && bytes[q] == b'=' {
            q += 1;
            while q < len && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            if q < len && (bytes[q] == b'"' || bytes[q] == b'\'') {
                let quote = bytes[q];
                let vstart = q + 1;
                let mut vend = vstart;
                while vend < len && bytes[vend] != quote {
                    vend += 1;
                }
                raw_val = Some(&attrs[vstart..vend]);
                q = (vend + 1).min(len);
            } else {
                let vstart = q;
                let mut vend = vstart;
                while vend < len
                    && !bytes[vend].is_ascii_whitespace()
                    && !(vend + 1 == len && bytes[vend] == b'/')
                {
                    vend += 1;
                }
                raw_val = Some(&attrs[vstart..vend]);
                q = vend;
            }
            p = q;
        }

        if attr_name.eq_ignore_ascii_case(target_attr)
            && let Some(val) = raw_val
        {
            let decoded = decode_basic_entities(val);
            let trimmed = decoded.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Extracts an attribute value from a complete `<tag ...>` slice using [`extract_attr_from_slice`].
pub(crate) fn extract_html_tag_attr(tag: &str, target_attr: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'<' || bytes[bytes.len() - 1] != b'>' {
        return None;
    }
    let end = bytes.len() - 1;
    let mut p = 1usize;
    while p < end && !bytes[p].is_ascii_whitespace() && bytes[p] != b'/' {
        p += 1;
    }
    extract_attr_from_slice(&tag[p..end], target_attr)
}

fn push_escaped_attr(out: &mut String, val: &str) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

/// Rewrites relative `<img src="...">` and `<a href="...">` URLs that match a stored
/// `known_assets` entry to `/asset/{pack_id}/{normalized_asset_path}`.
///
/// Normalizes `./` and `..` segments relative to `base_rel_dir`, rejects any path
/// traversal that would escape the pack root, and leaves absolute (`/`, `//`),
/// external (`http://`, `https://`, `mailto:`, etc.), `data:`, fragment-only (`#`),
/// and non-matching relative URLs untouched.
#[must_use]
pub fn rewrite_relative_asset_urls(
    html: &str,
    pack_id: &str,
    base_rel_dir: &str,
    known_assets: &HashSet<String>,
) -> String {
    if known_assets.is_empty() || html.is_empty() {
        return html.to_string();
    }

    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 64);
    let mut pos = 0usize;

    while let Some(rel_lt) = html[pos..].find('<') {
        let lt = pos + rel_lt;
        out.push_str(&html[pos..lt]);

        // Skip HTML comments intact.
        if html[lt..].starts_with("<!--") {
            let end = html[lt + 4..]
                .find("-->")
                .map_or(html.len(), |i| lt + 4 + i + 3);
            out.push_str(&html[lt..end]);
            pos = end;
            continue;
        }

        let name_start = lt + 1;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || matches!(bytes[name_end], b'-' | b':' | b'_'))
        {
            name_end += 1;
        }
        let tag_name = &html[name_start..name_end];
        let target_attr = if tag_name.eq_ignore_ascii_case("img") {
            Some("src")
        } else if tag_name.eq_ignore_ascii_case("a") {
            Some("href")
        } else {
            None
        };

        if let Some(attr_target) = target_attr
            && bytes
                .get(name_end)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
            && let Some(gt) = find_tag_end(html, lt)
        {
            let tag = &html[lt..=gt];
            let rewritten = rewrite_tag_attr_url(
                tag,
                attr_target,
                pack_id,
                base_rel_dir,
                known_assets,
                tag_name.eq_ignore_ascii_case("a"),
            );
            out.push_str(&rewritten);
            pos = gt + 1;
            continue;
        }

        out.push('<');
        pos = lt + 1;
    }

    out.push_str(&html[pos..]);
    out
}

pub(crate) fn find_tag_end(html: &str, lt: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (offset, &b) in html.as_bytes()[lt..].iter().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(lt + offset),
                _ => {}
            },
        }
    }
    None
}

fn rewrite_tag_attr_url(
    tag: &str,
    target_attr: &str,
    pack_id: &str,
    base_rel_dir: &str,
    known_assets: &HashSet<String>,
    preserve_fragment: bool,
) -> String {
    let bytes = tag.as_bytes();
    let end = bytes.len() - 1; // index of closing '>'
    let mut p = 1usize;

    // Skip tag name.
    while p < end && !bytes[p].is_ascii_whitespace() && bytes[p] != b'/' {
        p += 1;
    }

    let mut out = String::with_capacity(tag.len() + 32);
    let mut copied = 0usize;

    loop {
        while p < end && (bytes[p].is_ascii_whitespace() || bytes[p] == b'/') {
            p += 1;
        }
        if p >= end {
            break;
        }

        let attr_start = p;
        while p < end && !bytes[p].is_ascii_whitespace() && !matches!(bytes[p], b'=' | b'/' | b'>')
        {
            p += 1;
        }
        if p == attr_start {
            p += 1;
            continue;
        }
        let attr_name = &tag[attr_start..p];

        let mut q = p;
        while q < end && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
        if q < end && bytes[q] == b'=' {
            q += 1;
            while q < end && bytes[q].is_ascii_whitespace() {
                q += 1;
            }
            let (val_span_start, raw_val, val_span_end) =
                if q < end && (bytes[q] == b'"' || bytes[q] == b'\'') {
                    let quote = bytes[q];
                    let vstart = q + 1;
                    let mut vend = vstart;
                    while vend < end && bytes[vend] != quote {
                        vend += 1;
                    }
                    let span_end = (vend + 1).min(end);
                    (q, &tag[vstart..vend], span_end)
                } else {
                    let vstart = q;
                    let mut vend = vstart;
                    while vend < end
                        && !bytes[vend].is_ascii_whitespace()
                        && !(vend + 1 == end && bytes[vend] == b'/')
                    {
                        vend += 1;
                    }
                    (q, &tag[vstart..vend], vend)
                };

            p = val_span_end;

            if attr_name.eq_ignore_ascii_case(target_attr) {
                let decoded_attr = decode_basic_entities(raw_val);
                if let Some(rewritten_url) = resolve_known_asset_url(
                    &decoded_attr,
                    pack_id,
                    base_rel_dir,
                    known_assets,
                    preserve_fragment,
                ) {
                    out.push_str(&tag[copied..val_span_start]);
                    out.push('"');
                    push_escaped_attr(&mut out, &rewritten_url);
                    out.push('"');
                    copied = val_span_end;
                }
            }
        }
    }

    if copied == 0 {
        return tag.to_string();
    }
    out.push_str(&tag[copied..]);
    out
}

fn resolve_known_asset_url(
    raw_url: &str,
    pack_id: &str,
    base_rel_dir: &str,
    known_assets: &HashSet<String>,
    preserve_fragment: bool,
) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('#')
        || trimmed.starts_with('?')
    {
        return None;
    }

    // Leave any URL with a scheme (http:, https:, data:, mailto:, javascript:, ...) untouched.
    let before_delim = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if before_delim.contains(':') {
        return None;
    }

    let (without_frag, frag) = match trimmed.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (trimmed, None),
    };
    let path_only = without_frag.split('?').next().unwrap_or(without_frag);
    if path_only.is_empty() {
        return None;
    }

    let decoded_path = percent_decode_path(path_only);
    let matched = normalize_pack_relative_path(base_rel_dir, &decoded_path)
        .filter(|candidate| known_assets.contains(candidate))
        .or_else(|| {
            normalize_pack_relative_path(base_rel_dir, path_only)
                .filter(|candidate| known_assets.contains(candidate))
        })?;

    let mut rewritten = format!("/asset/{pack_id}/{matched}");
    if preserve_fragment && let Some(fragment) = frag {
        rewritten.push('#');
        rewritten.push_str(fragment);
    }
    Some(rewritten)
}

/// Normalizes `rel_path` against `base_rel_dir`, returning `None` if `..` segments
/// would traverse above the pack root.
fn normalize_pack_relative_path(base_rel_dir: &str, rel_path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if !base_rel_dir.is_empty() {
        for seg in base_rel_dir.split(['/', '\\']) {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                s => parts.push(s),
            }
        }
    }

    for seg in rel_path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }

    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn percent_decode_path(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_basic_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn extract_id_attr(attrs: &str) -> Option<String> {
    extract_attr_from_slice(attrs, "id")
}

fn normalize_heading_text(inner_html: &str) -> String {
    let mut plain = String::with_capacity(inner_html.len());
    let mut in_tag = false;
    for ch in inner_html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => plain.push(ch),
            _ => {}
        }
    }
    let decoded = plain
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");

    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Produces a concise plain-text summary bounded to `max_chars` characters.
#[must_use]
pub fn summarize_plain_text(plain: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let collapsed = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= max_chars {
        return Some(collapsed);
    }

    let ellipsis = "...";
    if max_chars <= ellipsis.len() {
        return Some(collapsed.chars().take(max_chars).collect());
    }

    let budget = max_chars - ellipsis.len();
    let mut cut_byte = 0usize;
    let mut last_space_byte = None;
    for (count, (idx, ch)) in collapsed.char_indices().enumerate() {
        if count == budget {
            if ch.is_whitespace() {
                last_space_byte = Some(idx);
            }
            cut_byte = idx;
            break;
        }
        if ch.is_whitespace() {
            last_space_byte = Some(idx);
        }
        cut_byte = idx + ch.len_utf8();
    }

    let end = last_space_byte.filter(|&i| i > 0).unwrap_or(cut_byte);
    let prefix = collapsed[..end].trim_end();
    Some(format!("{prefix}{ellipsis}"))
}

fn strip_heading_elements(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    let mut copied = 0usize;

    while let Some(rel_start) = lower[pos..].find("<h") {
        let tag_start = pos + rel_start;
        let Some(level_byte) = bytes.get(tag_start + 2).copied() else {
            break;
        };
        if !(b'1'..=b'6').contains(&level_byte) {
            pos = tag_start + 2;
            continue;
        }
        let next_byte = bytes.get(tag_start + 3).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            pos = tag_start + 3;
            continue;
        }

        let Some(gt) = find_tag_end(html, tag_start) else {
            break;
        };
        let open_end = gt + 1;
        out.push_str(&html[copied..tag_start]);
        out.push(' ');

        if gt > tag_start && html.as_bytes()[gt - 1] == b'/' {
            copied = open_end;
            pos = open_end;
            continue;
        }

        let close_prefix = format!("</h{}", char::from(level_byte));
        let mut search_from = open_end;
        let mut closed_end = None;
        while let Some(rel_close) = lower[search_from..].find(&close_prefix) {
            let close_start = search_from + rel_close;
            let after_name = bytes.get(close_start + close_prefix.len()).copied();
            if matches!(after_name, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
                if let Some(close_gt) = find_tag_end(html, close_start) {
                    closed_end = Some(close_gt + 1);
                    break;
                }
            }
            search_from = close_start + close_prefix.len();
        }

        let skip_to = closed_end.unwrap_or(open_end);
        copied = skip_to;
        pos = skip_to;
    }

    out.push_str(&html[copied..]);
    out
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut t_chars = text.char_indices();
    for p_ch in prefix.chars() {
        let (_, t_ch) = t_chars.next()?;
        if !t_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let rest_start = t_chars.next().map_or(text.len(), |(idx, _)| idx);
    let rest = &text[rest_start..];
    if let Some(next_ch) = rest.chars().next() {
        if next_ch.is_alphanumeric() {
            return None;
        }
    }
    Some(rest)
}

fn strip_leading_title_prefix(plain: &str, title: &str) -> String {
    let collapsed_plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let collapsed_title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed_plain.is_empty() || collapsed_title.is_empty() {
        return collapsed_plain;
    }

    let mut current = collapsed_plain.as_str();
    while let Some(rest) = strip_prefix_ignore_case(current, &collapsed_title) {
        current = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '-' | '—' | '–' | '·' | '|' | '.' | ',' | ';')
        });
    }
    current.to_string()
}

/// Extracts a concise summary from HTML body prose, skipping `<h1>`–`<h6>` heading blocks
/// and any repeated leading `title` prefix.
///
/// Falls back to full-HTML plain text (with leading `title` stripped) if removing headings
/// leaves no body text.
#[must_use]
pub fn summarize_html_body(html: &str, title: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }

    let body_without_headings = strip_heading_elements(html);
    let body_plain = distill_html_with_data_images(&body_without_headings, false).plain_text;
    let cleaned_body = strip_leading_title_prefix(&body_plain, title);
    if !cleaned_body.is_empty() {
        return summarize_plain_text(&cleaned_body, max_chars);
    }

    let full_plain = distill_html_with_data_images(html, false).plain_text;
    let cleaned_full = strip_leading_title_prefix(&full_plain, title);
    summarize_plain_text(&cleaned_full, max_chars)
}

/// Distills raw HTML, extracts TOC and summary, classifies taxonomy, and builds a [`DocumentInput`].
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn make_html_document(
    slug: impl Into<String>,
    parent_slug: Option<String>,
    doc_type: DocType,
    title: impl Into<String>,
    subtitle: Option<String>,
    author: Option<String>,
    published_year: Option<i64>,
    language: impl Into<String>,
    raw_html: &str,
    taxonomy_hints: &[&str],
    default_taxonomy: &[String],
    metadata_json: Option<String>,
) -> DocumentInput {
    make_html_document_with_media_tier(
        slug,
        parent_slug,
        doc_type,
        title,
        subtitle,
        author,
        published_year,
        language,
        raw_html,
        taxonomy_hints,
        default_taxonomy,
        metadata_json,
        MediaTier::Standard,
    )
}

/// Distills raw HTML with media-tier awareness (`MediaTier::Text` strips inline `data:` image
/// URIs), injects matching heading IDs, extracts TOC and summary, classifies taxonomy, and
/// builds a [`DocumentInput`].
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn make_html_document_with_media_tier(
    slug: impl Into<String>,
    parent_slug: Option<String>,
    doc_type: DocType,
    title: impl Into<String>,
    subtitle: Option<String>,
    author: Option<String>,
    published_year: Option<i64>,
    language: impl Into<String>,
    raw_html: &str,
    taxonomy_hints: &[&str],
    default_taxonomy: &[String],
    metadata_json: Option<String>,
    media_tier: MediaTier,
) -> DocumentInput {
    let title = title.into();
    let distilled = distill_html_with_data_images(raw_html, media_tier != MediaTier::Text);
    let (html, toc) = inject_heading_ids_and_extract_toc(&distilled.html);
    let toc_json = if toc.is_empty() {
        None
    } else {
        serde_json::to_string(&toc).ok()
    };
    let summary = summarize_html_body(&html, &title, 240);

    let mut taxonomy = Vec::new();
    for taxon in default_taxonomy {
        if !taxonomy.contains(taxon) {
            taxonomy.push(taxon.clone());
        }
    }
    for taxon in classify_taxonomy(&title, taxonomy_hints, &distilled.plain_text) {
        if !taxonomy.contains(&taxon) {
            taxonomy.push(taxon);
        }
    }

    DocumentInput {
        slug: slug.into(),
        parent_slug,
        doc_type,
        title,
        subtitle,
        author,
        published_year,
        language: language.into(),
        summary,
        content_format: ContentFormat::Html,
        body: html.into_bytes(),
        plain_text: distilled.plain_text,
        toc_json,
        metadata_json,
        word_count: distilled.word_count,
        taxonomy,
    }
}

/// Evaluates an asset against `tier`, sanitizes/minifies SVGs if applicable, and stores kept
/// blobs in `writer`.
///
/// Returns `Ok(true)` if the asset was stored and mapped, or `Ok(false)` if dropped.
pub fn ingest_asset(
    writer: &mut PackWriter,
    rel_path: &str,
    mime: &str,
    alt: &str,
    raw_bytes: &[u8],
    tier: MediaTier,
) -> Result<bool> {
    let class = classify_asset(rel_path, mime, alt);
    ingest_asset_with_class(writer, rel_path, mime, raw_bytes, class, tier)
}

/// Evaluates an asset with an explicit [`MediaClass`] against `tier`, sanitizes/minifies SVGs,
/// and stores kept blobs in `writer`.
///
/// Returns `Ok(true)` if the asset was stored and mapped, or `Ok(false)` if dropped.
pub fn ingest_asset_with_class(
    writer: &mut PackWriter,
    rel_path: &str,
    mime: &str,
    raw_bytes: &[u8],
    class: MediaClass,
    tier: MediaTier,
) -> Result<bool> {
    let decision = decide_media_for_asset(class, tier, rel_path, mime);

    let base_mime = mime.split(';').next().unwrap_or("").trim();
    let is_svg = base_mime.eq_ignore_ascii_case("image/svg+xml")
        || rel_path
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));

    let encoding = match decision {
        MediaDecision::DropToAltText => return Ok(false),
        MediaDecision::KeepRaw => BlobEncoding::Raw,
        MediaDecision::CompressZstd => BlobEncoding::Zstd,
    };

    let payload: Cow<'_, [u8]> = if is_svg {
        let svg_text = String::from_utf8_lossy(raw_bytes);
        Cow::Owned(minify_svg(&svg_text).into_bytes())
    } else {
        Cow::Borrowed(raw_bytes)
    };

    let blob_id = writer.add_blob(mime, encoding, &payload)?;
    writer.map_asset_path(rel_path, blob_id)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::PackMetaInput;

    use super::*;

    fn temp_pack_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        std::env::temp_dir().join(format!("pergamon-builder-{name}-{nanos}.perg"))
    }

    #[test]
    fn slugify_normalizes_and_falls_back() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("  ---C++ & Rust 2025--- "), "c-rust-2025");
        assert_eq!(slugify("!!!"), "untitled");
        assert_eq!(slugify(""), "untitled");
    }

    #[test]
    fn unique_slug_deduplicates_with_numeric_suffix() {
        let mut seen = HashSet::new();
        assert_eq!(unique_slug("intro", &mut seen), "intro");
        assert_eq!(unique_slug("intro", &mut seen), "intro-2");
        assert_eq!(unique_slug("intro", &mut seen), "intro-3");
        assert_eq!(unique_slug("other", &mut seen), "other");
    }

    #[test]
    fn extract_toc_from_html_reads_h1_to_h4() {
        let html = r#"
            <h1 id="top">Overview &amp; Basics</h1>
            <p>Body text</p>
            <h2>First <code>Step</code></h2>
            <h5>Ignored Heading</h5>
            <h4>Deep Note</h4>
            <h2>First Step</h2>
        "#;
        let toc = extract_toc_from_html(html);
        assert_eq!(
            toc,
            vec![
                TocEntry {
                    level: 1,
                    id: "top".to_string(),
                    title: "Overview & Basics".to_string(),
                },
                TocEntry {
                    level: 2,
                    id: "first-step".to_string(),
                    title: "First Step".to_string(),
                },
                TocEntry {
                    level: 4,
                    id: "deep-note".to_string(),
                    title: "Deep Note".to_string(),
                },
                TocEntry {
                    level: 2,
                    id: "first-step-2".to_string(),
                    title: "First Step".to_string(),
                },
            ]
        );
    }

    #[test]
    fn summarize_plain_text_truncates_on_word_boundary() {
        assert_eq!(summarize_plain_text("   ", 50), None);
        assert_eq!(summarize_plain_text("hello", 0), None);
        assert_eq!(
            summarize_plain_text("Short   summary text.", 40),
            Some("Short summary text.".to_string())
        );
        assert_eq!(
            summarize_plain_text("One two three four five six", 16),
            Some("One two three...".to_string())
        );
    }

    #[test]
    fn make_html_document_distills_toc_summary_and_taxonomy() {
        let raw_html = r#"
            <html><head><script>bad()</script></head><body>
            <h1>Emergency Tourniquet Guide</h1>
            <p>Apply a tourniquet above the bleeding wound and use an antiseptic bandage.</p>
            </body></html>
        "#;
        let defaults = vec!["education/reference".to_string()];
        let doc = make_html_document(
            "emergency-tourniquet",
            None,
            DocType::Article,
            "Emergency Tourniquet Guide",
            None,
            Some("Field Medic".to_string()),
            Some(2025),
            "en",
            raw_html,
            &["trauma"],
            &defaults,
            None,
        );

        assert_eq!(doc.content_format, ContentFormat::Html);
        assert!(!String::from_utf8_lossy(&doc.body).contains("<script>"));
        assert!(doc.toc_json.is_some());
        assert!(doc.summary.is_some());
        assert!(doc.word_count > 0);
        assert!(doc.taxonomy.contains(&"education/reference".to_string()));
        assert!(doc.taxonomy.contains(&"medicine/first-aid".to_string()));
        assert!(doc.taxonomy.contains(&"medicine".to_string()));
    }

    #[test]
    fn ingest_asset_minifies_svg_and_drops_decorative_jpeg_in_diagrams_tier() {
        let pack_path = temp_pack_path("ingest-asset");
        let meta = PackMetaInput {
            pack_id: "test-pack".to_string(),
            title: "Test Pack".to_string(),
            description: "Desc".to_string(),
            source_url: "https://example.org".to_string(),
            license: "CC0-1.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        let svg = b"<!-- comment --><svg xmlns=\"http://www.w3.org/2000/svg\"><metadata>x</metadata>  <circle r=\"5\"/>  </svg>";
        let jpeg = b"\xff\xd8\xff\xe0decorative";

        let mut writer =
            PackWriter::create(&pack_path, meta, SolidBlockConfig::default()).expect("create pack");

        let kept_svg = ingest_asset(
            &mut writer,
            "images/circuit.svg",
            "image/svg+xml",
            "Circuit diagram",
            svg,
            MediaTier::Diagrams,
        )
        .expect("ingest svg");
        assert!(kept_svg);

        let kept_jpeg = ingest_asset(
            &mut writer,
            "images/sunset.jpg",
            "image/jpeg",
            "Sunset over mountains",
            jpeg,
            MediaTier::Diagrams,
        )
        .expect("ingest jpeg");
        assert!(!kept_jpeg);

        writer.finish().expect("finish pack");

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open pack");
        let (mime, bytes) = reader
            .get_asset_by_path("images/circuit.svg")
            .expect("svg present");
        assert_eq!(mime, "image/svg+xml");
        let stored_svg = String::from_utf8(bytes).expect("utf8 svg");
        assert!(!stored_svg.contains("comment"));
        assert!(!stored_svg.contains("<metadata>"));
        assert!(reader.get_asset_by_path("images/sunset.jpg").is_err());

        let _ = std::fs::remove_file(&pack_path);
    }

    #[test]
    fn inject_heading_ids_matches_toc_and_deduplicates() {
        let html = "<h1>Overview</h1><h2>Setup</h2><h2>Setup</h2><h3>Setup</h3><h5>Skip</h5>";
        let (injected, toc) = inject_heading_ids_and_extract_toc(html);
        assert_eq!(
            injected,
            "<h1 id=\"overview\">Overview</h1><h2 id=\"setup\">Setup</h2><h2 id=\"setup-2\">Setup</h2><h3 id=\"setup-3\">Setup</h3><h5>Skip</h5>"
        );
        let ids: Vec<&str> = toc.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["overview", "setup", "setup-2", "setup-3"]);

        // make_html_document emits HTML whose heading ids match toc_json exactly.
        let doc = make_html_document(
            "guide",
            None,
            DocType::Article,
            "Guide",
            None,
            None,
            None,
            "en",
            "<h1>Overview</h1><h2>Setup</h2><h2>Setup</h2>",
            &[],
            &[],
            None,
        );
        let body = String::from_utf8(doc.body).expect("utf8");
        let parsed_toc: Vec<TocEntry> =
            serde_json::from_str(doc.toc_json.as_deref().expect("toc_json")).expect("toc");
        for entry in &parsed_toc {
            assert!(
                body.contains(&format!("id=\"{}\"", entry.id)),
                "missing id {} in body: {body}",
                entry.id
            );
        }
    }

    #[test]
    fn rewrite_relative_asset_urls_normalizes_contains_traversal_and_preserves_externals() {
        let known: HashSet<String> = [
            "diagrams/circuit.svg".to_string(),
            "guides/img/pump diagram.png".to_string(),
            "manual.pdf".to_string(),
        ]
        .into_iter()
        .collect();

        let html = concat!(
            r#"<img src="../diagrams/circuit.svg" alt="Circuit">"#,
            r#"<img src="./img/pump%20diagram.png" alt="Pump">"#,
            r#"<img src="../../etc/passwd" alt="Traversal">"#,
            r#"<img src="/asset/other/x.png" alt="Abs">"#,
            r#"<img src="https://example.org/ext.png" alt="Ext">"#,
            r#"<img src="data:image/png;base64,AAAA" alt="Data">"#,
            r#"<a href="../diagrams/circuit.svg#layer1">SVG</a>"#,
            r#"<a href="../manual.pdf">PDF</a>"#,
            r##"<a href="#section-1">Anchor</a>"##,
            r#"<a href="other-page.html">Unknown</a>"#,
        );

        let rewritten = rewrite_relative_asset_urls(html, "my-pack", "guides", &known);
        assert!(
            rewritten.contains(r#"<img src="/asset/my-pack/diagrams/circuit.svg" alt="Circuit">"#),
            "{rewritten}"
        );
        assert!(
            rewritten
                .contains(r#"<img src="/asset/my-pack/guides/img/pump diagram.png" alt="Pump">"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<img src="../../etc/passwd" alt="Traversal">"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<img src="/asset/other/x.png" alt="Abs">"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<img src="https://example.org/ext.png" alt="Ext">"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<img src="data:image/png;base64,AAAA" alt="Data">"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<a href="/asset/my-pack/diagrams/circuit.svg#layer1">SVG</a>"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<a href="/asset/my-pack/manual.pdf">PDF</a>"#),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r##"<a href="#section-1">Anchor</a>"##),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(r#"<a href="other-page.html">Unknown</a>"#),
            "{rewritten}"
        );
    }

    #[test]
    fn heading_id_injection_handles_quoted_gt_data_id_entities_and_tight_spacing() {
        let html = r#"<h2 data-id="wrong" title="a > b">Setup</h2><h3 class="a" id = "custom&amp;id"data-y="2">Custom</h3>"#;
        let (injected, toc) = inject_heading_ids_and_extract_toc(html);
        assert_eq!(toc.len(), 2);
        assert_eq!(toc[0].id, "setup");
        assert_eq!(toc[0].title, "Setup");
        assert_eq!(toc[1].id, "custom&id");
        assert_eq!(toc[1].title, "Custom");
        assert!(
            injected.contains(r#"<h2 id="setup" data-id="wrong" title="a > b">Setup</h2>"#),
            "{injected}"
        );
        assert!(
            injected.contains(r#"<h3 id="custom&amp;id" class="a" data-y="2">Custom</h3>"#),
            "{injected}"
        );
    }

    #[test]
    fn ingest_asset_sanitizes_svg_with_mime_params_even_when_keep_raw() {
        let pack_path = temp_pack_path("svg-mime-params");
        let meta = PackMetaInput {
            pack_id: "test-svg-mime".to_string(),
            title: "SVG MIME".to_string(),
            description: "Desc".to_string(),
            source_url: "https://example.org".to_string(),
            license: "CC0-1.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Full,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        let hostile_svg =
            br#"<svg xmlns="http://www.w3.org/2000/svg" onload="evil()"><script>bad()</script><circle r="3"/></svg>"#;
        let mut writer =
            PackWriter::create(&pack_path, meta, SolidBlockConfig::default()).expect("create pack");

        // Parameterized MIME + `.png` extension triggers KeepRaw if MIME params weren't stripped.
        assert!(
            ingest_asset(
                &mut writer,
                "weird/disguised.png",
                "image/svg+xml; charset=utf-8",
                "Diagram",
                hostile_svg,
                MediaTier::Full,
            )
            .expect("ingest")
        );
        writer.finish().expect("finish");

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open");
        let (_, bytes) = reader
            .get_asset_by_path("weird/disguised.png")
            .expect("asset present");
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(!text.contains("<script"), "{text}");
        assert!(!text.contains("onload"), "{text}");
        assert!(text.contains("<circle r=\"3\"/>"), "{text}");
        let _ = std::fs::remove_file(&pack_path);
    }

    #[test]
    fn make_html_document_with_media_tier_text_strips_inline_data_uris() {
        let raw = r#"<p>Look: <img src="data:image/png;base64,iVBORw0KGgo=" alt="Inline"></p>"#;
        let text_doc = make_html_document_with_media_tier(
            "text-only",
            None,
            DocType::Article,
            "Text Only",
            None,
            None,
            None,
            "en",
            raw,
            &[],
            &[],
            None,
            MediaTier::Text,
        );
        let text_body = String::from_utf8(text_doc.body).expect("utf8");
        assert!(!text_body.contains("data:image/png"), "{text_body}");
        assert!(text_body.contains(r#"alt="Inline""#), "{text_body}");

        let std_doc = make_html_document_with_media_tier(
            "standard",
            None,
            DocType::Article,
            "Standard",
            None,
            None,
            None,
            "en",
            raw,
            &[],
            &[],
            None,
            MediaTier::Standard,
        );
        let std_body = String::from_utf8(std_doc.body).expect("utf8");
        assert!(
            std_body.contains(r#"src="data:image/png;base64,iVBORw0KGgo=""#),
            "{std_body}"
        );
    }

    #[test]
    fn build_options_with_compression_profile_and_fts_detail() {
        let fast = BuildOptions::default().with_compression_profile(CompressionProfile::Fast);
        assert_eq!(
            fast.solid_block,
            SolidBlockConfig::from_profile(CompressionProfile::Fast)
        );

        let compact = BuildOptions::default().with_compression_profile(CompressionProfile::Compact);
        assert_eq!(
            compact.solid_block,
            SolidBlockConfig::from_profile(CompressionProfile::Compact)
        );
        assert_eq!(compact.solid_block.fts_detail, FtsDetail::Column);

        let archive_none = BuildOptions::default()
            .with_compression_profile(CompressionProfile::Archive)
            .with_fts_detail(FtsDetail::None)
            .with_index_mode(IndexMode::Metadata);
        let mut expected = SolidBlockConfig::from_profile(CompressionProfile::Archive);
        expected.fts_detail = FtsDetail::None;
        expected.index_mode = IndexMode::Metadata;
        assert_eq!(archive_none.solid_block, expected);

        let kw = BuildOptions::default().with_index_mode(IndexMode::Keywords);
        assert_eq!(kw.solid_block.index_mode, IndexMode::Keywords);
    }

    #[test]
    fn summarize_html_body_skips_headings_and_leading_title() {
        let html = r##"
            <h1>Water Filtration Basics</h1>
            <h2><span class="num">1.</span> <a href="#overview">Overview</a></h2>
            <h3>Boiling &amp; Chemicals</h3>
            <h6>Footnote Heading</h6>
            <p>Clean water can be produced by boiling for one full minute.</p>
        "##;
        assert_eq!(
            summarize_html_body(html, "Water Filtration Basics", 240),
            Some("Clean water can be produced by boiling for one full minute.".to_string())
        );

        let repeated_title_in_body = r#"
            <h1>Water Filtration</h1>
            <p>water filtration: Boil water or use a ceramic filter.</p>
        "#;
        assert_eq!(
            summarize_html_body(repeated_title_in_body, "Water Filtration", 240),
            Some("Boil water or use a ceramic filter.".to_string())
        );

        let boundary_safe = "<p>Watering plants requires clean runoff.</p>";
        assert_eq!(
            summarize_html_body(boundary_safe, "Water", 240),
            Some("Watering plants requires clean runoff.".to_string())
        );
    }

    #[test]
    fn summarize_html_body_falls_back_on_heading_only_documents() {
        let only_matching_heading = "<h1>Water Filtration</h1>";
        assert_eq!(
            summarize_html_body(only_matching_heading, "Water Filtration", 240),
            None
        );

        let only_other_headings = "<h1>Water Filtration</h1><h2>Emergency Field Reference</h2>";
        assert_eq!(
            summarize_html_body(only_other_headings, "Water Filtration", 240),
            Some("Emergency Field Reference".to_string())
        );
    }
}
