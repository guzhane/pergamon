//! Survivor Library & CD3WD OCR + diagram extraction builder (PGM-205).
//!
//! Walks an input directory of antique/field PDFs, CD3WD/Appropedia HTML pages,
//! Markdown manuals, plain text, and companion diagram assets, distilling them
//! into a compact, searchable `.perg` pack of [`DocType::Manual`] documents.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::{DeflateDecoder, ZlibDecoder};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use walkdir::WalkDir;

use pergamon_core::error::Result;
use pergamon_core::pack::types::{DocType, DocumentInput, MediaTier, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{
    BuildOptions, BuildStats, extract_toc_from_html, ingest_asset,
    make_html_document_with_media_tier, slugify, unique_slug,
};
use crate::distill::distill_html_with_data_images;

/// Minimum non-whitespace character count before a PDF is treated as sparse/scanned.
const SPARSE_TEXT_THRESHOLD: usize = 40;

static OCR_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling OCR fallback and diagram extraction for manual packs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualsOptions {
    /// Run `pdftoppm` + `tesseract` OCR when pure-Rust PDF extraction yields sparse text.
    pub enable_ocr: bool,
    /// Tesseract language code(s), e.g. `"eng"` or `"eng+fra"`.
    pub ocr_lang: String,
    /// Extract embedded PDF image XObjects and link companion diagram assets.
    pub extract_diagrams: bool,
}

impl Default for ManualsOptions {
    fn default() -> Self {
        Self {
            enable_ocr: true,
            ocr_lang: "eng".to_owned(),
            extract_diagrams: true,
        }
    }
}

/// Builds a `.perg` manual pack from `input_dir` using [`ManualsOptions::default`].
///
/// # Errors
///
/// Returns an error if `input_dir` is not a directory, or if the pack cannot be created,
/// written, or finalized.
pub fn build_manuals_pack(
    input_dir: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    build_manuals_pack_with_options(
        input_dir,
        output_path,
        meta,
        options,
        ManualsOptions::default(),
    )
}

/// Builds a `.perg` manual pack from `input_dir` with explicit [`ManualsOptions`].
///
/// # Errors
///
/// Returns an error if `input_dir` is not a directory, or if the pack cannot be created,
/// written, or finalized.
pub fn build_manuals_pack_with_options(
    input_dir: &Path,
    output_path: &Path,
    mut meta: PackMetaInput,
    options: BuildOptions,
    manuals_opts: ManualsOptions,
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

    let mut skipped_files = 0usize;
    let (docs, assets) = scan_input_dir(input_dir, &mut skipped_files);

    let mut assets_by_rel: HashMap<String, usize> = HashMap::with_capacity(assets.len());
    let mut assets_by_rel_lower: HashMap<String, usize> = HashMap::with_capacity(assets.len());
    let mut assets_by_dir: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, asset) in assets.iter().enumerate() {
        assets_by_rel.insert(asset.rel.clone(), idx);
        assets_by_rel_lower.insert(asset.rel.to_ascii_lowercase(), idx);
        assets_by_dir
            .entry(asset.dir.clone())
            .or_default()
            .push(idx);
    }

    let mut state = IngestState {
        writer: &mut writer,
        pack_id: &pack_id,
        options: &options,
        manuals_opts: &manuals_opts,
        assets: &assets,
        assets_by_rel: &assets_by_rel,
        assets_by_rel_lower: &assets_by_rel_lower,
        assets_by_dir: &assets_by_dir,
        ingested_assets: HashMap::new(),
        blobs_stored: 0,
        blobs_dropped: 0,
        skipped_files,
    };

    let limit = options.max_documents.unwrap_or(usize::MAX);
    let mut docs_added = 0usize;
    let mut seen_slugs = HashSet::new();

    for doc_file in &docs {
        if docs_added >= limit {
            break;
        }
        match process_document(doc_file, &language, &mut seen_slugs, &mut state)? {
            Some(doc) => {
                state.writer.add_document(doc);
                docs_added += 1;
            }
            None => state.skipped_files += 1,
        }
    }

    let blobs_stored = state.blobs_stored;
    let blobs_dropped = state.blobs_dropped;
    let skipped_files = state.skipped_files;

    let pack_meta = writer.finish()?;
    Ok(BuildStats {
        meta: pack_meta,
        blobs_stored,
        blobs_dropped,
        skipped_files,
    })
}

// ---------------------------------------------------------------------------
// Directory scanning & shared ingestion state
// ---------------------------------------------------------------------------

struct DocFile {
    path: PathBuf,
    rel: String,
    dir: String,
    ext: String,
}

struct AssetFile {
    path: PathBuf,
    rel: String,
    dir: String,
    mime: &'static str,
}

struct IngestState<'a> {
    writer: &'a mut PackWriter,
    pack_id: &'a str,
    options: &'a BuildOptions,
    manuals_opts: &'a ManualsOptions,
    assets: &'a [AssetFile],
    assets_by_rel: &'a HashMap<String, usize>,
    assets_by_rel_lower: &'a HashMap<String, usize>,
    assets_by_dir: &'a HashMap<String, Vec<usize>>,
    ingested_assets: HashMap<String, bool>,
    blobs_stored: usize,
    blobs_dropped: usize,
    skipped_files: usize,
}

impl IngestState<'_> {
    /// Ensures the asset at `asset_idx` has been evaluated and ingested at most once.
    /// Returns `Ok(true)` if the asset is stored in the pack, `Ok(false)` if dropped or unreadable.
    fn ensure_asset_ingested(&mut self, asset_idx: usize, alt: &str) -> Result<bool> {
        let asset = &self.assets[asset_idx];
        if let Some(&kept) = self.ingested_assets.get(&asset.rel) {
            return Ok(kept);
        }

        let bytes = match fs::read(&asset.path) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(
                    path = %asset.path.display(),
                    error = %err,
                    "skipping unreadable diagram asset"
                );
                self.skipped_files += 1;
                self.ingested_assets.insert(asset.rel.clone(), false);
                return Ok(false);
            }
        };

        let kept = ingest_asset(
            self.writer,
            &asset.rel,
            asset.mime,
            alt,
            &bytes,
            self.options.media_tier,
        )?;
        if kept {
            self.blobs_stored += 1;
        } else {
            self.blobs_dropped += 1;
        }
        self.ingested_assets.insert(asset.rel.clone(), kept);
        Ok(kept)
    }

    fn resolve_asset(&self, doc_dir: &str, raw_src: &str) -> Option<usize> {
        let clean = raw_src
            .split(['#', '?'])
            .next()
            .unwrap_or("")
            .trim()
            .replace('\\', "/");
        if clean.is_empty() {
            return None;
        }
        if let Some(normalized) = normalize_rel_path(doc_dir, &clean)
            && let Some(&idx) = self.assets_by_rel.get(&normalized).or_else(|| {
                self.assets_by_rel_lower
                    .get(&normalized.to_ascii_lowercase())
            })
        {
            return Some(idx);
        }
        if clean.contains('%') {
            let decoded = percent_decode(&clean).replace('\\', "/");
            if let Some(normalized) = normalize_rel_path(doc_dir, &decoded) {
                return self
                    .assets_by_rel
                    .get(&normalized)
                    .or_else(|| {
                        self.assets_by_rel_lower
                            .get(&normalized.to_ascii_lowercase())
                    })
                    .copied();
            }
        }
        None
    }
}

fn scan_input_dir(input_dir: &Path, skipped_files: &mut usize) -> (Vec<DocFile>, Vec<AssetFile>) {
    let mut docs = Vec::new();
    let mut assets = Vec::new();

    for entry in WalkDir::new(input_dir).sort_by_file_name() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(error = %err, "skipping unreadable directory entry");
                *skipped_files += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }

        let path = entry.path();
        let rel = rel_to_slash(path.strip_prefix(input_dir).unwrap_or(path));
        let dir = parent_dir_slash(&rel);
        let Some(ext) = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };

        if is_document_ext(&ext) {
            docs.push(DocFile {
                path: path.to_path_buf(),
                rel,
                dir,
                ext,
            });
        } else if let Some(mime) = asset_mime(&ext) {
            assets.push(AssetFile {
                path: path.to_path_buf(),
                rel,
                dir,
                mime,
            });
        }
    }

    docs.sort_by(|a, b| a.rel.cmp(&b.rel));
    assets.sort_by(|a, b| a.rel.cmp(&b.rel));
    (docs, assets)
}

// ---------------------------------------------------------------------------
// Document ingestion
// ---------------------------------------------------------------------------

fn process_document(
    doc_file: &DocFile,
    language: &str,
    seen_slugs: &mut HashSet<String>,
    state: &mut IngestState<'_>,
) -> Result<Option<DocumentInput>> {
    let rel_no_ext = Path::new(&doc_file.rel).with_extension("");
    let slug = unique_slug(&slugify(&rel_no_ext.to_string_lossy()), seen_slugs);
    let hints: Vec<&str> = if doc_file.dir.is_empty() {
        Vec::new()
    } else {
        doc_file.dir.split('/').collect()
    };

    match doc_file.ext.as_str() {
        "pdf" => process_pdf_document(doc_file, slug, &hints, language, state),
        "html" | "htm" => process_html_document(doc_file, slug, &hints, language, state),
        "md" | "markdown" => process_markdown_document(doc_file, slug, &hints, language, state),
        "txt" => process_text_document(doc_file, slug, &hints, language, state),
        _ => Ok(None),
    }
}

