//! `build folder` packager (PGM-202).
//!
//! Walks a directory tree and packs its documents (Markdown, HTML, plain text,
//! and PDF text via `pdftotext`) and image assets into a single `.perg` archive.
//! The walk is sorted by file name so the same input always yields the same pack.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use walkdir::WalkDir;

use pergamon_core::error::Result;
use pergamon_core::pack::types::{DocType, DocumentInput, MediaTier, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{
    BuildOptions, BuildStats, extract_toc_from_html, ingest_asset,
    make_html_document_with_media_tier, rewrite_relative_asset_urls, slugify, unique_slug,
};

/// Packs every supported file under `input_dir` into a `.perg` archive at `output_path`.
///
/// Documents (`.md`, `.markdown`, `.html`, `.htm`, `.txt`, `.pdf`) become HTML documents;
/// images (`.svg`, `.png`, `.jpg`, `.jpeg`, `.webp`, `.avif`, `.bmp`, `.tif`, `.tiff`) are
/// filtered and stored through [`ingest_asset`] according to `options.media_tier`. Other
/// files are ignored. Files that cannot be read, or PDFs without extractable text, are
/// logged with `tracing::warn!` and counted in `skipped_files`.
///
/// `meta.media_tier` is set to `options.media_tier` so the pack header matches the
/// asset filtering that was applied.
///
/// # Errors
///
/// Returns an error if `input_dir` is not a directory, or if the pack cannot be created,
/// written, or finalized.
pub fn build_folder_pack(
    input_dir: &Path,
    output_path: &Path,
    mut meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    if !input_dir.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("not a directory: {}", input_dir.display()),
        )
        .into());
    }

    meta.media_tier = options.media_tier;
    let pack_id = meta.pack_id.clone();
    let language = meta.language.clone();
    let mut writer = PackWriter::create(output_path, meta, options.solid_block.clone())?;

    let limit = options.max_documents.unwrap_or(usize::MAX);
    let mut docs_added = 0usize;
    let mut seen_slugs = HashSet::new();
    let mut blobs_stored = 0usize;
    let mut blobs_dropped = 0usize;
    let mut skipped_files = 0usize;

    let mut doc_entries: Vec<(PathBuf, String, String)> = Vec::new();
    let mut asset_entries: Vec<(PathBuf, String, &'static str)> = Vec::new();

    for entry in WalkDir::new(input_dir).sort_by_file_name() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(error = %err, "skipping unreadable directory entry");
                skipped_files += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }

        let path = entry.path();
        let rel = rel_to_slash(path.strip_prefix(input_dir).unwrap_or(path));
        let Some(ext) = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };

        if is_document_ext(&ext) {
            doc_entries.push((path.to_path_buf(), rel, ext));
        } else if let Some(mime) = asset_mime(&ext) {
            asset_entries.push((path.to_path_buf(), rel, mime));
        }
    }

    // Ingest assets first so `known_assets` is complete before rewriting document URLs.
    let mut known_assets = HashSet::new();
    for (path, rel, mime) in asset_entries {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "skipping unreadable asset");
                skipped_files += 1;
                continue;
            }
        };
        let alt = stem_text(&path).replace(['_', '-'], " ");
        if ingest_asset(&mut writer, &rel, mime, &alt, &bytes, options.media_tier)? {
            known_assets.insert(rel);
            blobs_stored += 1;
        } else {
            blobs_dropped += 1;
        }
    }

    for (path, rel, ext) in doc_entries {
        if docs_added >= limit {
            break;
        }
        match document_for_file(
            &path,
            &rel,
            &ext,
            &pack_id,
            &language,
            &options.default_taxonomy,
            options.media_tier,
            &known_assets,
            &mut seen_slugs,
        ) {
            Some(doc) => {
                writer.add_document(doc);
                docs_added += 1;
            }
            None => skipped_files += 1,
        }
    }

    let meta = writer.finish()?;
    Ok(BuildStats {
        meta,
        blobs_stored,
        blobs_dropped,
        skipped_files,
    })
}

