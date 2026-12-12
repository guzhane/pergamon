//! Project Gutenberg & Standard Ebooks packager (`build gutenberg`).
//!
//! Walks an input directory for `.epub` archives and standalone `.html`/`.htm`
//! books, extracts metadata, cover art, and spine chapters, distills HTML via
//! [`crate::builder::make_html_document`], and writes a `.perg` v1 pack.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use quick_xml::Reader;
use quick_xml::events::Event;
use tracing::warn;
use walkdir::WalkDir;
use zip::ZipArchive;

use pergamon_core::error::{PergamonError, Result};
use pergamon_core::pack::types::{DocType, DocumentInput, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{
    BuildOptions, BuildStats, TocEntry, extract_toc_from_html, ingest_asset, make_html_document,
    slugify, unique_slug,
};

/// Builds a `.perg` pack from `.epub` and standalone `.html`/`.htm` books in `input_dir`.
pub fn build_gutenberg_pack(
    input_dir: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    let mut skipped_files = 0usize;
    let paths = collect_book_paths(input_dir, &mut skipped_files)?;

    let mut writer = PackWriter::create(output_path, meta.clone(), options.solid_block.clone())?;
    let mut seen_slugs = HashSet::new();
    let mut docs_emitted = 0usize;
    let mut blobs_stored = 0usize;
    let mut blobs_dropped = 0usize;

    for path in paths {
        if options
            .max_documents
            .is_some_and(|limit| docs_emitted >= limit)
        {
            break;
        }

        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);

        match ext.as_deref() {
            Some("epub") => {
                if let Err(err) = process_epub(
                    &path,
                    &meta,
                    &options,
                    &mut writer,
                    &mut seen_slugs,
                    &mut docs_emitted,
                    &mut blobs_stored,
                    &mut blobs_dropped,
                ) {
                    warn!(path = %path.display(), error = %err, "skipping unreadable or corrupt EPUB");
                    skipped_files += 1;
                }
            }
            Some("html" | "htm") => {
                if let Err(err) = process_standalone_html(
                    &path,
                    &meta,
                    &options,
                    &mut writer,
                    &mut seen_slugs,
                    &mut docs_emitted,
                ) {
                    warn!(path = %path.display(), error = %err, "skipping unreadable HTML book");
                    skipped_files += 1;
                }
            }
            _ => {}
        }
    }

    let pack_meta = writer.finish()?;
    Ok(BuildStats {
        meta: pack_meta,
        blobs_stored,
        blobs_dropped,
        skipped_files,
    })
}

fn collect_book_paths(input_dir: &Path, skipped_files: &mut usize) -> Result<Vec<PathBuf>> {
    std::fs::metadata(input_dir)?;
    let mut paths = Vec::new();

    for entry in WalkDir::new(input_dir) {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                warn!(error = %err, "skipping unreadable directory entry");
                *skipped_files += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let is_book = entry
            .path()
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("epub")
                    || ext.eq_ignore_ascii_case("html")
                    || ext.eq_ignore_ascii_case("htm")
            });
        if is_book {
            paths.push(entry.into_path());
        }
    }

    paths.sort();
    Ok(paths)
}

#[derive(Clone, Debug)]
struct ManifestItem {
    href: String,
    media_type: String,
    properties: String,
}