fn process_pdf_document(
    doc_file: &DocFile,
    slug: String,
    hints: &[&str],
    language: &str,
    state: &mut IngestState<'_>,
) -> Result<Option<DocumentInput>> {
    let bytes = match fs::read(&doc_file.path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                path = %doc_file.path.display(),
                error = %err,
                "skipping unreadable PDF manual"
            );
            return Ok(None);
        }
    };

    let extracted = extract_pdf_content(&bytes);
    let title = extracted
        .title
        .clone()
        .unwrap_or_else(|| humanize_stem(&doc_file.path));
    let author = extracted.author.clone();

    let mut body_text = extracted.text;
    let mut ocr_used = false;
    let mut ocr_note: Option<&'static str> = None;

    if non_whitespace_len(&body_text) < SPARSE_TEXT_THRESHOLD && state.manuals_opts.enable_ocr {
        match run_pdf_ocr(&doc_file.path, &state.manuals_opts.ocr_lang) {
            OcrOutcome::Text(ocr_text) => {
                body_text = ocr_text;
                ocr_used = true;
            }
            OcrOutcome::Unavailable => {
                tracing::warn!(
                    path = %doc_file.path.display(),
                    "PDF text is sparse and pdftoppm/tesseract are unavailable; falling back to extracted text"
                );
                ocr_note = Some(
                    "Note: Extracted text is sparse and OCR binaries (pdftoppm, tesseract) are unavailable on PATH.",
                );
            }
            OcrOutcome::FailedOrEmpty => {
                tracing::warn!(
                    path = %doc_file.path.display(),
                    "OCR yielded no additional text; falling back to extracted text"
                );
                ocr_note = Some(
                    "Note: Extracted text is sparse; OCR was attempted but yielded no additional text.",
                );
            }
        }
    }

    let mut raw_html = String::new();
    raw_html.push_str("<h1>");
    raw_html.push_str(&escape_html(&title));
    raw_html.push_str("</h1>\n");

    let paragraphs_html = text_to_html(&body_text);
    if !paragraphs_html.is_empty() {
        raw_html.push_str(&paragraphs_html);
    }
    if let Some(note) = ocr_note {
        raw_html.push_str("<p><em>");
        raw_html.push_str(&escape_html(note));
        raw_html.push_str("</em></p>\n");
    }

    let mut diagrams_extracted = 0usize;
    let mut figure_html = String::new();

    if state.manuals_opts.extract_diagrams {
        // 1. Embedded PDF image XObjects.
        for (i, image) in extracted.embedded_images.iter().enumerate() {
            let idx = i + 1;
            let asset_rel = format!("extracted/{slug}/diagram-{idx}.{}", image.ext);
            let alt = format!("{title} diagram {idx}");
            let kept = ingest_asset(
                state.writer,
                &asset_rel,
                image.mime,
                &alt,
                &image.bytes,
                state.options.media_tier,
            )?;
            if kept {
                state.blobs_stored += 1;
                diagrams_extracted += 1;
                append_figure(&mut figure_html, state.pack_id, &asset_rel, &alt);
            } else {
                state.blobs_dropped += 1;
            }
        }

        // 2. Companion diagram/image assets in the same directory as the PDF.
        if let Some(indices) = state.assets_by_dir.get(&doc_file.dir).cloned() {
            for asset_idx in indices {
                let asset_rel = state.assets[asset_idx].rel.clone();
                let alt = humanize_stem(&state.assets[asset_idx].path);
                if state.ensure_asset_ingested(asset_idx, &alt)? {
                    diagrams_extracted += 1;
                    append_figure(&mut figure_html, state.pack_id, &asset_rel, &alt);
                }
            }
        }
    }

    if !figure_html.is_empty() {
        raw_html.push_str("<h2>Diagrams</h2>\n");
        raw_html.push_str(&figure_html);
    }

    let metadata_json = serde_json::json!({
        "source_format": "pdf",
        "ocr_used": ocr_used,
        "diagrams_extracted": diagrams_extracted,
        "source_path": doc_file.rel,
    })
    .to_string();

    Ok(Some(make_html_document_with_media_tier(
        slug,
        None,
        DocType::Manual,
        title,
        None,
        author,
        None,
        language,
        &raw_html,
        hints,
        &state.options.default_taxonomy,
        Some(metadata_json),
        state.options.media_tier,
    )))
}

fn process_html_document(
    doc_file: &DocFile,
    slug: String,
    hints: &[&str],
    language: &str,
    state: &mut IngestState<'_>,
) -> Result<Option<DocumentInput>> {
    let bytes = match fs::read(&doc_file.path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                path = %doc_file.path.display(),
                error = %err,
                "skipping unreadable HTML manual"
            );
            return Ok(None);
        }
    };
    let source = String::from_utf8_lossy(&bytes);
    let title = html_title(&source)
        .or_else(|| html_h1(&source))
        .unwrap_or_else(|| humanize_stem(&doc_file.path));

    // Distill first so site chrome (<nav>, <footer>, <aside>, comments, etc.) is stripped
    // before rewriting <img> references and ingesting companion diagram assets.
    let allow_data_images = state.options.media_tier != MediaTier::Text;
    let pre_distilled = distill_html_with_data_images(&source, allow_data_images);
    let (rewritten_html, diagrams_extracted) =
        rewrite_html_images(&pre_distilled.html, &doc_file.dir, state)?;

    let metadata_json = serde_json::json!({
        "source_format": "html",
        "ocr_used": false,
        "diagrams_extracted": diagrams_extracted,
        "source_path": doc_file.rel,
    })
    .to_string();

    Ok(Some(make_html_document_with_media_tier(
        slug,
        None,
        DocType::Manual,
        title,
        None,
        None,
        None,
        language,
        &rewritten_html,
        hints,
        &state.options.default_taxonomy,
        Some(metadata_json),
        state.options.media_tier,
    )))
}

fn process_markdown_document(
    doc_file: &DocFile,
    slug: String,
    hints: &[&str],
    language: &str,
    state: &mut IngestState<'_>,
) -> Result<Option<DocumentInput>> {
    let bytes = match fs::read(&doc_file.path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                path = %doc_file.path.display(),
                error = %err,
                "skipping unreadable Markdown manual"
            );
            return Ok(None);
        }
    };
    let source = String::from_utf8_lossy(&bytes);
    let (heading, rendered_html) = render_markdown(&source);
    let title = heading.unwrap_or_else(|| humanize_stem(&doc_file.path));

    let allow_data_images = state.options.media_tier != MediaTier::Text;
    let pre_distilled = distill_html_with_data_images(&rendered_html, allow_data_images);
    let (rewritten_html, diagrams_extracted) =
        rewrite_html_images(&pre_distilled.html, &doc_file.dir, state)?;

    let metadata_json = serde_json::json!({
        "source_format": "markdown",
        "ocr_used": false,
        "diagrams_extracted": diagrams_extracted,
        "source_path": doc_file.rel,
    })
    .to_string();

    Ok(Some(make_html_document_with_media_tier(
        slug,
        None,
        DocType::Manual,
        title,
        None,
        None,
        None,
        language,
        &rewritten_html,
        hints,
        &state.options.default_taxonomy,
        Some(metadata_json),
        state.options.media_tier,
    )))
}

fn process_text_document(
    doc_file: &DocFile,
    slug: String,
    hints: &[&str],
    language: &str,
    state: &mut IngestState<'_>,
) -> Result<Option<DocumentInput>> {
    let bytes = match fs::read(&doc_file.path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                path = %doc_file.path.display(),
                error = %err,
                "skipping unreadable text manual"
            );
            return Ok(None);
        }
    };
    let source = String::from_utf8_lossy(&bytes);
    let title = humanize_stem(&doc_file.path);
    let mut raw_html = format!("<h1>{}</h1>\n", escape_html(&title));
    raw_html.push_str(&text_to_html(&source));

    let metadata_json = serde_json::json!({
        "source_format": "text",
        "ocr_used": false,
        "diagrams_extracted": 0usize,
        "source_path": doc_file.rel,
    })
    .to_string();

    Ok(Some(make_html_document_with_media_tier(
        slug,
        None,
        DocType::Manual,
        title,
        None,
        None,
        None,
        language,
        &raw_html,
        hints,
        &state.options.default_taxonomy,
        Some(metadata_json),
        state.options.media_tier,
    )))
}

// ---------------------------------------------------------------------------
// Pure-Rust PDF text & embedded image XObject extraction
// ---------------------------------------------------------------------------

struct EmbeddedImage {
    mime: &'static str,
    ext: &'static str,
    bytes: Vec<u8>,
}

struct PdfExtraction {
    title: Option<String>,
    author: Option<String>,
    text: String,
    embedded_images: Vec<EmbeddedImage>,
}

