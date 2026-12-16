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
use pergamon_core::pack::types::{DocType, DocumentInput, MAX_BLOB_RAW_BYTES, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{
    BuildOptions, BuildStats, TocEntry, extract_html_tag_attr, extract_toc_from_html, find_tag_end,
    ingest_asset, ingest_asset_with_class, make_html_document_with_media_tier,
    rewrite_relative_asset_urls, slugify, unique_slug,
};
use crate::media::MediaClass;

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

    let opf_subjects = (!opf.subjects.is_empty()).then(|| opf.subjects.join("; "));
    let book_taxonomy = classify_gutenberg_culture_taxonomy(
        &title,
        None,
        opf_subjects.as_deref(),
        None,
        &options.default_taxonomy,
    );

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

    // Keep chapter asset rewriting isolated from the book index cover path so broken
    // chapter `../cover.*` references cannot falsely resolve to `{book_slug}/cover.{ext}`.
    let mut chapter_known_assets: HashSet<String> = HashSet::new();

    let manifest_mime_by_zip_path: HashMap<String, String> = opf
        .manifest
        .values()
        .map(|item| {
            (
                resolve_zip_path(&opf_dir, &item.href),
                item.media_type.trim().to_string(),
            )
        })
        .collect();
    let mut seen_zip_images: HashSet<String> = HashSet::new();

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

        let chapter_zip_dir = entry_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        for (raw_src, alt) in extract_chapter_img_refs(&raw_html) {
            let Some(zip_img_path) = resolve_zip_path_checked(chapter_zip_dir, &raw_src) else {
                continue;
            };
            let mime = manifest_mime_by_zip_path
                .get(&zip_img_path)
                .filter(|m| !m.is_empty())
                .cloned()
                .or_else(|| infer_image_mime(&zip_img_path).map(str::to_string));
            let Some(mime) = mime else {
                continue;
            };
            if !mime.to_ascii_lowercase().starts_with("image/") {
                continue;
            }

            let asset_path = format!("{book_slug}/{zip_img_path}");
            if seen_zip_images.insert(zip_img_path.clone()) {
                match read_zip_entry_bytes(&mut archive, &zip_img_path) {
                    Ok(img_bytes) => {
                        match ingest_asset(
                            writer,
                            &asset_path,
                            &mime,
                            &alt,
                            &img_bytes,
                            options.media_tier,
                        ) {
                            Ok(true) => {
                                *blobs_stored += 1;
                                chapter_known_assets.insert(asset_path);
                            }
                            Ok(false) => {
                                *blobs_dropped += 1;
                            }
                            Err(err) => {
                                warn!(
                                    asset = %asset_path,
                                    error = %err,
                                    "failed to ingest EPUB chapter image"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            entry = %zip_img_path,
                            error = %err,
                            "missing EPUB chapter image referenced by spine HTML"
                        );
                    }
                }
            }
        }

        let chapter_base_dir = if chapter_zip_dir.is_empty() {
            book_slug.clone()
        } else {
            format!("{book_slug}/{chapter_zip_dir}")
        };
        let rewritten_html = rewrite_relative_asset_urls(
            &raw_html,
            &meta.pack_id,
            &chapter_base_dir,
            &chapter_known_assets,
        );

        let chapter_num = chapter_docs.len() + 1;
        let chapter_title = extract_html_heading_or_title(&rewritten_html)
            .unwrap_or_else(|| format!("Chapter {chapter_num}"));
        let chapter_slug = unique_slug(
            &format!("{book_slug}-{}", slugify(&chapter_title)),
            seen_slugs,
        );

        let mut chapter_doc = make_html_document_with_media_tier(
            chapter_slug.clone(),
            Some(book_slug.clone()),
            DocType::Chapter,
            chapter_title.clone(),
            None,
            author.clone(),
            opf.published_year,
            language.clone(),
            &rewritten_html,
            &[],
            &options.default_taxonomy,
            None,
            options.media_tier,
        );
        chapter_doc.taxonomy = book_taxonomy.clone();

        toc_entries.push(TocEntry {
            level: 1,
            id: chapter_slug,
            title: chapter_title,
        });
        chapter_docs.push(chapter_doc);
    }

    let raw_book_html = build_book_index_html(
        &meta.pack_id,
        &title,
        author.as_deref(),
        cover_asset_path.as_deref(),
        &toc_entries,
    );
    let mut cover_known_assets = HashSet::new();
    if let Some(ref cover) = cover_asset_path {
        cover_known_assets.insert(cover.clone());
    }
    let book_html =
        rewrite_relative_asset_urls(&raw_book_html, &meta.pack_id, "", &cover_known_assets);
    let mut book_doc = make_html_document_with_media_tier(
        book_slug,
        None,
        DocType::Book,
        title,
        None,
        author,
        opf.published_year,
        language,
        &book_html,
        &[],
        &options.default_taxonomy,
        None,
        options.media_tier,
    );
    book_doc.taxonomy = book_taxonomy;
    // Book index pages list child chapters via the reader's Chapters sidebar (/read/{pack}/{slug}),
    // not in-page `#` anchors.
    book_doc.toc_json = None;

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
    let mime = if cover_item.media_type.trim().is_empty() {
        infer_image_mime(&cover_item.href).unwrap_or("application/octet-stream")
    } else {
        cover_item.media_type.trim()
    };
    let is_svg = mime.eq_ignore_ascii_case("image/svg+xml") || ext.eq_ignore_ascii_case("svg");
    // Explicit book covers are preserved in Standard/Full (EssentialPhoto) and SVG covers
    // are always treated as Diagrams (kept in Diagrams/Standard/Full).
    let cover_class = if is_svg {
        MediaClass::Diagram
    } else {
        MediaClass::EssentialPhoto
    };

    let asset_path = format!("{book_slug}/cover.{ext}");
    match ingest_asset_with_class(
        writer,
        &asset_path,
        mime,
        &bytes,
        cover_class,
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

    let subjects = extract_html_meta_content(&raw_html, &["keywords", "dc.subject"]);
    let locc = extract_html_meta_content(&raw_html, &["gutenberg.locc"]);
    let bookshelves = extract_html_meta_content(&raw_html, &["gutenberg.bookshelves"]);

    let book_slug = unique_slug(&slugify(&title), seen_slugs);
    let mut doc = make_html_document_with_media_tier(
        book_slug,
        None,
        DocType::Book,
        title.clone(),
        None,
        author,
        published_year,
        language,
        &raw_html,
        &[],
        &options.default_taxonomy,
        None,
        options.media_tier,
    );
    // Replace noisy body-text classification with deterministic Pillar 8 (`culture`)
    // subtopics derived from Project Gutenberg catalog metadata (LoCC, Subjects, Bookshelves)
    // and title, keeping Gutenberg strictly inside Pillar 8.
    doc.taxonomy = classify_gutenberg_culture_taxonomy(
        &title,
        locc.as_deref(),
        subjects.as_deref(),
        bookshelves.as_deref(),
        &options.default_taxonomy,
    );

    writer.add_document(doc);
    *docs_emitted += 1;
    Ok(())
}

/// Maps Project Gutenberg catalog metadata (`LoCC`, `Subjects`, `Bookshelves`) and `title`
/// to Pillar 8 (`culture`) subtopics without leaking into unrelated survival/technical pillars.
fn classify_gutenberg_culture_taxonomy(
    title: &str,
    locc: Option<&str>,
    subjects: Option<&str>,
    bookshelves: Option<&str>,
    default_taxonomy: &[String],
) -> Vec<String> {
    let mut taxa = Vec::new();
    let mut push = |slug: &str| {
        if !taxa.iter().any(|t: &String| t == slug) {
            taxa.push(slug.to_string());
        }
    };

    // Preserve any explicit non-subtopic or explicit Pillar 8 defaults.
    for t in default_taxonomy {
        if t == "culture" || t.starts_with("culture/") {
            push(t);
        }
    }
    push("culture");

    let mut subtopics: Vec<&'static str> = Vec::new();
    let mut push_sub = |slug: &'static str| {
        if !subtopics.contains(&slug) {
            subtopics.push(slug);
        }
    };

    let subj_lower = subjects.unwrap_or("").to_ascii_lowercase();
    let shelf_lower = bookshelves.unwrap_or("").to_ascii_lowercase();
    let title_lower = title.to_ascii_lowercase();
    let meta_combined = format!("{subj_lower} {shelf_lower} {title_lower}");

    if let Some(locc_raw) = locc {
        for raw_code in locc_raw.split(';') {
            let code = raw_code.trim().to_ascii_uppercase();
            if code.is_empty() {
                continue;
            }
            let prefix2: String = code.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
            match prefix2.as_str() {
                "D" | "DA" | "DB" | "DC" | "DD" | "DE" | "DF" | "DG" | "DH" | "DJ" | "DK"
                | "DL" | "DP" | "DQ" | "DR" | "DS" | "DT" | "DU" | "DX" | "E" | "F" | "C"
                | "CB" | "CC" | "CD" | "CE" | "CJ" | "CN" | "CR" | "CS" | "CT" => {
                    push_sub("culture/history");
                }
                "K" | "KA" | "KB" | "KD" | "KE" | "KF" | "KG" | "KH" | "KJ" | "KK" | "KL"
                | "KM" | "KN" | "KP" | "KQ" | "KR" | "KS" | "KT" | "KU" | "KV" | "KW" | "KZ"
                | "J" | "JA" | "JC" | "JF" | "JJ" | "JK" | "JL" | "JN" | "JQ" | "JS" | "JV"
                | "JX" | "JZ" => {
                    push_sub("culture/law");
                }
                "B" | "BC" | "BD" | "BF" | "BH" | "BJ" | "BL" | "BM" | "BP" | "BQ" | "BR"
                | "BS" | "BT" | "BV" | "BX" => {
                    push_sub("culture/philosophy");
                }
                "M" | "ML" | "MT" => {
                    push_sub("culture/music");
                }
                "P" | "PA" | "PB" | "PC" | "PD" | "PE" | "PF" | "PG" | "PH" | "PJ" | "PK"
                | "PL" | "PM" => {
                    if meta_combined.contains("dictionar")
                        || meta_combined.contains("grammar")
                        || meta_combined.contains("linguist")
                        || meta_combined.contains("vocabulary")
                        || meta_combined.contains("lexicon")
                        || meta_combined.contains("glossary")
                        || meta_combined.contains("etymology")
                        || meta_combined.contains("phonetic")
                        || meta_combined.contains("language")
                    {
                        push_sub("culture/languages");
                    } else {
                        push_sub("culture/literature");
                    }
                }
                "PN" | "PQ" | "PR" | "PS" | "PT" | "PZ" => {
                    push_sub("culture/literature");
                }
                _ => {}
            }
        }
    }

    // Refine/supplement from explicit catalog Subjects & Bookshelves.
    let meta_only = format!("{subj_lower} {shelf_lower}");
    if meta_only.contains("history") || meta_only.contains("historical") {
        push_sub("culture/history");
    }
    if meta_only.contains("law & criminology")
        || meta_only.contains("united states law")
        || meta_only.contains("constitution")
        || meta_only.contains("statute")
        || meta_only.contains("jurisprudence")
    {
        push_sub("culture/law");
    }
    if meta_only.contains("philosophy") || meta_only.contains("ethics") {
        push_sub("culture/philosophy");
    }
    if meta_only.contains("music") || meta_only.contains("opera") || meta_only.contains("symphon") {
        push_sub("culture/music");
    }
    if meta_only.contains("dictionar")
        || meta_only.contains("grammar")
        || meta_only.contains("linguist")
        || meta_only.contains("language")
    {
        push_sub("culture/languages");
    }
    if meta_only.contains("fiction")
        || meta_only.contains("novel")
        || meta_only.contains("poetry")
        || meta_only.contains("drama")
        || meta_only.contains("literature")
    {
        push_sub("culture/literature");
    }

    drop(push_sub);
    if subtopics.is_empty() {
        subtopics.push("culture/literature");
    }
    for sub in subtopics.into_iter().take(3) {
        push(sub);
    }
    taxa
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

fn infer_image_mime(href: &str) -> Option<&'static str> {
    let path_only = href.split(['?', '#']).next().unwrap_or(href);
    let (_, ext) = path_only.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

fn resolve_zip_path(base_dir: &str, href: &str) -> String {
    let without_frag = href.split(['?', '#']).next().unwrap_or(href);
    let decoded = percent_decode(without_frag);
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

/// Strictly resolves a relative image `src` against `base_dir` inside the EPUB ZIP,
/// rejecting absolute/external/data/fragment URLs and `..` traversal past the archive root.
fn resolve_zip_path_checked(base_dir: &str, raw_src: &str) -> Option<String> {
    let trimmed = raw_src.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('#')
        || trimmed.starts_with('?')
    {
        return None;
    }
    let before_delim = trimmed.split(['/', '?', '#']).next().unwrap_or("");
    if before_delim.contains(':') {
        return None;
    }

    let without_frag = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let decoded = percent_decode(without_frag);
    let mut parts: Vec<&str> = Vec::new();

    if !base_dir.is_empty() {
        for seg in base_dir.split(['/', '\\']) {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                s => parts.push(s),
            }
        }
    }

    for seg in decoded.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn percent_decode(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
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

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_chapter_img_refs(html: &str) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find("<img") {
        let start = pos + rel;
        let next = lower.as_bytes().get(start + 4).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')) {
            pos = start + 4;
            continue;
        }
        let Some(gt) = find_tag_end(html, start) else {
            break;
        };
        let tag = &html[start..=gt];
        if let Some(src) = extract_html_tag_attr(tag, "src") {
            let alt = extract_html_tag_attr(tag, "alt").unwrap_or_default();
            refs.push((src, alt));
        }
        pos = gt + 1;
    }

    refs
}

fn read_zip_entry_bytes(archive: &mut ZipArchive<File>, path: &str) -> Result<Vec<u8>> {
    let normalized = path.trim_start_matches("./");
    if let Ok(entry) = archive.by_name(normalized) {
        return read_zip_entry_bounded(entry, path);
    }

    let matched_name = archive
        .file_names()
        .find(|name| name.eq_ignore_ascii_case(normalized))
        .map(str::to_string);

    if let Some(name) = matched_name {
        let entry = archive
            .by_name(&name)
            .map_err(|err| PergamonError::NotFound(format!("{path}: {err}")))?;
        return read_zip_entry_bounded(entry, path);
    }

    Err(PergamonError::NotFound(format!(
        "missing zip entry '{path}'"
    )))
}

fn read_zip_entry_bounded<R: Read>(entry: R, path: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let limit = (MAX_BLOB_RAW_BYTES as u64).saturating_add(1);
    entry.take(limit).read_to_end(&mut buf)?;
    if buf.len() > MAX_BLOB_RAW_BYTES {
        return Err(PergamonError::InvalidPack(format!(
            "EPUB zip entry '{path}' exceeds maximum allowed size of {MAX_BLOB_RAW_BYTES} bytes"
        )));
    }
    Ok(buf)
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
        let Some(gt) = find_tag_end(html, start) else {
            break;
        };
        let tag = &html[start..=gt];
        if let Some(name) = extract_html_tag_attr(tag, "name")
            && names.iter().any(|target| name.eq_ignore_ascii_case(target))
            && let Some(content) = extract_html_tag_attr(tag, "content")
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        pos = gt + 1;
    }
    None
}

fn build_book_index_html(
    pack_id: &str,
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
                "<li><a href=\"/read/{}/{}\">{}</a></li>",
                escape_html(pack_id),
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

    use crate::builder::inject_heading_ids_and_extract_toc;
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
        // EPUB book index pages omit toc_json (chapters are linked via /read/{pack}/{slug}).
        assert!(
            book.toc_json.is_none(),
            "book index toc_json should be None, got {:?}",
            book.toc_json
        );
        let book_body = String::from_utf8(reader.read_document_body(&book).expect("book body"))
            .expect("utf8 book");
        assert!(
            book_body.contains("src=\"/asset/gutenberg-test/voyage-to-the-lighthouse/cover.svg\""),
            "{book_body}"
        );
        assert!(
            book_body.contains(
                "href=\"/read/gutenberg-test/voyage-to-the-lighthouse-the-harbor-at-dawn\""
            ),
            "{book_body}"
        );
        assert!(
            book_body.contains(
                "href=\"/read/gutenberg-test/voyage-to-the-lighthouse-the-reef-crossing\""
            ),
            "{book_body}"
        );

        let ch1 = reader
            .get_document_by_slug("voyage-to-the-lighthouse-the-harbor-at-dawn")
            .expect("chapter 1 doc");
        assert_eq!(ch1.doc_type, DocType::Chapter);
        assert_eq!(ch1.parent_doc_id, Some(book.doc_id));
        let ch1_body = String::from_utf8(reader.read_document_body(&ch1).expect("ch1 body"))
            .expect("utf8 ch1");
        let (expected_ch1_html, expected_ch1_toc) =
            inject_heading_ids_and_extract_toc(&distill_html(ch1_html).html);
        assert_eq!(ch1_body, expected_ch1_html);
        assert_eq!(
            serde_json::from_str::<Vec<TocEntry>>(ch1.toc_json.as_deref().expect("ch1 toc"))
                .expect("parse ch1 toc"),
            expected_ch1_toc
        );

        let ch2 = reader
            .get_document_by_slug("voyage-to-the-lighthouse-the-reef-crossing")
            .expect("chapter 2 doc");
        assert_eq!(ch2.doc_type, DocType::Chapter);
        assert_eq!(ch2.parent_doc_id, Some(book.doc_id));
        let ch2_body = String::from_utf8(reader.read_document_body(&ch2).expect("ch2 body"))
            .expect("utf8 ch2");
        let (expected_ch2_html, _) =
            inject_heading_ids_and_extract_toc(&distill_html(ch2_html).html);
        assert_eq!(ch2_body, expected_ch2_html);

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

    #[test]
    fn preserves_raster_cover_in_standard_tier_and_extracts_chapter_images() {
        let tmp = TempDirGuard::new("raster-cover-and-chapter-img");
        let input_dir = tmp.path.join("books");
        std::fs::create_dir_all(&input_dir).expect("input dir");
        let epub_path = input_dir.join("atlas.epub");
        let output_path = tmp.path.join("atlas.perg");

        let file = File::create(&epub_path).expect("create epub");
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
    <dc:title>Pocket Seamanship</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="cover-img" href="images/cover.jpg" media-type="image/jpeg" properties="cover-image"/>
    <item id="fig1" href="images/knot_diagram.svg" media-type="image/svg+xml"/>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#,
        )
        .expect("write opf");

        let jpeg_bytes = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xff, 0xd9,
        ];
        zip.start_file("OEBPS/images/cover.jpg", opts)
            .expect("cover");
        zip.write_all(&jpeg_bytes).expect("write cover");

        let fig_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" onload="evil()"><script>bad()</script><circle r="8"/></svg>"#;
        zip.start_file("OEBPS/images/knot_diagram.svg", opts)
            .expect("fig1");
        zip.write_all(fig_svg).expect("write fig1");

        let ch1_html = br#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
            <h1>Bowline Knot</h1>
            <p>Tie the knot as shown:</p>
            <img src="../images/knot_diagram.svg" alt="Bowline diagram"/>
        </body></html>"#;
        zip.start_file("OEBPS/text/ch1.xhtml", opts).expect("ch1");
        zip.write_all(ch1_html).expect("write ch1");
        zip.finish().expect("finish epub");

        let options = BuildOptions {
            media_tier: MediaTier::Standard,
            ..BuildOptions::default()
        };
        let stats = build_gutenberg_pack(&input_dir, &output_path, test_meta(), options)
            .expect("build standard tier pack");
        assert_eq!(stats.blobs_stored, 2);
        assert_eq!(stats.blobs_dropped, 0);

        let reader = PackReader::open(&output_path, 4096, 4).expect("open pack");
        let (cover_mime, stored_cover) = reader
            .get_asset_by_path("pocket-seamanship/cover.jpg")
            .expect("raster cover must be preserved in Standard tier");
        assert_eq!(cover_mime, "image/jpeg");
        assert_eq!(stored_cover, jpeg_bytes);

        let (fig_mime, stored_fig) = reader
            .get_asset_by_path("pocket-seamanship/OEBPS/images/knot_diagram.svg")
            .expect("chapter SVG extracted and mapped");
        assert_eq!(fig_mime, "image/svg+xml");
        let fig_str = String::from_utf8(stored_fig).expect("utf8 svg");
        assert!(!fig_str.contains("script"), "{fig_str}");
        assert!(!fig_str.contains("onload"), "{fig_str}");

        let ch1 = reader
            .get_document_by_slug("pocket-seamanship-bowline-knot")
            .expect("chapter doc");
        let ch1_body =
            String::from_utf8(reader.read_document_body(&ch1).expect("ch1 body")).expect("utf8");
        assert!(
            ch1_body.contains(
                "src=\"/asset/gutenberg-test/pocket-seamanship/OEBPS/images/knot_diagram.svg\""
            ),
            "{ch1_body}"
        );

        let book = reader
            .get_document_by_slug("pocket-seamanship")
            .expect("book doc");
        assert!(book.toc_json.is_none());
        let book_body =
            String::from_utf8(reader.read_document_body(&book).expect("book body")).expect("utf8");
        assert!(
            book_body.contains("src=\"/asset/gutenberg-test/pocket-seamanship/cover.jpg\""),
            "{book_body}"
        );
    }

    #[test]
    fn epub_img_extraction_handles_quoted_gt_data_src_entities_cover_isolation_and_zip_cap() {
        let tmp = TempDirGuard::new("epub-hardening");
        let input_dir = tmp.path.join("books");
        std::fs::create_dir_all(&input_dir).expect("input dir");
        let epub_path = input_dir.join("hardened.epub");
        let output_path = tmp.path.join("hardened.perg");

        let file = File::create(&epub_path).expect("create epub");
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
    <dc:title>Signal &amp; Relay</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="cover-img" href="images/cover.jpg" media-type="image/jpeg" properties="cover-image"/>
    <item id="fig" href="images/a&amp;b.svg" media-type="image/svg+xml"/>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#,
        )
        .expect("write opf");

        let jpeg_bytes = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xff, 0xd9,
        ];
        zip.start_file("OEBPS/images/cover.jpg", opts)
            .expect("cover");
        zip.write_all(&jpeg_bytes).expect("write cover");

        zip.start_file("OEBPS/images/a&b.svg", opts).expect("fig");
        zip.write_all(br#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>"#)
            .expect("write fig");

        // Chapter uses quoted `>` in `alt`, decoy `data-src`, entity `&amp;` in `src`,
        // and a broken `../../cover.jpg` that must NOT falsely resolve to `{book_slug}/cover.jpg`.
        zip.start_file("OEBPS/text/ch1.xhtml", opts).expect("ch1");
        zip.write_all(
            br#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
                <h1>Relay Basics</h1>
                <img alt="a > b" data-src="wrong.png" src="../images/a&amp;b.svg"/>
                <img src="../../cover.jpg" alt="broken"/>
            </body></html>"#,
        )
        .expect("write ch1");
        zip.finish().expect("finish epub");

        let options = BuildOptions {
            media_tier: MediaTier::Standard,
            ..BuildOptions::default()
        };
        let stats = build_gutenberg_pack(&input_dir, &output_path, test_meta(), options)
            .expect("build pack");
        assert_eq!(stats.blobs_stored, 2);

        let reader = PackReader::open(&output_path, 4096, 4).expect("open");
        assert!(
            reader
                .get_asset_by_path("signal-relay/OEBPS/images/a&b.svg")
                .is_ok()
        );
        let ch1 = reader
            .get_document_by_slug("signal-relay-relay-basics")
            .expect("ch1");
        let ch1_body =
            String::from_utf8(reader.read_document_body(&ch1).expect("ch1 body")).expect("utf8");
        assert!(
            ch1_body
                .contains(r#"src="/asset/gutenberg-test/signal-relay/OEBPS/images/a&amp;b.svg""#),
            "{ch1_body}"
        );
        assert!(
            !ch1_body.contains("/asset/gutenberg-test/signal-relay/cover.jpg"),
            "broken chapter cover link must not falsely rewrite to book cover: {ch1_body}"
        );

        // Deflate-bomb cap: an entry expanding past MAX_BLOB_RAW_BYTES (32 MiB) must fail closed.
        let bomb_path = tmp.path.join("bomb.epub");
        {
            let f = File::create(&bomb_path).expect("create bomb zip");
            let mut z = zip::ZipWriter::new(f);
            let deflate_opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            z.start_file("huge.bin", deflate_opts).expect("start huge");
            let zeros = vec![0u8; 1024 * 1024];
            for _ in 0..33 {
                z.write_all(&zeros).expect("write zeros");
            }
            z.finish().expect("finish bomb zip");
        }
        let mut bomb_archive =
            ZipArchive::new(File::open(&bomb_path).expect("open bomb")).expect("parse bomb zip");
        let err = read_zip_entry_bytes(&mut bomb_archive, "huge.bin")
            .expect_err("oversized zip entry must be rejected");
        assert!(
            matches!(err, PergamonError::InvalidPack(_)),
            "expected InvalidPack, got {err:?}"
        );
    }

    #[test]
    fn gutenberg_culture_taxonomy_uses_locc_and_never_leaks_pillars() {
        let constitution = classify_gutenberg_culture_taxonomy(
            "The United States Constitution",
            Some("JK; KF"),
            Some("United States. Constitution"),
            Some("United States Law; Category: History - American; Category: Law & Criminology"),
            &["culture".to_string()],
        );
        assert!(constitution.contains(&"culture".to_string()));
        assert!(constitution.contains(&"culture/law".to_string()));
        assert!(constitution.contains(&"culture/history".to_string()));
        assert!(constitution.iter().all(|t| t == "culture" || t.starts_with("culture/")));

        let novel = classify_gutenberg_culture_taxonomy(
            "A Apple Pie",
            Some("PZ"),
            Some("Children's stories"),
            Some("Category: Children & Young Adult Reading"),
            &["culture".to_string()],
        );
        assert_eq!(novel, vec!["culture".to_string(), "culture/literature".to_string()]);
    }
}