/// Converts one document file into a [`DocumentInput`], or `None` if it must be skipped.
#[allow(clippy::too_many_arguments)]
fn document_for_file(
    path: &Path,
    rel: &str,
    ext: &str,
    pack_id: &str,
    language: &str,
    default_taxonomy: &[String],
    media_tier: MediaTier,
    known_assets: &HashSet<String>,
    seen_slugs: &mut HashSet<String>,
) -> Option<DocumentInput> {
    let stem = stem_text(path);
    let base_rel_dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let (title, raw_html) = match ext {
        "pdf" => {
            let text = pdf_text(path)?;
            (stem, text_to_html(&text))
        }
        _ => {
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    tracing::warn!(path = %path.display(), error = %err, "skipping unreadable document");
                    return None;
                }
            };
            let source = String::from_utf8_lossy(&bytes);
            match ext {
                "md" | "markdown" => {
                    let (heading, html) = render_markdown(&source);
                    let rewritten =
                        rewrite_relative_asset_urls(&html, pack_id, base_rel_dir, known_assets);
                    (heading.unwrap_or(stem), rewritten)
                }
                "html" | "htm" => {
                    let title = html_title(&source)
                        .or_else(|| html_h1(&source))
                        .unwrap_or(stem);
                    let rewritten =
                        rewrite_relative_asset_urls(&source, pack_id, base_rel_dir, known_assets);
                    (title, rewritten)
                }
                _ => (stem, text_to_html(&source)),
            }
        }
    };

    let hints: Vec<&str> = rel
        .rsplit_once('/')
        .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect());
    let rel_no_ext = Path::new(rel).with_extension("");
    let slug = unique_slug(&slugify(&rel_no_ext.to_string_lossy()), seen_slugs);
    let metadata_json = serde_json::json!({ "source_path": rel }).to_string();

    Some(make_html_document_with_media_tier(
        slug,
        None,
        DocType::Article,
        title,
        None,
        None,
        None,
        language,
        &raw_html,
        &hints,
        default_taxonomy,
        Some(metadata_json),
        media_tier,
    ))
}

/// Renders Markdown to HTML and returns the first level-1 heading text, if any.
fn render_markdown(source: &str) -> (Option<String>, String) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<Event<'_>> = Parser::new_ext(source, options).collect();
    let heading = markdown_h1(&events);

    let mut html = String::with_capacity(source.len() * 2);
    pulldown_cmark::html::push_html(&mut html, events.into_iter());
    (heading, html)
}

/// Text of the first H1 event, so `#` lines inside code blocks are never mistaken for titles.
fn markdown_h1(events: &[Event<'_>]) -> Option<String> {
    let mut in_h1 = false;
    let mut text = String::new();
    for event in events {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) => in_h1 = true,
            Event::End(TagEnd::Heading(HeadingLevel::H1)) => break,
            Event::Text(part) | Event::Code(part) if in_h1 => text.push_str(part),
            _ => {}
        }
    }
    non_empty(collapse_whitespace(&text))
}

/// Text of the `<title>` element, with basic entities decoded.
fn html_title(html: &str) -> Option<String> {
    // ASCII lowercasing preserves byte offsets, so indices map back to `html`.
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let content_start = open + lower[open..].find('>')? + 1;
    let content_end = content_start + lower[content_start..].find("</title")?;
    non_empty(collapse_whitespace(&decode_entities(
        &html[content_start..content_end],
    )))
}

/// Text of the first `<h1>` element.
fn html_h1(html: &str) -> Option<String> {
    extract_toc_from_html(html)
        .into_iter()
        .find(|entry| entry.level == 1)
        .map(|entry| entry.title)
}

/// Wraps plain text in `<p>` elements, one per blank-line-separated paragraph, HTML-escaped.
fn text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut paragraph: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            flush_paragraph(&mut out, &mut paragraph);
        } else {
            paragraph.push(line);
        }
    }
    flush_paragraph(&mut out, &mut paragraph);
    out
}

fn flush_paragraph(out: &mut String, paragraph: &mut Vec<&str>) {
    if paragraph.is_empty() {
        return;
    }
    out.push_str("<p>");
    out.push_str(&escape_html(&paragraph.join(" ")));
    out.push_str("</p>\n");
    paragraph.clear();
}