fn extract_pdf_content(data: &[u8]) -> PdfExtraction {
    let title = extract_pdf_info_field(data, b"/Title");
    let author = extract_pdf_info_field(data, b"/Author");
    let text = extract_pdf_text(data);
    let embedded_images = extract_pdf_image_xobjects(data);
    PdfExtraction {
        title,
        author,
        text,
        embedded_images,
    }
}

/// Extracts a `/Title` or `/Author` string from PDF metadata dictionaries.
fn extract_pdf_info_field(data: &[u8], key: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&data[pos..], key) {
        let after_key = pos + rel + key.len();
        // Ensure the key isn't just a prefix of a longer PDF name (e.g. `/TitleFont`).
        if data
            .get(after_key)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            pos = after_key;
            continue;
        }
        let i = skip_pdf_ws(data, after_key);
        match data.get(i).copied() {
            Some(b'(') => {
                let (decoded, next) = parse_pdf_literal_string(data, i);
                let cleaned = clean_pdf_metadata_text(&decoded);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
                pos = next.max(after_key);
            }
            Some(b'<') if data.get(i + 1) != Some(&b'<') => {
                let (decoded, next) = parse_pdf_hex_string(data, i);
                let cleaned = clean_pdf_metadata_text(&decoded);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
                pos = next.max(after_key);
            }
            _ => {
                pos = after_key;
            }
        }
    }
    None
}

fn clean_pdf_metadata_text(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|&c| !c.is_control() || c == '\t')
        .collect();
    collapse_whitespace(&filtered)
}

/// Maximum decompressed size (4 MiB) accepted from a single `/FlateDecode` PDF stream.
const MAX_PDF_STREAM_DECOMPRESSED_BYTES: u64 = 4 * 1024 * 1024;

/// Pure-Rust PDF text extractor supporting `(text) Tj`, `TJ` arrays, `<hex> Tj` strings,
/// and `/FlateDecode` compressed content streams (zlib with raw-deflate fallback, capped at
/// 4 MiB per stream).
///
/// Only scans `BT`…`ET` blocks and skips image, DCT, JBIG2, CCITT, Crypt, and other
/// non-text binary streams so raster or unreadable bytes never emit mojibake or defeat
/// the OCR fallback.
fn extract_pdf_text(data: &[u8]) -> String {
    let mut out = String::new();
    extract_pdf_streams(data, &mut out);
    normalize_pdf_text(&out)
}

fn extract_bt_et_blocks(slice: &[u8], out: &mut String) {
    let mut local_pos = 0usize;
    while let Some(bt_start) = find_pdf_operator(slice, local_pos, b"BT") {
        let block_start = bt_start + 2;
        let block_end = find_pdf_operator(slice, block_start, b"ET").unwrap_or(slice.len());
        extract_text_from_pdf_slice(&slice[block_start..block_end], out);
        if !out.ends_with("\n\n") && !out.is_empty() {
            out.push_str("\n\n");
        }
        local_pos = (block_end + 2).min(slice.len());
    }
}

/// Scans `data` for PDF `stream`…`endstream` regions, decompressing `/FlateDecode` content
/// streams via `flate2` (capped at 4 MiB each) while skipping image and non-text streams.
fn extract_pdf_streams(data: &[u8], out: &mut String) {
    let mut pos = 0usize;
    let mut scan_pos = 0usize;
    let mut prev_endstream_end = 0usize;

    while let Some(rel) = find_subslice(&data[pos..], b"stream") {
        let stream_kw = pos + rel;
        let before_ok = stream_kw == 0 || is_pdf_delim(data[stream_kw - 1]);
        let after_kw = stream_kw + 6;
        let Some(payload_start) = stream_payload_start(data, after_kw) else {
            pos = after_kw;
            continue;
        };
        if !before_ok {
            pos = after_kw;
            continue;
        }

        // Extract any top-level uncompressed BT..ET blocks outside streams before this stream.
        if scan_pos < stream_kw {
            extract_bt_et_blocks(&data[scan_pos..stream_kw], out);
        }

        let dict_slice = object_dict_before_stream(data, prev_endstream_end, stream_kw);

        // Locate stream end: prefer an exact direct `/Length N` if it lands on `endstream`,
        // otherwise scan forward for `endstream`.
        let (raw_payload, trimmed_payload, endstream_end) = if let Some((exact_end, end_kw_end)) =
            locate_stream_end_by_length(data, payload_start, dict_slice)
        {
            let payload = &data[payload_start..exact_end];
            (payload, payload, end_kw_end)
        } else {
            let Some(end_rel) = find_subslice(&data[payload_start..], b"endstream") else {
                scan_pos = data.len();
                break;
            };
            let raw_end = payload_start + end_rel;
            let raw = &data[payload_start..raw_end];
            let trimmed = strip_one_trailing_eol(raw);
            (raw, trimmed, raw_end + 9)
        };

        if !is_non_text_pdf_stream_dict(dict_slice) {
            match classify_pdf_stream_filter(dict_slice) {
                StreamFilterKind::None => {
                    extract_bt_et_blocks(trimmed_payload, out);
                }
                StreamFilterKind::FlateDecode => {
                    if let Some(decompressed) =
                        decompress_flate_stream(trimmed_payload, raw_payload)
                    {
                        extract_bt_et_blocks(&decompressed, out);
                    }
                }
                StreamFilterKind::Other => {}
            }
        }

        prev_endstream_end = endstream_end;
        pos = endstream_end;
        scan_pos = endstream_end;
    }

    if scan_pos < data.len() {
        extract_bt_et_blocks(&data[scan_pos..], out);
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum StreamFilterKind {
    None,
    FlateDecode,
    Other,
}

fn classify_pdf_stream_filter(dict: &[u8]) -> StreamFilterKind {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&dict[pos..], b"/Filter") {
        let after = pos + rel + 7;
        if dict.get(after).is_none_or(|&b| is_pdf_delim(b)) {
            let val_start = skip_pdf_ws(dict, after);
            if dict.get(val_start) == Some(&b'[') {
                let inner_start = val_start + 1;
                let Some(close_rel) = dict[inner_start..].iter().position(|&b| b == b']') else {
                    return StreamFilterKind::Other;
                };
                let names = parse_pdf_name_list(&dict[inner_start..inner_start + close_rel]);
                if names.len() == 1 && (names[0] == b"FlateDecode" || names[0] == b"Fl") {
                    return StreamFilterKind::FlateDecode;
                }
                return StreamFilterKind::Other;
            }
            if dict.get(val_start) == Some(&b'/') {
                let name_start = val_start + 1;
                let mut name_end = name_start;
                while name_end < dict.len() && !is_pdf_delim(dict[name_end]) {
                    name_end += 1;
                }
                let name = &dict[name_start..name_end];
                if name == b"FlateDecode" || name == b"Fl" {
                    return StreamFilterKind::FlateDecode;
                }
                return StreamFilterKind::Other;
            }
            return StreamFilterKind::Other;
        }
        pos = after;
    }
    StreamFilterKind::None
}

fn parse_pdf_name_list(slice: &[u8]) -> Vec<&[u8]> {
    let mut names = Vec::new();
    let mut i = 0usize;
    while i < slice.len() {
        i = skip_pdf_ws(slice, i);
        if i >= slice.len() {
            break;
        }
        if slice[i] == b'/' {
            let start = i + 1;
            i = start;
            while i < slice.len() && !is_pdf_delim(slice[i]) {
                i += 1;
            }
            names.push(&slice[start..i]);
        } else {
            i += 1;
        }
    }
    names
}

fn is_non_text_pdf_stream_dict(dict: &[u8]) -> bool {
    if is_image_xobject_dict(dict) {
        return true;
    }
    // Skip XRef and ObjStm binary structural streams.
    if has_pdf_key_name_value(dict, b"/Type", b"/XRef")
        || has_pdf_key_name_value(dict, b"/Type", b"/ObjStm")
    {
        return true;
    }
    // Skip known image/encryption filters anywhere in the dictionary.
    for blocked_filter in [
        b"/DCTDecode".as_slice(),
        b"/DCT".as_slice(),
        b"/JBIG2Decode".as_slice(),
        b"/CCITTFaxDecode".as_slice(),
        b"/CCF".as_slice(),
        b"/JPXDecode".as_slice(),
        b"/Crypt".as_slice(),
    ] {
        if has_pdf_name_token(dict, blocked_filter) {
            return true;
        }
    }
    false
}

fn has_pdf_name_token(dict: &[u8], token: &[u8]) -> bool {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&dict[pos..], token) {
        let after = pos + rel + token.len();
        if dict.get(after).is_none_or(|&b| is_pdf_delim(b)) {
            return true;
        }
        pos = after;
    }
    false
}

fn has_pdf_key_name_value(dict: &[u8], key: &[u8], expected_val: &[u8]) -> bool {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&dict[pos..], key) {
        let after = pos + rel + key.len();
        if dict.get(after).is_none_or(|&b| is_pdf_delim(b)) {
            let val_pos = skip_pdf_ws(dict, after);
            if dict[val_pos..].starts_with(expected_val) {
                let after_val = val_pos + expected_val.len();
                if dict.get(after_val).is_none_or(|&b| is_pdf_delim(b)) {
                    return true;
                }
            }
        }
        pos = after;
    }
    false
}