#[derive(Default, Debug)]
struct OpfPackage {
    title: Option<String>,
    authors: Vec<String>,
    language: Option<String>,
    subjects: Vec<String>,
    published_year: Option<i64>,
    cover_meta_id: Option<String>,
    manifest: HashMap<String, ManifestItem>,
    spine: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn process_epub(
    path: &Path,
    meta: &PackMetaInput,
    options: &BuildOptions,
    writer: &mut PackWriter,
    seen_slugs: &mut HashSet<String>,
    docs_emitted: &mut usize,
    blobs_stored: &mut usize,
    blobs_dropped: &mut usize,
) -> Result<()> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|err| PergamonError::InvalidPack(format!("invalid EPUB zip: {err}")))?;

    let opf_path = find_opf_path(&mut archive)?;
    let opf_dir = opf_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();
    let opf_bytes = read_zip_entry_bytes(&mut archive, &opf_path)?;
    let opf_xml = String::from_utf8_lossy(&opf_bytes);
    let opf = parse_opf(&opf_xml)?;

    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled Book");
    let title = opf
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_title)
        .to_string();

    let author = (!opf.authors.is_empty()).then(|| opf.authors.join(", "));
    let language = opf
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.language)
        .to_string();

    let book_slug = unique_slug(&slugify(&title), seen_slugs);

    let mut taxonomy_hints: Vec<&str> = opf.subjects.iter().map(String::as_str).collect();
    taxonomy_hints.push("literature");

    let cover_asset_path = ingest_epub_cover(
        &mut archive,
        &opf,
        &opf_dir,
        &book_slug,
        options,
        writer,
        blobs_stored,
        blobs_dropped,
    );

    let mut chapter_docs: Vec<DocumentInput> = Vec::new();
    let mut toc_entries: Vec<TocEntry> = Vec::new();

    for idref in &opf.spine {
        if options
            .max_documents
            .is_some_and(|limit| *docs_emitted + 1 + chapter_docs.len() >= limit)
        {
            break;
        }

        let Some(item) = opf.manifest.get(idref) else {
            continue;
        };
        if !is_html_manifest_item(item) {
            continue;
        }

        let entry_path = resolve_zip_path(&opf_dir, &item.href);
        let raw_bytes = match read_zip_entry_bytes(&mut archive, &entry_path) {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(
                    path = %path.display(),
                    entry = %entry_path,
                    error = %err,
                    "skipping missing EPUB spine item"
                );
                continue;
            }
        };
        let raw_html = String::from_utf8_lossy(&raw_bytes);

        let chapter_num = chapter_docs.len() + 1;
        let chapter_title = extract_html_heading_or_title(&raw_html)
            .unwrap_or_else(|| format!("Chapter {chapter_num}"));
        let chapter_slug = unique_slug(
            &format!("{book_slug}-{}", slugify(&chapter_title)),
            seen_slugs,
        );

        let chapter_doc = make_html_document(
            chapter_slug.clone(),
            Some(book_slug.clone()),
            DocType::Chapter,
            chapter_title.clone(),
            None,
            author.clone(),
            opf.published_year,
            language.clone(),
            &raw_html,
            &taxonomy_hints,
            &options.default_taxonomy,
            None,
        );

        toc_entries.push(TocEntry {
            level: 1,
            id: chapter_slug,
            title: chapter_title,
        });
        chapter_docs.push(chapter_doc);
    }

    let book_html = build_book_index_html(
        &title,
        author.as_deref(),
        cover_asset_path.as_deref(),
        &toc_entries,
    );
    let mut book_doc = make_html_document(
        book_slug,
        None,
        DocType::Book,
        title,
        None,
        author,
        opf.published_year,
        language,
        &book_html,
        &taxonomy_hints,
        &options.default_taxonomy,
        None,
    );
    book_doc.toc_json = if toc_entries.is_empty() {
        None
    } else {
        serde_json::to_string(&toc_entries).ok()
    };

    writer.add_document(book_doc);
    *docs_emitted += 1;

    for chapter_doc in chapter_docs {
        writer.add_document(chapter_doc);
        *docs_emitted += 1;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ingest_epub_cover(
    archive: &mut ZipArchive<File>,
    opf: &OpfPackage,
    opf_dir: &str,
    book_slug: &str,
    options: &BuildOptions,
    writer: &mut PackWriter,
    blobs_stored: &mut usize,
    blobs_dropped: &mut usize,
) -> Option<String> {
    let cover_item = find_cover_item(opf)?;
    let zip_path = resolve_zip_path(opf_dir, &cover_item.href);
    let bytes = match read_zip_entry_bytes(archive, &zip_path) {
        Ok(b) => b,
        Err(err) => {
            warn!(entry = %zip_path, error = %err, "failed to read EPUB cover asset");
            return None;
        }
    };

    let ext = infer_image_ext(&cover_item.href, &cover_item.media_type);
    let asset_path = format!("{book_slug}/cover.{ext}");
    match ingest_asset(
        writer,
        &asset_path,
        &cover_item.media_type,
        "Book cover",
        &bytes,
        options.media_tier,
    ) {
        Ok(true) => {
            *blobs_stored += 1;
            Some(asset_path)
        }
        Ok(false) => {
            *blobs_dropped += 1;
            None
        }
        Err(err) => {
            warn!(asset = %asset_path, error = %err, "failed to ingest EPUB cover asset");
            None
        }
    }
}

fn process_standalone_html(
    path: &Path,
    meta: &PackMetaInput,
    options: &BuildOptions,
    writer: &mut PackWriter,
    seen_slugs: &mut HashSet<String>,
    docs_emitted: &mut usize,
) -> Result<()> {
    let raw_bytes = std::fs::read(path)?;
    let raw_html = String::from_utf8_lossy(&raw_bytes);

    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled Book");
    let title = extract_html_title_tag(&raw_html)
        .or_else(|| {
            extract_toc_from_html(&raw_html)
                .into_iter()
                .next()
                .map(|t| t.title)
        })
        .unwrap_or_else(|| fallback_title.to_string());

    let author = extract_html_meta_content(&raw_html, &["author", "dc.creator"]);
    let language = extract_html_meta_content(&raw_html, &["dc.language", "language"])
        .unwrap_or_else(|| meta.language.clone());
    let published_year =
        extract_html_meta_content(&raw_html, &["dc.date", "dcterms.created", "date"])
            .and_then(|d| parse_year(&d));

    let book_slug = unique_slug(&slugify(&title), seen_slugs);
    let doc = make_html_document(
        book_slug,
        None,
        DocType::Book,
        title,
        None,
        author,
        published_year,
        language,
        &raw_html,
        &["literature"],
        &options.default_taxonomy,
        None,
    );

    writer.add_document(doc);
    *docs_emitted += 1;
    Ok(())
}

fn find_opf_path(archive: &mut ZipArchive<File>) -> Result<String> {
    if let Ok(bytes) = read_zip_entry_bytes(archive, "META-INF/container.xml") {
        let xml = String::from_utf8_lossy(&bytes);
        if let Some(full_path) = parse_container_xml(&xml) {
            return Ok(full_path);
        }
    }

    let mut opf_candidates: Vec<String> = archive
        .file_names()
        .filter(|name| name.to_ascii_lowercase().ends_with(".opf"))
        .map(str::to_string)
        .collect();
    opf_candidates.sort();

    opf_candidates
        .into_iter()
        .next()
        .ok_or_else(|| PergamonError::InvalidPack("EPUB archive contains no .opf package".into()))
}

fn parse_container_xml(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => {
                if e.local_name().as_ref() == b"rootfile" {
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"full-path"
                            && let Ok(val) = attr.unescape_value()
                        {
                            let trimmed = val.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_string());
                            }
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

fn parse_opf(xml: &str) -> Result<OpfPackage> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut opf = OpfPackage::default();
    let mut active_meta_tag: Option<String> = None;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let local_str = std::str::from_utf8(local.as_ref()).unwrap_or("");
                match local_str {
                    "title" | "creator" | "language" | "subject" | "date" => {
                        active_meta_tag = Some(local_str.to_string());
                        text_buf.clear();
                    }
                    "meta" => handle_opf_meta_attrs(&e, &mut opf),
                    "item" => handle_opf_manifest_item(&e, &mut opf),
                    "itemref" => handle_opf_itemref(&e, &mut opf),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                let local_str = std::str::from_utf8(local.as_ref()).unwrap_or("");
                match local_str {
                    "meta" => handle_opf_meta_attrs(&e, &mut opf),
                    "item" => handle_opf_manifest_item(&e, &mut opf),
                    "itemref" => handle_opf_itemref(&e, &mut opf),
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if active_meta_tag.is_some()
                    && let Ok(txt) = e.unescape()
                {
                    text_buf.push_str(&txt);
                }
            }
            Ok(Event::CData(e)) => {
                if active_meta_tag.is_some()
                    && let Ok(txt) = std::str::from_utf8(e.as_ref())
                {
                    text_buf.push_str(txt);
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                let local_str = std::str::from_utf8(local.as_ref()).unwrap_or("");
                if active_meta_tag.as_deref() == Some(local_str) {
                    let val = text_buf.trim().to_string();
                    if !val.is_empty() {
                        match local_str {
                            "title" if opf.title.is_none() => opf.title = Some(val),
                            "creator" => opf.authors.push(val),
                            "language" if opf.language.is_none() => opf.language = Some(val),
                            "subject" => opf.subjects.push(val),
                            "date" if opf.published_year.is_none() => {
                                opf.published_year = parse_year(&val);
                            }
                            _ => {}
                        }
                    }
                    active_meta_tag = None;
                    text_buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(PergamonError::InvalidPack(format!(
                    "malformed OPF XML: {err}"
                )));
            }
            _ => {}
        }
    }

    Ok(opf)
}

fn handle_opf_meta_attrs(e: &quick_xml::events::BytesStart<'_>, opf: &mut OpfPackage) {
    let mut name_val = None;
    let mut content_val = None;
    for attr in e.attributes().flatten() {
        let key = attr.key.local_name();
        if let Ok(val) = attr.unescape_value() {
            match key.as_ref() {
                b"name" => name_val = Some(val.trim().to_string()),
                b"content" => content_val = Some(val.trim().to_string()),
                _ => {}
            }
        }
    }
    if name_val.as_deref() == Some("cover")
        && let Some(id) = content_val
        && !id.is_empty()
    {
        opf.cover_meta_id = Some(id);
    }
}

fn handle_opf_manifest_item(e: &quick_xml::events::BytesStart<'_>, opf: &mut OpfPackage) {
    let mut id = None;
    let mut href = None;
    let mut media_type = String::new();
    let mut properties = String::new();

    for attr in e.attributes().flatten() {
        let key = attr.key.local_name();
        if let Ok(val) = attr.unescape_value() {
            match key.as_ref() {
                b"id" => id = Some(val.trim().to_string()),
                b"href" => href = Some(val.trim().to_string()),
                b"media-type" => media_type = val.trim().to_string(),
                b"properties" => properties = val.trim().to_string(),
                _ => {}
            }
        }
    }

    if let (Some(id), Some(href)) = (id, href)
        && !id.is_empty()
        && !href.is_empty()
    {
        opf.manifest.insert(
            id,
            ManifestItem {
                href,
                media_type,
                properties,
            },
        );
    }
}

fn handle_opf_itemref(e: &quick_xml::events::BytesStart<'_>, opf: &mut OpfPackage) {
    for attr in e.attributes().flatten() {
        if attr.key.local_name().as_ref() == b"idref"
            && let Ok(val) = attr.unescape_value()
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                opf.spine.push(trimmed.to_string());
            }
        }
    }
}

fn find_cover_item(opf: &OpfPackage) -> Option<&ManifestItem> {
    if let Some(item) = opf.manifest.values().find(|item| {
        item.properties
            .split_whitespace()
            .any(|p| p == "cover-image")
    }) {
        return Some(item);
    }

    if let Some(cover_id) = opf.cover_meta_id.as_deref()
        && let Some(item) = opf.manifest.get(cover_id)
        && is_image_item(item)
    {
        return Some(item);
    }

    opf.manifest
        .iter()
        .find(|(id, item)| id.to_ascii_lowercase().contains("cover") && is_image_item(item))
        .map(|(_, item)| item)
}

fn is_image_item(item: &ManifestItem) -> bool {
    if item
        .media_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("image/")
    {
        return true;
    }
    matches!(
        item.href
            .rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff")
    )
}

fn is_html_manifest_item(item: &ManifestItem) -> bool {
    let mime = item.media_type.trim().to_ascii_lowercase();
    if mime == "application/xhtml+xml" || mime == "text/html" {
        return true;
    }
    if mime.is_empty() {
        let lower_href = item.href.to_ascii_lowercase();
        return lower_href.ends_with(".xhtml")
            || lower_href.ends_with(".html")
            || lower_href.ends_with(".htm");
    }
    false
}

fn infer_image_ext(href: &str, media_type: &str) -> String {
    if let Some((_, ext)) = href.rsplit_once('.') {
        let clean = ext
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !clean.is_empty() && !clean.contains('/') && clean.len() <= 8 {
            return clean;
        }
    }
    match media_type.trim().to_ascii_lowercase().as_str() {
        "image/svg+xml" => "svg",
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "bin",
    }
    .to_string()
}

fn resolve_zip_path(base_dir: &str, href: &str) -> String {
    let without_frag = href.split('#').next().unwrap_or(href);
    let decoded = without_frag.replace("%20", " ");
    let mut parts: Vec<&str> = Vec::new();

    if !base_dir.is_empty() {
        for seg in base_dir.split(['/', '\\']) {
            if !seg.is_empty() && seg != "." {
                parts.push(seg);
            }
        }
    }

    for seg in decoded.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }

    parts.join("/")
}