/// Extracts PDF text with `pdftotext -- <path> -`. Returns `None` (after logging) when the
/// tool is missing, fails, or yields only whitespace.
fn pdf_text(path: &Path) -> Option<String> {
    let output = match Command::new("pdftotext")
        .arg("--")
        .arg(path)
        .arg("-")
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "pdftotext unavailable; skipping PDF");
            return None;
        }
    };
    if !output.status.success() {
        tracing::warn!(path = %path.display(), status = %output.status, "pdftotext failed; skipping PDF");
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() {
        tracing::warn!(path = %path.display(), "PDF has no extractable text; skipping");
        return None;
    }
    Some(text)
}

fn is_document_ext(ext: &str) -> bool {
    matches!(ext, "md" | "markdown" | "html" | "htm" | "txt" | "pdf")
}

fn asset_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

/// File stem as text, or `"untitled"` when the path has none.
fn stem_text(path: &Path) -> String {
    path.file_stem().map_or_else(
        || "untitled".to_string(),
        |s| s.to_string_lossy().into_owned(),
    )
}

/// Joins path components with `/` so pack-relative paths are identical on every platform.
fn rel_to_slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::{MediaTier, PackMetaInput};
    use pergamon_core::pack::verify::verify_pack;

    use super::*;

    /// Scratch directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pergamon-folder-{name}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pack_meta() -> PackMetaInput {
        PackMetaInput {
            pack_id: "folder-test".to_string(),
            title: "Folder Test".to_string(),
            description: "Folder packager fixture".to_string(),
            source_url: "https://example.org/folder".to_string(),
            license: "CC0-1.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write fixture");
    }

    fn write_fixture(root: &Path) {
        write(
            root,
            "guides/field-guide.md",
            b"# Field Guide to Water\n\nBoil water for one minute before drinking.\n\n\
              | Method | Time |\n|---|---|\n| Boil | 1 min |\n\n\
              ## Notes\n\n~~Old~~ advice.\n\n```\n# not a title\n```\n",
        );

        let bloat: String = (0..200).map(|i| format!("var v{i} = {i};\n")).collect();
        let html = format!(
            "<html><head><title>Shelter &amp; Warmth</title>\
             <script>{bloat}</script></head><body><nav>Menu</nav>\
             <h2>Insulation</h2><p>Dense packing keeps heat in.</p>\
             <script>track()</script></body></html>"
        );
        write(root, "guides/shelter.html", html.as_bytes());

        write(
            root,
            "notes/plain.txt",
            b"Rainwater harvesting needs a clean catchment.\n\nFilter <it> through sand.\n",
        );

        write(
            root,
            "diagrams/Circuit-Diagram.SVG",
            b"<!-- Created with Inkscape --><svg xmlns=\"http://www.w3.org/2000/svg\" \
              xmlns:inkscape=\"http://www.inkscape.org/namespaces/inkscape\">\
              <metadata>x</metadata>  <circle r=\"5\"/>  </svg>",
        );

        write(root, "photos/decorative.jpg", b"\xff\xd8\xff\xe0decorative");
    }

    #[test]
    fn folder_pack_round_trips_documents_and_media_tiers() {
        let tmp = TempDir::new("roundtrip");
        let input = tmp.path().join("in");
        write_fixture(&input);
        let out = tmp.path().join("pack.perg");

        let options = BuildOptions {
            media_tier: MediaTier::Diagrams,
            ..BuildOptions::default()
        };
        let stats = build_folder_pack(&input, &out, pack_meta(), options).expect("build");

        assert_eq!(stats.meta.document_count, 3);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.blobs_dropped, 1);
        assert_eq!(stats.skipped_files, 0);
        assert_eq!(stats.meta.media_tier, MediaTier::Diagrams);

        let report = verify_pack(&out).expect("verify");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        assert_eq!(reader.meta().document_count, 3);

        let md = reader
            .get_document_by_slug("guides-field-guide")
            .expect("markdown doc");
        assert_eq!(md.title, "Field Guide to Water");
        let md_body = String::from_utf8(reader.read_document_body(&md).expect("md body"))
            .expect("utf8 md body");
        assert!(md_body.contains("<table>"), "{md_body}");
        assert!(md_body.contains("<h2 id=\"notes\">Notes</h2>"), "{md_body}");

        let html = reader
            .get_document_by_slug("guides-shelter")
            .expect("html doc");
        assert_eq!(html.title, "Shelter & Warmth");
        let html_body = String::from_utf8(reader.read_document_body(&html).expect("html body"))
            .expect("utf8 html body");
        assert!(html_body.contains("Insulation"), "{html_body}");
        assert!(!html_body.contains("<script"), "{html_body}");
        assert!(!html_body.contains("var v0"), "{html_body}");

        let txt = reader.get_document_by_slug("notes-plain").expect("txt doc");
        assert_eq!(txt.title, "plain");
        let txt_body = String::from_utf8(reader.read_document_body(&txt).expect("txt body"))
            .expect("utf8 txt body");
        assert!(txt_body.contains("<p>Rainwater harvesting"), "{txt_body}");
        assert!(txt_body.contains("&lt;it&gt;"), "{txt_body}");

        let boil = reader.search_fts("boil", 10).expect("search boil");
        assert!(boil.iter().any(|h| h.slug == "guides-field-guide"));
        let insulation = reader
            .search_fts("insulation", 10)
            .expect("search insulation");
        assert!(insulation.iter().any(|h| h.slug == "guides-shelter"));
        let rainwater = reader
            .search_fts("rainwater", 10)
            .expect("search rainwater");
        assert!(rainwater.iter().any(|h| h.slug == "notes-plain"));

        let (mime, svg) = reader
            .get_asset_by_path("diagrams/Circuit-Diagram.SVG")
            .expect("svg stored");
        assert_eq!(mime, "image/svg+xml");
        let svg = String::from_utf8(svg).expect("utf8 svg");
        assert!(!svg.contains("Inkscape"), "{svg}");
        assert!(!svg.contains("<metadata"), "{svg}");
        assert!(!svg.contains("<!--"), "{svg}");

        assert!(reader.get_asset_by_path("photos/decorative.jpg").is_err());
    }

    #[test]
    fn max_documents_caps_documents_but_not_assets() {
        let tmp = TempDir::new("cap");
        let input = tmp.path().join("in");
        write_fixture(&input);
        let out = tmp.path().join("capped.perg");

        let options = BuildOptions {
            max_documents: Some(2),
            ..BuildOptions::default()
        };
        let stats = build_folder_pack(&input, &out, pack_meta(), options).expect("build");

        assert_eq!(stats.meta.document_count, 2);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.blobs_dropped, 1);
        assert_eq!(stats.skipped_files, 0);
        assert!(verify_pack(&out).expect("verify").is_ok());
    }

    #[test]
    fn pdf_without_extractable_text_is_skipped_not_fatal() {
        let tmp = TempDir::new("pdf");
        let input = tmp.path().join("in");
        write(&input, "broken.pdf", b"definitely not a pdf");
        write(&input, "keep.txt", b"Still packed.\n");
        let out = tmp.path().join("pdf.perg");

        let stats =
            build_folder_pack(&input, &out, pack_meta(), BuildOptions::default()).expect("build");

        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.skipped_files, 1);
        assert!(verify_pack(&out).expect("verify").is_ok());
    }

    #[test]
    fn missing_input_directory_is_an_error() {
        let tmp = TempDir::new("missing");
        let result = build_folder_pack(
            &tmp.path().join("does-not-exist"),
            &tmp.path().join("out.perg"),
            pack_meta(),
            BuildOptions::default(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn text_to_html_escapes_and_splits_paragraphs() {
        assert_eq!(
            text_to_html("a < b &\r\nsecond line\n\n\n  third  \n"),
            "<p>a &lt; b &amp; second line</p>\n<p>third</p>\n"
        );
        assert_eq!(text_to_html("   \n\n"), "");
    }

    #[test]
    fn markdown_title_ignores_code_block_headings() {
        let (title, html) = render_markdown("```\n# fake\n```\n\n# Real *Title*\n\ntext");
        assert_eq!(title.as_deref(), Some("Real Title"));
        assert!(html.contains("<h1>Real <em>Title</em></h1>"), "{html}");

        let (none, _) = render_markdown("## Only level two");
        assert_eq!(none, None);
    }

    #[test]
    fn html_title_and_h1_fallbacks() {
        assert_eq!(
            html_title("<TITLE> A &amp; B </TITLE>").as_deref(),
            Some("A & B")
        );
        assert_eq!(html_title("<title></title>"), None);
        assert_eq!(
            html_h1("<body><h1>Heading &amp; Co</h1></body>").as_deref(),
            Some("Heading & Co")
        );
    }

    #[test]
    fn duplicate_stems_get_unique_slugs() {
        let tmp = TempDir::new("slugs");
        let input = tmp.path().join("in");
        write(&input, "a.md", b"# A\n\nfirst\n");
        write(&input, "a.txt", b"second\n");
        write(&input, "Nested/A.md", b"# Nested\n\nthird\n");
        let out = tmp.path().join("slugs.perg");

        let stats =
            build_folder_pack(&input, &out, pack_meta(), BuildOptions::default()).expect("build");
        assert_eq!(stats.meta.document_count, 3);

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        for slug in ["a", "a-2", "nested-a"] {
            reader
                .get_document_by_slug(slug)
                .unwrap_or_else(|_| panic!("missing slug {slug}"));
        }
    }

    #[test]
    fn rewrites_relative_asset_urls_in_markdown_and_html_documents() {
        let tmp = TempDir::new("asset-rewrite");
        let input = tmp.path().join("in");
        write(
            &input,
            "articles/guide.md",
            b"# Solar Guide\n\n![Circuit](../z-diagrams/circuit.svg)\n\n[Open SVG](../z-diagrams/circuit.svg)\n\n![Dropped](../photos/sunset.jpg)\n",
        );
        write(
            &input,
            "articles/page.html",
            b"<html><head><title>Page</title></head><body><h1>Page</h1><img src=\"../z-diagrams/circuit.svg\" alt=\"Diagram\"><img src=\"../../escape.svg\" alt=\"Escape\"><a href=\"https://example.org\">External</a></body></html>",
        );
        write(
            &input,
            "z-diagrams/circuit.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"4\"/></svg>",
        );
        write(&input, "photos/sunset.jpg", b"\xff\xd8\xff\xe0sunset");

        let out = tmp.path().join("rewritten.perg");
        let stats =
            build_folder_pack(&input, &out, pack_meta(), BuildOptions::default()).expect("build");
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.blobs_dropped, 1);

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        let md = reader.get_document_by_slug("articles-guide").expect("md");
        let md_body =
            String::from_utf8(reader.read_document_body(&md).expect("md body")).expect("utf8");
        assert!(
            md_body.contains("src=\"/asset/folder-test/z-diagrams/circuit.svg\""),
            "{md_body}"
        );
        assert!(
            md_body.contains("href=\"/asset/folder-test/z-diagrams/circuit.svg\""),
            "{md_body}"
        );
        // Dropped asset was not stored, so it must not be rewritten to /asset/.
        assert!(
            !md_body.contains("/asset/folder-test/photos/sunset.jpg"),
            "{md_body}"
        );

        let html_doc = reader
            .get_document_by_slug("articles-page")
            .expect("html doc");
        let html_body = String::from_utf8(reader.read_document_body(&html_doc).expect("html body"))
            .expect("utf8");
        assert!(
            html_body.contains("src=\"/asset/folder-test/z-diagrams/circuit.svg\""),
            "{html_body}"
        );
        assert!(
            !html_body.contains("/asset/folder-test/escape.svg"),
            "{html_body}"
        );
        assert!(
            html_body.contains("href=\"https://example.org\""),
            "{html_body}"
        );
    }

    #[test]
    fn text_media_tier_strips_inline_data_uri_images() {
        let tmp = TempDir::new("text-tier-data-uri");
        let input = tmp.path().join("in");
        write(
            &input,
            "inline.html",
            b"<html><head><title>Inline</title></head><body><h1>Inline</h1><p><img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"Chart\"></p></body></html>",
        );

        let out = tmp.path().join("text.perg");
        let options = BuildOptions {
            media_tier: MediaTier::Text,
            ..BuildOptions::default()
        };
        build_folder_pack(&input, &out, pack_meta(), options).expect("build");

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        let doc = reader.get_document_by_slug("inline").expect("doc");
        let body = String::from_utf8(reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(!body.contains("data:image/png"), "{body}");
        assert!(body.contains(r#"alt="Chart""#), "{body}");
    }
}