fn locate_stream_end_by_length(
    data: &[u8],
    payload_start: usize,
    dict: &[u8],
) -> Option<(usize, usize)> {
    let length = parse_direct_pdf_length(dict)?;
    let exact_end = payload_start.checked_add(length)?;
    if exact_end > data.len() {
        return None;
    }
    let mut cursor = exact_end;
    while matches!(data.get(cursor), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        cursor += 1;
    }
    if data[cursor..].starts_with(b"endstream") {
        Some((exact_end, cursor + 9))
    } else {
        None
    }
}

fn parse_direct_pdf_length(dict: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&dict[pos..], b"/Length") {
        let after = pos + rel + 7;
        if dict.get(after).is_none_or(|&b| is_pdf_delim(b)) {
            let num_start = skip_pdf_ws(dict, after);
            let mut num_end = num_start;
            while num_end < dict.len() && dict[num_end].is_ascii_digit() {
                num_end += 1;
            }
            if num_end > num_start {
                // Reject indirect reference `/Length 5 0 R` (next token is another number).
                let after_num = skip_pdf_ws(dict, num_end);
                if dict.get(after_num).is_some_and(u8::is_ascii_digit) {
                    return None;
                }
                return std::str::from_utf8(&dict[num_start..num_end])
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok());
            }
        }
        pos = after;
    }
    None
}

fn strip_one_trailing_eol(slice: &[u8]) -> &[u8] {
    if let Some(stripped) = slice.strip_suffix(b"\r\n") {
        stripped
    } else if let Some(stripped) = slice.strip_suffix(b"\n") {
        stripped
    } else if let Some(stripped) = slice.strip_suffix(b"\r") {
        stripped
    } else {
        slice
    }
}

/// Decompresses a `/FlateDecode` stream using zlib with a raw-deflate fallback,
/// strictly capped at [`MAX_PDF_STREAM_DECOMPRESSED_BYTES`] (4 MiB) via `.take`.
fn decompress_flate_stream(trimmed: &[u8], raw: &[u8]) -> Option<Vec<u8>> {
    // Zlib framing ignores trailing bytes after the Adler-32 footer, so try `raw` first
    // in case the Adler-32 footer itself ended in 0x0A or 0x0D.
    if let Some(buf) = try_decompress_capped(ZlibDecoder::new(raw)) {
        return Some(buf);
    }
    if trimmed.len() != raw.len()
        && let Some(buf) = try_decompress_capped(ZlibDecoder::new(trimmed))
    {
        return Some(buf);
    }
    if let Some(buf) = try_decompress_capped(DeflateDecoder::new(trimmed)) {
        return Some(buf);
    }
    if trimmed.len() != raw.len() {
        return try_decompress_capped(DeflateDecoder::new(raw));
    }
    None
}

fn try_decompress_capped<R: Read>(reader: R) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let cap = MAX_PDF_STREAM_DECOMPRESSED_BYTES;
    let mut limited = reader.take(cap + 1);
    match limited.read_to_end(&mut buf) {
        Ok(_) => {
            if buf.len() as u64 > cap {
                buf.truncate(cap as usize);
            }
            (!buf.is_empty()).then_some(buf)
        }
        Err(_) => None,
    }
}

