//! Shared pack-building SDK, document helpers, and media ingestion utilities.

use std::borrow::Cow;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use pergamon_core::error::Result;
use pergamon_core::pack::types::{
    BlobEncoding, ContentFormat, DocType, DocumentInput, MediaTier, PackMeta,
};
use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
use pergamon_core::taxonomy::classify_taxonomy;

use crate::distill::distill_html;
use crate::media::{MediaDecision, classify_asset, decide_media_for_asset, minify_svg};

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
    let mut entries = Vec::new();
    let mut seen_ids = HashSet::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;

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

        let Some(rel_gt) = html[tag_start..].find('>') else {
            break;
        };
        let open_end = tag_start + rel_gt + 1;
        let level = level_byte - b'0';
        let close_tag = format!("</h{level}>");
        let Some(rel_close) = lower[open_end..].find(&close_tag) else {
            pos = open_end;
            continue;
        };
        let close_start = open_end + rel_close;

        let attrs_slice = &html[tag_start + 3..tag_start + rel_gt];
        let inner_html = &html[open_end..close_start];
        let title = normalize_heading_text(inner_html);

        if !title.is_empty() {
            let raw_id = extract_id_attr(attrs_slice).unwrap_or_else(|| slugify(&title));
            let id = unique_slug(&raw_id, &mut seen_ids);
            entries.push(TocEntry { level, id, title });
        }

        pos = close_start + close_tag.len();
    }

    entries
}

fn extract_id_attr(attrs: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let idx = lower.find("id=")?;
    let rest = attrs[idx + 3..].trim_start();
    let (quote, after_quote) = if let Some(s) = rest.strip_prefix('"') {
        ('"', s)
    } else if let Some(s) = rest.strip_prefix('\'') {
        ('\'', s)
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let val = rest[..end].trim();
        return (!val.is_empty()).then(|| val.to_string());
    };
    let end = after_quote.find(quote)?;
    let val = after_quote[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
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
    let title = title.into();
    let distilled = distill_html(raw_html);
    let toc = extract_toc_from_html(&distilled.html);
    let toc_json = if toc.is_empty() {
        None
    } else {
        serde_json::to_string(&toc).ok()
    };
    let summary = summarize_plain_text(&distilled.plain_text, 240);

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
        body: distilled.html.into_bytes(),
        plain_text: distilled.plain_text,
        toc_json,
        metadata_json,
        word_count: distilled.word_count,
        taxonomy,
    }
}

/// Evaluates an asset against `tier`, minifies SVGs if applicable, and stores kept blobs in `writer`.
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
    let decision = decide_media_for_asset(class, tier, rel_path, mime);

    let (encoding, payload): (BlobEncoding, Cow<'_, [u8]>) = match decision {
        MediaDecision::DropToAltText => return Ok(false),
        MediaDecision::KeepRaw => (BlobEncoding::Raw, Cow::Borrowed(raw_bytes)),
        MediaDecision::CompressZstd => {
            let is_svg = mime.trim().eq_ignore_ascii_case("image/svg+xml")
                || rel_path
                    .rsplit('.')
                    .next()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
            let data = if is_svg {
                match std::str::from_utf8(raw_bytes) {
                    Ok(svg_text) => Cow::Owned(minify_svg(svg_text).into_bytes()),
                    Err(_) => Cow::Borrowed(raw_bytes),
                }
            } else {
                Cow::Borrowed(raw_bytes)
            };
            (BlobEncoding::Zstd, data)
        }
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
}