fn read_zip_entry_bytes(archive: &mut ZipArchive<File>, path: &str) -> Result<Vec<u8>> {
    let normalized = path.trim_start_matches("./");
    if let Ok(mut entry) = archive.by_name(normalized) {
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        return Ok(buf);
    }

    let matched_name = archive
        .file_names()
        .find(|name| name.eq_ignore_ascii_case(normalized))
        .map(str::to_string);

    if let Some(name) = matched_name {
        let mut entry = archive
            .by_name(&name)
            .map_err(|err| PergamonError::NotFound(format!("{path}: {err}")))?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        return Ok(buf);
    }

    Err(PergamonError::NotFound(format!(
        "missing zip entry '{path}'"
    )))
}

fn parse_year(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    for window in bytes.windows(4) {
        if window.iter().all(u8::is_ascii_digit)
            && let Ok(s) = std::str::from_utf8(window)
            && let Ok(year) = s.parse::<i64>()
        {
            return Some(year);
        }
    }
    None
}

fn extract_html_heading_or_title(html: &str) -> Option<String> {
    extract_toc_from_html(html)
        .into_iter()
        .next()
        .map(|entry| entry.title)
        .or_else(|| extract_html_title_tag(html))
}

fn extract_html_title_tag(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let gt = html[start..].find('>')? + start + 1;
    let end = lower[gt..].find("</title>")? + gt;
    let collapsed = html[gt..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

fn extract_html_meta_content(html: &str, names: &[&str]) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(rel_end) = html[start..].find('>') else {
            break;
        };
        let tag = &html[start..=start + rel_end];
        if let Some(name) = extract_attr(tag, "name")
            && names.iter().any(|target| name.eq_ignore_ascii_case(target))
            && let Some(content) = extract_attr(tag, "content")
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        pos = start + rel_end + 1;
    }
    None
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let idx = lower.find(&needle)?;
    let rest = tag[idx + needle.len()..].trim_start();
    let (quote, after) = if let Some(s) = rest.strip_prefix('"') {
        ('"', s)
    } else if let Some(s) = rest.strip_prefix('\'') {
        ('\'', s)
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        let val = rest[..end].trim();
        return (!val.is_empty()).then(|| val.to_string());
    };
    let end = after.find(quote)?;
    let val = after[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
}

fn build_book_index_html(
    title: &str,
    author: Option<&str>,
    cover_asset_path: Option<&str>,
    toc: &[TocEntry],
) -> String {
    let mut html = format!("<h1>{}</h1>", escape_html(title));
    if let Some(author) = author {
        html.push_str(&format!("<p>By {}</p>", escape_html(author)));
    }
    if let Some(cover) = cover_asset_path {
        html.push_str(&format!(
            "<p><img src=\"{}\" alt=\"Cover of {}\"></p>",
            escape_html(cover),
            escape_html(title)
        ));
    }
    if !toc.is_empty() {
        html.push_str("<section><h2>Table of Contents</h2><ol>");
        for entry in toc {
            html.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                escape_html(&entry.id),
                escape_html(&entry.title)
            ));
        }
        html.push_str("</ol></section>");
    }
    html
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    use zip::write::SimpleFileOptions;

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::MediaTier;
    use pergamon_core::pack::verify::verify_pack;

    use crate::distill::distill_html;

    use super::*;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let path = std::env::temp_dir().join(format!("pergamon-gutenberg-{name}-{nanos}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_meta() -> PackMetaInput {
        PackMetaInput {
            pack_id: "gutenberg-test".to_string(),
            title: "Gutenberg Test Pack".to_string(),
            description: "Literature test pack".to_string(),
            source_url: "https://www.gutenberg.org".to_string(),
            license: "Public Domain".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn write_minimal_epub(epub_path: &Path, ch1_html: &str, ch2_html: &str, cover_svg: &str) {
        let file = File::create(epub_path).expect("create epub");
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();

        zip.start_file("META-INF/container.xml", opts)
            .expect("container");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
        )
        .expect("write container");

        zip.start_file("OEBPS/content.opf", opts).expect("opf");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Voyage to the Lighthouse</dc:title>
    <dc:creator>Clara Vance</dc:creator>
    <dc:language>en</dc:language>
    <dc:subject>Maritime Fiction</dc:subject>
    <dc:date>1912-04-15</dc:date>
  </metadata>
  <manifest>
    <item id="cover-img" href="images/cover.svg" media-type="image/svg+xml" properties="cover-image"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#,
        )
        .expect("write opf");

        zip.start_file("OEBPS/images/cover.svg", opts)
            .expect("cover");
        zip.write_all(cover_svg.as_bytes()).expect("write cover");

        zip.start_file("OEBPS/ch1.xhtml", opts).expect("ch1");
        zip.write_all(ch1_html.as_bytes()).expect("write ch1");

        zip.start_file("OEBPS/ch2.xhtml", opts).expect("ch2");
        zip.write_all(ch2_html.as_bytes()).expect("write ch2");

        zip.finish().expect("finish epub");
    }

    #[test]
    fn builds_pack_from_epub_and_standalone_html_and_verifies() {
        let tmp = TempDirGuard::new("full");
        let input_dir = tmp.path.join("books");
        std::fs::create_dir_all(&input_dir).expect("input dir");
        let output_path = tmp.path.join("gutenberg.perg");

        let ch1_html = r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Chapter One</title><script>ignored()</script></head>
<body>
  <h1>The Harbor at Dawn</h1>
  <p>The brass lantern flickered above the pier as the tide rolled out.</p>
</body>
</html>"#;

        let ch2_html = r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Chapter Two</title></head>
<body>
  <h1>The Reef Crossing</h1>
  <p>Captain Vance consulted the astrolabe and steered past the basalt shoals.</p>
</body>
</html>"#;

        let cover_svg = r#"<!-- comment --><svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><metadata>meta</metadata><rect width="100" height="100"/></svg>"#;

        write_minimal_epub(
            &input_dir.join("lighthouse.epub"),
            ch1_html,
            ch2_html,
            cover_svg,
        );

        let standalone_html = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Letters from the Observatory</title>
  <meta name="author" content="Arthur Pendelton">
  <meta name="dc.date" content="1889">
</head>
<body>
  <h1>Letters from the Observatory</h1>
  <p>Observations of Jupiter and its Galilean moons through winter glass.</p>
</body>
</html>"#;
        std::fs::write(input_dir.join("observatory.html"), standalone_html)
            .expect("write standalone html");

        let stats = build_gutenberg_pack(
            &input_dir,
            &output_path,
            test_meta(),
            BuildOptions::default(),
        )
        .expect("build gutenberg pack");

        assert_eq!(stats.meta.document_count, 4);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.skipped_files, 0);

        let report = verify_pack(&output_path).expect("verify pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let reader = PackReader::open(&output_path, 4096, 4).expect("open pack");

        let book = reader
            .get_document_by_slug("voyage-to-the-lighthouse")
            .expect("book doc");
        assert_eq!(book.doc_type, DocType::Book);
        assert_eq!(book.author.as_deref(), Some("Clara Vance"));
        assert_eq!(book.published_year, Some(1912));
        assert_eq!(book.language, "en");
        let toc: Vec<TocEntry> =
            serde_json::from_str(book.toc_json.as_deref().expect("toc_json")).expect("parse toc");
        assert_eq!(toc.len(), 2);
        assert_eq!(toc[0].title, "The Harbor at Dawn");
        assert_eq!(toc[1].title, "The Reef Crossing");

        let ch1 = reader
            .get_document_by_slug(&toc[0].id)
            .expect("chapter 1 doc");
        assert_eq!(ch1.doc_type, DocType::Chapter);
        assert_eq!(ch1.parent_doc_id, Some(book.doc_id));
        let ch1_body = String::from_utf8(reader.read_document_body(&ch1).expect("ch1 body"))
            .expect("utf8 ch1");
        assert_eq!(ch1_body, distill_html(ch1_html).html);

        let ch2 = reader
            .get_document_by_slug(&toc[1].id)
            .expect("chapter 2 doc");
        assert_eq!(ch2.doc_type, DocType::Chapter);
        assert_eq!(ch2.parent_doc_id, Some(book.doc_id));
        let ch2_body = String::from_utf8(reader.read_document_body(&ch2).expect("ch2 body"))
            .expect("utf8 ch2");
        assert_eq!(ch2_body, distill_html(ch2_html).html);

        let (cover_mime, cover_bytes) = reader
            .get_asset_by_path("voyage-to-the-lighthouse/cover.svg")
            .expect("cover asset");
        assert_eq!(cover_mime, "image/svg+xml");
        let cover_text = String::from_utf8(cover_bytes).expect("utf8 cover");
        assert!(!cover_text.contains("comment"));
        assert!(!cover_text.contains("<metadata>"));

        let hits = reader.search_fts("astrolabe", 10).expect("fts search");
        assert!(
            hits.iter().any(|h| h.doc_id == ch2.doc_id),
            "expected chapter 2 in FTS hits: {hits:?}"
        );

        let standalone = reader
            .get_document_by_slug("letters-from-the-observatory")
            .expect("standalone book");
        assert_eq!(standalone.doc_type, DocType::Book);
        assert_eq!(standalone.author.as_deref(), Some("Arthur Pendelton"));
        assert_eq!(standalone.published_year, Some(1889));
    }

    #[test]
    fn skips_corrupt_epub_and_respects_max_documents() {
        let tmp = TempDirGuard::new("corrupt-and-limit");
        let input_dir = tmp.path.join("books");
        std::fs::create_dir_all(&input_dir).expect("input dir");
        let output_path = tmp.path.join("limited.perg");

        std::fs::write(input_dir.join("01-broken.epub"), b"not a valid zip")
            .expect("write broken epub");
        write_minimal_epub(
            &input_dir.join("02-valid.epub"),
            "<html><body><h1>Ch 1</h1><p>First.</p></body></html>",
            "<html><body><h1>Ch 2</h1><p>Second.</p></body></html>",
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        );

        let options = BuildOptions {
            max_documents: Some(2),
            ..BuildOptions::default()
        };
        let stats =
            build_gutenberg_pack(&input_dir, &output_path, test_meta(), options).expect("build");

        assert_eq!(stats.skipped_files, 1);
        assert_eq!(stats.meta.document_count, 2);
    }
}