fn extract_text_from_pdf_slice(slice: &[u8], out: &mut String) {
    let mut i = 0usize;
    let mut last_string: Option<String> = None;
    let mut last_array: Option<String> = None;

    while i < slice.len() {
        i = skip_pdf_ws(slice, i);
        if i >= slice.len() {
            break;
        }

        match slice[i] {
            b'%' => {
                while i < slice.len() && slice[i] != b'\n' && slice[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let (s, next) = parse_pdf_literal_string(slice, i);
                last_string = Some(s);
                i = next;
            }
            b'<' => {
                if slice.get(i + 1) == Some(&b'<') {
                    // Dictionary marker `<<`
                    i += 2;
                } else {
                    let (s, next) = parse_pdf_hex_string(slice, i);
                    last_string = Some(s);
                    i = next;
                }
            }
            b'[' => {
                let (s, next) = parse_pdf_tj_array(slice, i);
                last_array = Some(s);
                i = next;
            }
            b'\'' | b'"' => {
                let after_ok = slice.get(i + 1).is_none_or(|&b| is_pdf_delim(b));
                if after_ok && let Some(s) = last_string.take() {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(&s);
                }
                i += 1;
            }
            b'/' => {
                // PDF name token
                i += 1;
                while i < slice.len() && !is_pdf_delim(slice[i]) {
                    i += 1;
                }
            }
            _ => {
                let start = i;
                while i < slice.len() && !is_pdf_delim(slice[i]) {
                    i += 1;
                }
                if i == start {
                    i += 1;
                    continue;
                }
                let token = &slice[start..i];
                match token {
                    b"Tj" => {
                        if let Some(s) = last_string.take() {
                            out.push_str(&s);
                        }
                    }
                    b"TJ" => {
                        if let Some(s) = last_array.take() {
                            out.push_str(&s);
                        }
                    }
                    b"T*" | b"Td" | b"TD" | b"Tm" if !out.is_empty() && !out.ends_with('\n') => {
                        out.push('\n');
                    }
                    _ => {}
                }
            }
        }
    }
}

fn parse_pdf_literal_string(data: &[u8], start: usize) -> (String, usize) {
    let mut bytes = Vec::new();
    let mut i = start + 1; // skip opening '('
    let mut depth = 1usize;

    while i < data.len() && depth > 0 {
        match data[i] {
            b'\\' => {
                i += 1;
                if i >= data.len() {
                    break;
                }
                match data[i] {
                    b'n' => {
                        bytes.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        bytes.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        bytes.push(b'\t');
                        i += 1;
                    }
                    b'b' => {
                        bytes.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        bytes.push(0x0c);
                        i += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        bytes.push(data[i]);
                        i += 1;
                    }
                    b'\r' => {
                        i += 1;
                        if data.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val = u16::from(data[i] - b'0');
                        i += 1;
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = data.get(i) {
                                val = val * 8 + u16::from(d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        bytes.push((val & 0xff) as u8);
                    }
                    other => {
                        bytes.push(other);
                        i += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                bytes.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    bytes.push(b')');
                }
                i += 1;
            }
            other => {
                bytes.push(other);
                i += 1;
            }
        }
    }

    (decode_pdf_bytes(&bytes), i)
}

fn parse_pdf_hex_string(data: &[u8], start: usize) -> (String, usize) {
    let mut hex_digits = Vec::new();
    let mut i = start + 1; // skip opening '<'
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b == b'>' {
            break;
        }
        if let Some(nibble) = hex_val(b) {
            hex_digits.push(nibble);
        }
    }

    let mut raw = Vec::with_capacity(hex_digits.len().div_ceil(2));
    let mut idx = 0usize;
    while idx < hex_digits.len() {
        let hi = hex_digits[idx];
        let lo = hex_digits.get(idx + 1).copied().unwrap_or(0);
        raw.push((hi << 4) | lo);
        idx += 2;
    }

    (decode_pdf_bytes(&raw), i)
}

fn parse_pdf_tj_array(data: &[u8], start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start + 1; // skip '['

    while i < data.len() {
        i = skip_pdf_ws(data, i);
        if i >= data.len() {
            break;
        }
        match data[i] {
            b']' => {
                i += 1;
                break;
            }
            b'(' => {
                let (s, next) = parse_pdf_literal_string(data, i);
                out.push_str(&s);
                i = next;
            }
            b'<' if data.get(i + 1) != Some(&b'<') => {
                let (s, next) = parse_pdf_hex_string(data, i);
                out.push_str(&s);
                i = next;
            }
            b'-' | b'+' | b'0'..=b'9' | b'.' => {
                let num_start = i;
                i += 1;
                while i < data.len()
                    && (data[i].is_ascii_digit() || matches!(data[i], b'.' | b'+' | b'-'))
                {
                    i += 1;
                }
                if let Ok(num_str) = std::str::from_utf8(&data[num_start..i])
                    && let Ok(kern) = num_str.parse::<f64>()
                    && kern <= -120.0
                    && !out.is_empty()
                    && !out.ends_with(' ')
                {
                    out.push(' ');
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    (out, i)
}

fn decode_pdf_bytes(bytes: &[u8]) -> String {
    // Handle UTF-16BE BOM (0xFE 0xFF) commonly used in PDF strings.
    if bytes.len() >= 2 && bytes[0] == 0xfe && bytes[1] == 0xff {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }

    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

fn normalize_pdf_text(raw: &str) -> String {
    let mut paragraphs = Vec::new();
    let mut current = Vec::new();

    for line in raw.lines() {
        let cleaned: String = line
            .chars()
            .filter(|&c| !c.is_control() || c == '\t')
            .collect();
        let trimmed = collapse_whitespace(&cleaned);
        if trimmed.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(trimmed);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs.join("\n\n")
}

/// Scans raw PDF bytes for embedded `/Subtype /Image` XObject streams.
fn extract_pdf_image_xobjects(data: &[u8]) -> Vec<EmbeddedImage> {
    let mut images = Vec::new();
    let mut pos = 0usize;
    let mut prev_endstream_end = 0usize;

    while let Some(rel) = find_subslice(&data[pos..], b"stream") {
        let stream_kw = pos + rel;
        let before_ok = stream_kw == 0 || is_pdf_delim(data[stream_kw - 1]);
        let after_kw = stream_kw + 6;
        let Some(payload_start) = stream_payload_start(data, after_kw) else {
            pos = after_kw;
            continue;
        };

        if !before_ok {
            pos = after_kw;
            continue;
        }

        let Some(end_rel) = find_subslice(&data[payload_start..], b"endstream") else {
            break;
        };
        let mut payload_end = payload_start + end_rel;
        while payload_end > payload_start && matches!(data[payload_end - 1], b'\n' | b'\r') {
            payload_end -= 1;
        }

        let dict_slice = object_dict_before_stream(data, prev_endstream_end, stream_kw);
        let payload = &data[payload_start..payload_end];

        if !payload.is_empty()
            && is_image_xobject_dict(dict_slice)
            && let Some((mime, ext)) = detect_embedded_image_format(payload)
        {
            images.push(EmbeddedImage {
                mime,
                ext,
                bytes: payload.to_vec(),
            });
        }

        let endstream_end = payload_start + end_rel + 9;
        prev_endstream_end = endstream_end;
        pos = endstream_end;
    }

    images
}

/// Skips optional horizontal whitespace after `stream` and consumes `\r\n` or `\n`.
fn stream_payload_start(data: &[u8], mut p: usize) -> Option<usize> {
    while matches!(data.get(p), Some(b' ' | b'\t')) {
        p += 1;
    }
    if data.get(p..p + 2) == Some(b"\r\n") {
        Some(p + 2)
    } else if data.get(p) == Some(&b'\n') {
        Some(p + 1)
    } else {
        None
    }
}

/// Returns the current stream's own balanced `<< ... >>` dictionary immediately preceding
/// `stream_kw`, bounded after `prev_endstream_end` and the last `endstream` or `endobj`.
///
/// Scanning backwards with balanced `>>`/`<<` depth tracking prevents a previous object's
/// `/Filter` from poisoning the next stream while also allowing literal strings containing
/// `"obj"` (e.g. `/Note (see obj 1)`) inside the stream's dictionary without truncating it.
fn object_dict_before_stream(data: &[u8], prev_endstream_end: usize, stream_kw: usize) -> &[u8] {
    let lower = prev_endstream_end.min(stream_kw);
    let window = &data[lower..stream_kw];
    let after_endstream = rfind_subslice(window, b"endstream").map_or(lower, |i| lower + i + 9);
    let tail = &data[after_endstream..stream_kw];
    let lower_bound =
        rfind_subslice(tail, b"endobj").map_or(after_endstream, |i| after_endstream + i + 6);

    // Skip trailing PDF whitespace immediately before `stream_kw`; a stream's dictionary
    // must end with `>>`.
    let mut dict_end = stream_kw;
    while dict_end > lower_bound && is_pdf_ws(data[dict_end - 1]) {
        dict_end -= 1;
    }
    if dict_end < lower_bound + 2 || &data[dict_end - 2..dict_end] != b">>" {
        return &[];
    }

    let mut i = dict_end - 2;
    let mut depth = 1usize;
    while i >= lower_bound + 2 {
        if &data[i - 2..i] == b">>" {
            depth += 1;
            i -= 2;
        } else if &data[i - 2..i] == b"<<" {
            depth -= 1;
            i -= 2;
            if depth == 0 {
                return &data[i..dict_end];
            }
        } else {
            i -= 1;
        }
    }
    &[]
}

fn is_image_xobject_dict(dict: &[u8]) -> bool {
    has_pdf_key_name_value(dict, b"/Subtype", b"/Image")
}

fn detect_embedded_image_format(payload: &[u8]) -> Option<(&'static str, &'static str)> {
    if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("image/png", "png"));
    }
    if payload.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(("image/jpeg", "jpg"));
    }
    if payload.len() >= 12 && &payload[0..4] == b"RIFF" && &payload[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    if payload.starts_with(b"<svg")
        || (payload.starts_with(b"<?xml") && find_subslice(payload, b"<svg").is_some())
    {
        return Some(("image/svg+xml", "svg"));
    }
    None
}

// ---------------------------------------------------------------------------
// Optional OCR fallback (`pdftoppm` + `tesseract`)
// ---------------------------------------------------------------------------

enum OcrOutcome {
    Text(String),
    Unavailable,
    FailedOrEmpty,
}

struct OcrTempDir(PathBuf);

impl OcrTempDir {
    fn create() -> io::Result<Self> {
        for _ in 0..64 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let seq = OCR_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pergamon-manuals-ocr-{}-{nanos}-{seq}",
                std::process::id()
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to create unique OCR temp directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OcrTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_valid_ocr_lang(lang: &str) -> bool {
    !lang.is_empty()
        && lang.split('+').all(|token| {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn run_pdf_ocr(pdf_path: &Path, ocr_lang: &str) -> OcrOutcome {
    if !is_valid_ocr_lang(ocr_lang) {
        tracing::warn!(ocr_lang, "invalid OCR language code; skipping OCR");
        return OcrOutcome::FailedOrEmpty;
    }

    if !binary_on_path("pdftoppm") || !binary_on_path("tesseract") {
        return OcrOutcome::Unavailable;
    }

    let Ok(tmp) = OcrTempDir::create() else {
        return OcrOutcome::FailedOrEmpty;
    };
    let prefix = tmp.path().join("page");
    let safe_pdf_path: Cow<'_, Path> =
        if pdf_path.is_relative() && pdf_path.to_string_lossy().starts_with('-') {
            Cow::Owned(Path::new(".").join(pdf_path))
        } else {
            Cow::Borrowed(pdf_path)
        };

    let render = Command::new("pdftoppm")
        .arg("-png")
        .arg("-r")
        .arg("200")
        .arg("--")
        .arg(safe_pdf_path.as_ref())
        .arg(&prefix)
        .output();

    let Ok(render_out) = render else {
        return OcrOutcome::Unavailable;
    };
    if !render_out.status.success() {
        return OcrOutcome::FailedOrEmpty;
    }

    let mut pages: Vec<PathBuf> = match fs::read_dir(tmp.path()) {
        Ok(entries) => entries
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case("png"))
            })
            .collect(),
        Err(_) => return OcrOutcome::FailedOrEmpty,
    };
    pages.sort();

    if pages.is_empty() {
        return OcrOutcome::FailedOrEmpty;
    }

    let mut combined = String::new();
    for page in pages {
        let output = Command::new("tesseract")
            .arg(&page)
            .arg("stdout")
            .arg("-l")
            .arg(ocr_lang)
            .output();
        let Ok(out) = output else {
            return OcrOutcome::Unavailable;
        };
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n\n");
                }
                combined.push_str(trimmed);
            }
        }
    }

    if non_whitespace_len(&combined) > 0 {
        OcrOutcome::Text(combined)
    } else {
        OcrOutcome::FailedOrEmpty
    }
}

fn binary_on_path(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// HTML image path rewriting & Markdown rendering
// ---------------------------------------------------------------------------

/// Rewrites internal relative `<img src="...">` references to `/asset/{pack_id}/{rel_path}`
/// after ingesting matching companion assets through [`ingest_asset`].
fn rewrite_html_images(
    html: &str,
    doc_dir: &str,
    state: &mut IngestState<'_>,
) -> Result<(String, usize)> {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    let mut diagrams_extracted = 0usize;

    while let Some(rel_idx) = lower[pos..].find("<img") {
        let tag_start = pos + rel_idx;
        let next_byte = lower.as_bytes().get(tag_start + 4).copied();
        if !matches!(next_byte, Some(b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')) {
            out.push_str(&html[pos..tag_start + 4]);
            pos = tag_start + 4;
            continue;
        }

        let Some(tag_end_rel) = find_html_tag_end(&html[tag_start..]) else {
            break;
        };
        let tag_end = tag_start + tag_end_rel + 1;
        out.push_str(&html[pos..tag_start]);

        let tag = &html[tag_start..tag_end];
        let src = extract_html_attr(tag, "src");
        let alt = extract_html_attr(tag, "alt");

        if let Some(raw_src) = src
            && is_relative_asset_url(&raw_src)
            && let Some(asset_idx) = state.resolve_asset(doc_dir, &raw_src)
        {
            let asset_rel = state.assets[asset_idx].rel.clone();
            let effective_alt = alt.as_deref().filter(|a| !a.trim().is_empty()).map_or_else(
                || humanize_stem(&state.assets[asset_idx].path),
                str::to_owned,
            );

            let kept = if state.manuals_opts.extract_diagrams {
                state.ensure_asset_ingested(asset_idx, &effective_alt)?
            } else {
                false
            };

            if kept {
                diagrams_extracted += 1;
                let rewritten_src = format!("/asset/{}/{asset_rel}", state.pack_id);
                out.push_str("<img src=\"");
                out.push_str(&escape_html(&rewritten_src));
                out.push_str("\" alt=\"");
                out.push_str(&escape_html(&effective_alt));
                out.push_str("\">");
            } else {
                out.push_str("<img alt=\"");
                out.push_str(&escape_html(&effective_alt));
                out.push_str("\">");
            }
        } else {
            out.push_str(tag);
        }

        pos = tag_end;
    }

    out.push_str(&html[pos..]);
    Ok((out, diagrams_extracted))
}

fn find_html_tag_end(slice: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, &b) in slice.as_bytes().iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(idx),
                _ => {}
            },
        }
    }
    None
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let lower = tag.to_ascii_lowercase();
    let mut i = 4usize; // skip "<img"

    while i < bytes.len() {
        while i < bytes.len()
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
        {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        let key = &lower[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = None;
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                value = Some(decode_entities(&tag[vstart..i]));
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = Some(decode_entities(&tag[vstart..i]));
            }
        }
        if key == attr_name {
            return value;
        }
    }
    None
}

fn is_relative_asset_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('/') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("mailto:"))
}

fn normalize_rel_path(base_dir: &str, rel_ref: &str) -> Option<String> {
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };

    for seg in rel_ref.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }

    (!parts.is_empty()).then(|| parts.join("/"))
}

fn append_figure(out: &mut String, pack_id: &str, asset_rel: &str, alt: &str) {
    out.push_str("<figure><img src=\"/asset/");
    out.push_str(&escape_html(pack_id));
    out.push('/');
    out.push_str(&escape_html(asset_rel));
    out.push_str("\" alt=\"");
    out.push_str(&escape_html(alt));
    out.push_str("\"></figure>\n");
}

fn render_markdown(source: &str) -> (Option<String>, String) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<Event<'_>> = Parser::new_ext(source, options).collect();
    let heading = markdown_h1(&events);

    let mut html = String::with_capacity(source.len() * 2);
    pulldown_cmark::html::push_html(&mut html, events.into_iter());
    (heading, html)
}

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
    let collapsed = collapse_whitespace(&text);
    (!collapsed.is_empty()).then_some(collapsed)
}

fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let content_start = open + lower[open..].find('>')? + 1;
    let content_end = content_start + lower[content_start..].find("</title")?;
    let title = collapse_whitespace(&decode_entities(&html[content_start..content_end]));
    (!title.is_empty()).then_some(title)
}

fn html_h1(html: &str) -> Option<String> {
    extract_toc_from_html(html)
        .into_iter()
        .find(|entry| entry.level == 1)
        .map(|entry| entry.title)
}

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

// ---------------------------------------------------------------------------
// Small utility helpers
// ---------------------------------------------------------------------------

fn is_document_ext(ext: &str) -> bool {
    matches!(ext, "pdf" | "html" | "htm" | "md" | "markdown" | "txt")
}

fn asset_mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        _ => return None,
    })
}

fn rel_to_slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn parent_dir_slash(rel: &str) -> String {
    rel.rsplit_once('/')
        .map_or_else(String::new, |(dir, _)| dir.to_owned())
}

fn humanize_stem(path: &Path) -> String {
    let stem = path.file_stem().map_or_else(
        || "untitled".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let spaced = stem.replace(['_', '-'], " ");
    let collapsed = collapse_whitespace(&spaced);
    if collapsed.is_empty() {
        "untitled".to_owned()
    } else {
        collapsed
    }
}

fn non_whitespace_len(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn percent_decode(input: &str) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn find_pdf_operator(data: &[u8], from: usize, op: &[u8]) -> Option<usize> {
    let mut pos = from;
    while let Some(rel) = find_subslice(&data[pos..], op) {
        let idx = pos + rel;
        let before_ok = idx == 0 || is_pdf_delim(data[idx - 1]);
        let after = idx + op.len();
        let after_ok = after >= data.len() || is_pdf_delim(data[after]);
        if before_ok && after_ok {
            return Some(idx);
        }
        pos = after;
    }
    None
}

fn skip_pdf_ws(data: &[u8], mut i: usize) -> usize {
    while i < data.len() && is_pdf_ws(data[i]) {
        i += 1;
    }
    i
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_pdf_delim(b: u8) -> bool {
    is_pdf_ws(b)
        || matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::{DocType, MediaTier, PackMetaInput};
    use pergamon_core::pack::verify::verify_pack;

    use crate::builder::TocEntry;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pergamon-manuals-{name}-{}-{nanos}",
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
            pack_id: "manuals-test".to_owned(),
            title: "Field Manuals Test".to_owned(),
            description: "Synthetic Survivor Library & CD3WD test pack".to_owned(),
            source_url: "https://example.org/manuals".to_owned(),
            license: "Public Domain".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write fixture");
    }

    /// Synthetic scanned-style PDF with sparse text (< 40 non-whitespace chars) and metadata.
    fn synthetic_scanned_pdf() -> Vec<u8> {
        b"%PDF-1.4\n\
1 0 obj << /Title (Solar Water Still Manual) /Author (Survivor Library) >> endobj\n\
2 0 obj << /Length 42 >>\n\
stream\n\
BT /F1 12 Tf (Plate 1: Still) Tj ET\n\
endstream\n\
endobj\n\
%%EOF\n"
            .to_vec()
    }

    /// Synthetic PDF exercising literal `(text) Tj`, `TJ` arrays, hex strings, and an embedded JPEG XObject.
    fn synthetic_rich_pdf_with_embedded_image() -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(
            b"%PDF-1.4\n\
1 0 obj << /Title (Emergency Splint & Tourniquet Field Guide) >> endobj\n\
2 0 obj << /Length 160 >>\n\
stream\n\
BT\n\
/F1 12 Tf\n\
(Apply a clean bandage and tourniquet above the wound.) Tj T*\n\
[(Immobilize ) -160 (the ) -150 (fracture ) -160 (with a wooden splint.)] TJ T*\n\
<436865636b2070756c73652061667465722073706c696e74696e672e> Tj\n\
ET\n\
endstream\n\
endobj\n\
3 0 obj << /Type /XObject /Subtype /Image /Width 10 /Height 10 /Filter /DCTDecode /Length 16 >>\n\
stream\n",
        );
        pdf.extend_from_slice(&[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0xff, 0xd9,
        ]);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        pdf
    }

    const SAMPLE_SVG: &[u8] = b"<!-- Created with Inkscape -->\
<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:inkscape=\"http://www.inkscape.org/namespaces/inkscape\">\
<metadata>editor-noise</metadata>\
  <rect width=\"100\" height=\"60\"/>\
  <circle cx=\"50\" cy=\"30\" r=\"15\"/>\
</svg>";

    #[test]
    fn scanned_pdf_with_companion_svg_diagram_builds_verified_manual_pack() {
        let tmp = TempDir::new("scanned-pdf");
        let input = tmp.path().join("in");
        write(&input, "water/solar_still.pdf", &synthetic_scanned_pdf());
        write(&input, "water/still_diagram.svg", SAMPLE_SVG);
        let out = tmp.path().join("manuals.perg");

        let stats = build_manuals_pack(
            &input,
            &out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                default_taxonomy: vec!["water".to_owned()],
                ..BuildOptions::default()
            },
        )
        .expect("build manuals pack");

        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.blobs_dropped, 0);
        assert_eq!(stats.skipped_files, 0);

        let report = verify_pack(&out).expect("verify pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let reader = PackReader::open(&out, 4096, 4).expect("open pack");
        let doc = reader
            .get_document_by_slug("water-solar-still")
            .expect("manual doc present");
        assert_eq!(doc.doc_type, DocType::Manual);
        assert_eq!(doc.title, "Solar Water Still Manual");
        assert_eq!(doc.author.as_deref(), Some("Survivor Library"));

        let body = String::from_utf8(reader.read_document_body(&doc).expect("read body"))
            .expect("utf8 body");
        assert!(
            body.contains(
                r#"<figure><img src="/asset/manuals-test/water/still_diagram.svg" alt="still diagram"></figure>"#
            ),
            "expected companion diagram figure in body: {body}"
        );

        let meta: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("parse metadata_json");
        assert_eq!(meta["source_format"], "pdf");
        assert!(meta["ocr_used"].is_boolean());
        assert_eq!(meta["diagrams_extracted"], 1);

        let hits = reader.search_fts("solar still", 10).expect("fts search");
        assert!(hits.iter().any(|h| h.slug == "water-solar-still"));

        let (mime, svg_bytes) = reader
            .get_asset_by_path("water/still_diagram.svg")
            .expect("svg asset stored");
        assert_eq!(mime, "image/svg+xml");
        let svg_text = String::from_utf8(svg_bytes).expect("utf8 svg");
        assert!(!svg_text.contains("Inkscape"));
        assert!(!svg_text.contains("<metadata>"));
    }

    #[test]
    fn pdf_pure_rust_extraction_handles_tj_arrays_hex_and_embedded_images() {
        let tmp = TempDir::new("rich-pdf");
        let input = tmp.path().join("in");
        write(
            &input,
            "medicine/splint_guide.pdf",
            &synthetic_rich_pdf_with_embedded_image(),
        );
        let out = tmp.path().join("rich.perg");

        let stats = build_manuals_pack_with_options(
            &input,
            &out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                ..BuildOptions::default()
            },
            ManualsOptions {
                enable_ocr: false,
                ..ManualsOptions::default()
            },
        )
        .expect("build rich pdf pack");

        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.blobs_stored, 1);
        assert!(verify_pack(&out).expect("verify").is_ok());

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        let doc = reader
            .get_document_by_slug("medicine-splint-guide")
            .expect("doc");
        assert_eq!(doc.doc_type, DocType::Manual);

        let body = String::from_utf8(reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(body.contains("tourniquet above the wound"), "{body}");
        assert!(
            body.contains("Immobilize the fracture with a wooden splint."),
            "{body}"
        );
        assert!(body.contains("Check pulse after splinting."), "{body}");
        assert!(
            body.contains("/asset/manuals-test/extracted/medicine-splint-guide/diagram-1.jpg"),
            "{body}"
        );

        let meta: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("metadata")).expect("json");
        assert_eq!(meta["source_format"], "pdf");
        assert_eq!(meta["ocr_used"], false);
        assert_eq!(meta["diagrams_extracted"], 1);

        let (mime, img) = reader
            .get_asset_by_path("extracted/medicine-splint-guide/diagram-1.jpg")
            .expect("embedded jpeg stored");
        assert_eq!(mime, "image/jpeg");
        assert!(img.starts_with(&[0xff, 0xd8, 0xff]));
    }

    #[test]
    fn mixed_cd3wd_html_and_markdown_distills_toc_taxonomy_and_compression() {
        let tmp = TempDir::new("cd3wd-mixed");
        let input = tmp.path().join("in");

        let bloat: String = (0..120)
            .map(|i| format!("var cd3wd_nav_item_{i} = 'unused_chrome_{i}';\n"))
            .collect();
        let repeated_guide = "Build a rammed earth shelter wall using compacted clay, sand, and timber framing for thermal insulation and structural stability. ".repeat(15);
        let cd3wd_html = format!(
            "<!DOCTYPE html><html><head><title>Rammed Earth Shelter Construction</title>\
             <style>.nav{{color:red;}}</style><script>{bloat}</script></head>\
             <body><nav><a href=\"/index.html\">CD3WD Home</a></nav>\
             <h1>Rammed Earth Shelter Construction</h1>\
             <h2>Foundation and Formwork</h2>\
             <p>{repeated_guide}</p>\
             <table><thead><tr><th>Layer</th><th>Depth</th></tr></thead>\
             <tbody><tr><td>Gravel</td><td>20 cm</td></tr><tr><td>Clay mix</td><td>15 cm</td></tr></tbody></table>\
             <figure><img src=\"diagrams/wall_schematic.svg\" alt=\"Rammed earth wall schematic\"></figure>\
             <footer>CD3WD Archive Mirror</footer></body></html>"
        );
        write(&input, "shelter/rammed_earth.html", cd3wd_html.as_bytes());
        write(&input, "shelter/diagrams/wall_schematic.svg", SAMPLE_SVG);

        let md_manual = format!(
            "# Composting and Soil Fertility\n\n\
             ## Crop Rotation\n\n\
             {} \n\n\
             | Crop | Season |\n|---|---|\n| Beans | Spring |\n| Wheat | Autumn |\n\n\
             ## Irrigation\n\n\
             Use drip irrigation and mulch to conserve soil moisture.\n",
            "Organic compost restores nitrogen, phosphorus, and soil humus for resilient agriculture and seed propagation. "
                .repeat(12)
        );
        write(&input, "agriculture/composting.md", md_manual.as_bytes());

        let out = tmp.path().join("cd3wd.perg");
        let stats = build_manuals_pack(
            &input,
            &out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                default_taxonomy: vec!["engineering".to_owned()],
                ..BuildOptions::default()
            },
        )
        .expect("build cd3wd pack");

        assert_eq!(stats.meta.document_count, 2);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.skipped_files, 0);
        assert!(
            stats.compression_ratio() > 1.0,
            "expected positive compression ratio, got {}",
            stats.compression_ratio()
        );

        let report = verify_pack(&out).expect("verify");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let reader = PackReader::open(&out, 4096, 4).expect("open");

        let shelter = reader
            .get_document_by_slug("shelter-rammed-earth")
            .expect("shelter doc");
        assert_eq!(shelter.doc_type, DocType::Manual);
        assert_eq!(shelter.title, "Rammed Earth Shelter Construction");
        let shelter_body =
            String::from_utf8(reader.read_document_body(&shelter).expect("body")).expect("utf8");
        assert!(!shelter_body.contains("<script"), "{shelter_body}");
        assert!(!shelter_body.contains("<nav"), "{shelter_body}");
        assert!(shelter_body.contains("<table>"), "{shelter_body}");
        assert!(
            shelter_body.contains("/asset/manuals-test/shelter/diagrams/wall_schematic.svg"),
            "{shelter_body}"
        );
        let shelter_toc: Vec<TocEntry> =
            serde_json::from_str(shelter.toc_json.as_deref().expect("shelter toc"))
                .expect("parse toc");
        assert!(
            shelter_toc
                .iter()
                .any(|e| e.title == "Foundation and Formwork")
        );
        let shelter_meta: serde_json::Value =
            serde_json::from_str(shelter.metadata_json.as_deref().expect("meta")).expect("json");
        assert_eq!(shelter_meta["source_format"], "html");
        assert_eq!(shelter_meta["ocr_used"], false);
        assert_eq!(shelter_meta["diagrams_extracted"], 1);

        let agri = reader
            .get_document_by_slug("agriculture-composting")
            .expect("agri doc");
        assert_eq!(agri.doc_type, DocType::Manual);
        assert_eq!(agri.title, "Composting and Soil Fertility");
        let agri_toc: Vec<TocEntry> =
            serde_json::from_str(agri.toc_json.as_deref().expect("agri toc")).expect("parse toc");
        assert!(agri_toc.iter().any(|e| e.title == "Crop Rotation"));
        assert!(agri_toc.iter().any(|e| e.title == "Irrigation"));
        let agri_meta: serde_json::Value =
            serde_json::from_str(agri.metadata_json.as_deref().expect("meta")).expect("json");
        assert_eq!(agri_meta["source_format"], "markdown");

        // Verify inferred taxonomy + default_taxonomy via PackReader::list_documents_by_taxon.
        let agri_docs = reader
            .list_documents_by_taxon("agriculture", 10, 0)
            .expect("agriculture taxonomy");
        assert!(agri_docs.iter().any(|d| d.slug == "agriculture-composting"));

        let eng_docs = reader
            .list_documents_by_taxon("engineering", 10, 0)
            .expect("default engineering taxonomy");
        assert_eq!(eng_docs.len(), 2);
    }

    #[test]
    fn respects_max_documents_and_media_tier_text_vs_diagrams() {
        let tmp = TempDir::new("tiers-and-cap");
        let input = tmp.path().join("in");
        write(&input, "a/first.pdf", &synthetic_scanned_pdf());
        write(&input, "a/diagram.svg", SAMPLE_SVG);
        write(
            &input,
            "b/second.md",
            b"# Second Manual\n\nSolar panel battery charge controller wiring.\n",
        );

        // 1. MediaTier::Text drops all diagram assets and respects max_documents.
        let text_out = tmp.path().join("text.perg");
        let text_stats = build_manuals_pack(
            &input,
            &text_out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Text,
                max_documents: Some(1),
                ..BuildOptions::default()
            },
        )
        .expect("build text tier");

        assert_eq!(text_stats.meta.document_count, 1);
        assert_eq!(text_stats.meta.media_tier, MediaTier::Text);
        assert_eq!(text_stats.blobs_stored, 0);
        assert_eq!(text_stats.blobs_dropped, 1);
        assert!(verify_pack(&text_out).expect("verify text").is_ok());

        let text_reader = PackReader::open(&text_out, 4096, 4).expect("open text");
        let doc = text_reader
            .get_document_by_slug("a-first")
            .expect("first doc");
        let body =
            String::from_utf8(text_reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(
            !body.contains("/asset/"),
            "text tier must not emit asset img links: {body}"
        );
        let meta: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("meta")).expect("json");
        assert_eq!(meta["diagrams_extracted"], 0);

        // 2. MediaTier::Diagrams stores the diagram asset.
        let diag_out = tmp.path().join("diagrams.perg");
        let diag_stats = build_manuals_pack(
            &input,
            &diag_out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                ..BuildOptions::default()
            },
        )
        .expect("build diagrams tier");

        assert_eq!(diag_stats.meta.document_count, 2);
        assert_eq!(diag_stats.meta.media_tier, MediaTier::Diagrams);
        assert_eq!(diag_stats.blobs_stored, 1);
        assert_eq!(diag_stats.blobs_dropped, 0);
        assert!(verify_pack(&diag_out).expect("verify diagrams").is_ok());
    }

    #[test]
    fn manuals_options_defaults_and_disable_diagram_extraction() {
        let defaults = ManualsOptions::default();
        assert!(defaults.enable_ocr);
        assert_eq!(defaults.ocr_lang, "eng");
        assert!(defaults.extract_diagrams);

        let tmp = TempDir::new("no-diagrams");
        let input = tmp.path().join("in");
        write(
            &input,
            "guide.pdf",
            &synthetic_rich_pdf_with_embedded_image(),
        );
        write(&input, "companion.svg", SAMPLE_SVG);
        let out = tmp.path().join("no-diag.perg");

        let stats = build_manuals_pack_with_options(
            &input,
            &out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                ..BuildOptions::default()
            },
            ManualsOptions {
                enable_ocr: false,
                ocr_lang: "eng".to_owned(),
                extract_diagrams: false,
            },
        )
        .expect("build");

        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.blobs_stored, 0);
        assert_eq!(stats.blobs_dropped, 0);
        assert!(verify_pack(&out).expect("verify").is_ok());
    }

    #[test]
    fn diagrams_tier_with_max_documents_skips_orphan_assets_and_chrome_images() {
        let tmp = TempDir::new("orphan-and-chrome");
        let input = tmp.path().join("in");

        // Directory "a" is processed (1st doc): has a nav chrome image (must be stripped before
        // ingestion) and a percent-encoded diagram path in the article body (must be ingested).
        let html = r#"<!DOCTYPE html><html><head><title>Water Pump Manual</title></head>
            <body>
            <nav><img src="nav_logo.svg" alt="CD3WD Nav Logo"></nav>
            <h1>Water Pump Manual</h1>
            <figure><img src="pump%20diagram.svg" alt="Hand pump schematic"></figure>
            <footer><img src="footer_badge.svg" alt="Footer Badge"></footer>
            </body></html>"#;
        write(&input, "a/pump.html", html.as_bytes());
        write(&input, "a/pump diagram.svg", SAMPLE_SVG);
        write(&input, "a/nav_logo.svg", SAMPLE_SVG);
        write(&input, "a/footer_badge.svg", SAMPLE_SVG);

        // Directory "b" is skipped by max_documents: Some(1); its diagram must NOT be packed.
        write(&input, "b/skipped.pdf", &synthetic_scanned_pdf());
        write(&input, "b/orphan_diagram.svg", SAMPLE_SVG);

        let out = tmp.path().join("no-orphans.perg");
        let stats = build_manuals_pack(
            &input,
            &out,
            pack_meta(),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                max_documents: Some(1),
                ..BuildOptions::default()
            },
        )
        .expect("build");

        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.blobs_dropped, 0);
        assert!(verify_pack(&out).expect("verify").is_ok());

        let reader = PackReader::open(&out, 4096, 4).expect("open");
        let doc = reader.get_document_by_slug("a-pump").expect("doc");
        let body = String::from_utf8(reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(
            body.contains("/asset/manuals-test/a/pump diagram.svg"),
            "percent-decoded diagram should be rewritten: {body}"
        );
        let meta: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("meta")).expect("json");
        assert_eq!(meta["diagrams_extracted"], 1);

        assert!(reader.get_asset_by_path("a/pump diagram.svg").is_ok());
        assert!(reader.get_asset_by_path("a/nav_logo.svg").is_err());
        assert!(reader.get_asset_by_path("a/footer_badge.svg").is_err());
        assert!(reader.get_asset_by_path("b/orphan_diagram.svg").is_err());
    }

    #[test]
    fn pdf_extraction_skips_filtered_binary_streams_and_bounds_image_dicts() {
        // Object 1 has /Subtype /Image with non-JPEG bytes (must NOT be emitted as JPEG).
        // Object 2 is a FlateDecode stream containing fake BT/Tj tokens (must be skipped).
        // Object 3 is a plain uncompressed stream with trailing spaces after `stream` and valid JPEG.
        let mut pdf = Vec::new();
        pdf.extend_from_slice(
            b"%PDF-1.4\n\
1 0 obj << /Title (Clean\x07 Title) >> endobj\n\
2 0 obj << /Type /XObject /Subtype /Image /Filter /DCTDecode /Length 8 >>\n\
stream\nNOTAJPEG\nendstream\nendobj\n\
3 0 obj << /Filter /FlateDecode /Length 40 >>\n\
stream\nBT (compressed mojibake text) Tj ET\nendstream\nendobj\n\
4 0 obj << /Type /XObject /Subtype /Image /Filter /DCTDecode /Length 14 >>\n\
stream  \r\n",
        );
        pdf.extend_from_slice(&[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0xff, 0xd9,
        ]);
        pdf.extend_from_slice(b"\r\nendstream\nendobj\n%%EOF\n");

        let extracted = extract_pdf_content(&pdf);
        assert_eq!(extracted.title.as_deref(), Some("Clean Title"));
        assert!(
            extracted.text.is_empty(),
            "filtered stream should not emit text: {:?}",
            extracted.text
        );
        assert_eq!(extracted.embedded_images.len(), 1);
        assert_eq!(extracted.embedded_images[0].mime, "image/jpeg");
        assert!(
            extracted.embedded_images[0]
                .bytes
                .starts_with(&[0xff, 0xd8, 0xff])
        );
    }

    #[test]
    fn ocr_lang_validation_accepts_valid_and_rejects_flags() {
        assert!(is_valid_ocr_lang("eng"));
        assert!(is_valid_ocr_lang("eng+fra+chi_sim"));
        assert!(!is_valid_ocr_lang(""));
        assert!(!is_valid_ocr_lang("-l"));
        assert!(!is_valid_ocr_lang("eng+"));
        assert!(!is_valid_ocr_lang("eng;rm -rf /"));
    }

    #[test]
    fn pdf_flate_decode_extracts_zlib_and_raw_deflate_and_bounds_dicts() {
        use flate2::Compression;
        use flate2::write::{DeflateEncoder, ZlibEncoder};
        use std::io::Write;

        let mut z_enc = ZlibEncoder::new(Vec::new(), Compression::default());
        z_enc
            .write_all(b"BT /F1 12 Tf (FlateDecode solar distillation guide) Tj ET")
            .expect("zlib write");
        let zlib_stream = z_enc.finish().expect("zlib finish");

        let mut d_enc = DeflateEncoder::new(Vec::new(), Compression::default());
        d_enc
            .write_all(b"BT /F1 12 Tf (Raw deflate rainwater catchment instructions) Tj ET")
            .expect("deflate write");
        let deflate_stream = d_enc.finish().expect("deflate finish");

        // Also include an image stream with /Filter /FlateDecode that MUST be skipped,
        // and an uncompressed stream immediately after a /DCTDecode object missing `endobj`.
        let mut img_z = ZlibEncoder::new(Vec::new(), Compression::default());
        img_z
            .write_all(b"BT (Image pixel fake text) Tj ET")
            .expect("img write");
        let img_flate = img_z.finish().expect("img finish");

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        // Object 1: zlib-compressed content stream with `/Note (see obj 1)` and nested dict
        // inside its dictionary (must NOT truncate `/Filter /FlateDecode`).
        pdf.extend_from_slice(
            format!(
                "1 0 obj << /Filter /FlateDecode /Note (see obj 1) /Extra << /K 1 >> /Length {} >>\nstream\n",
                zlib_stream.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&zlib_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Object 2: raw-deflate content stream with array filter syntax.
        pdf.extend_from_slice(
            format!(
                "2 0 obj << /Filter [/FlateDecode] /Length {} >>\nstream\n",
                deflate_stream.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&deflate_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Object 3: Flate-compressed Image XObject (must be skipped!).
        pdf.extend_from_slice(
            format!(
                "3 0 obj << /Type /XObject /Subtype /Image /Filter /FlateDecode /Length {} >>\nstream\n",
                img_flate.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&img_flate);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Object 4 has /DCTDecode with missing `endobj`; Object 5 has no filter and must NOT be poisoned.
        pdf.extend_from_slice(
            b"4 0 obj << /Filter /DCTDecode >>\n\
5 0 obj << /Length 42 >>\n\
stream\nBT (Unpoisoned plain stream text) Tj ET\nendstream\nendobj\n%%EOF\n",
        );

        let extracted = extract_pdf_content(&pdf);
        assert!(
            extracted
                .text
                .contains("FlateDecode solar distillation guide"),
            "{:?}",
            extracted.text
        );
        assert!(
            extracted
                .text
                .contains("Raw deflate rainwater catchment instructions"),
            "{:?}",
            extracted.text
        );
        assert!(
            extracted.text.contains("Unpoisoned plain stream text"),
            "{:?}",
            extracted.text
        );
        assert!(
            !extracted.text.contains("Image pixel fake text"),
            "{:?}",
            extracted.text
        );

        // Verify 4 MiB decompression cap does not OOM on a >4 MiB compressible payload.
        let mut bomb_enc = ZlibEncoder::new(Vec::new(), Compression::best());
        let chunk = vec![b' '; 64 * 1024];
        for _ in 0..80 {
            // 5 MiB of spaces
            bomb_enc.write_all(&chunk).expect("bomb write");
        }
        let bomb_bytes = bomb_enc.finish().expect("bomb finish");
        let capped = decompress_flate_stream(&bomb_bytes, &bomb_bytes).expect("capped bytes");
        assert_eq!(capped.len() as u64, MAX_PDF_STREAM_DECOMPRESSED_BYTES);
    }
}
