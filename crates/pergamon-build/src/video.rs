//! Curated video + WebVTT transcript packager (`pergamon build video`, PGM-207).
//!
//! Scans an input directory deterministically for `.mp4` and `.webm` files, pairs
//! each video with an optional WebVTT transcript (`<stem>.vtt` or `<stem>.en.vtt`)
//! and optional JSON sidecar (`<stem>.json`), streams each video through BLAKE3
//! into the companion `<pack_without_ext>.media/` directory with content-addressed
//! deduplication, registers every companion file in `integrity_chunks`, and indexes
//! the spoken transcript into FTS5.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use pergamon_core::error::Result;
use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;
use pergamon_core::taxonomy::classify_taxonomy;

use crate::builder::{BuildOptions, BuildStats, slugify, summarize_plain_text, unique_slug};

/// Streaming I/O chunk size (64 KiB) used when hashing and copying video files.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// A single timed caption cue parsed from a WebVTT transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VttCue {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

/// Optional `<stem>.json` sidecar metadata paired with a video file.
#[derive(Debug, Default, Deserialize)]
struct VideoSidecar {
    title: Option<String>,
    subtitle: Option<String>,
    author: Option<String>,
    summary: Option<String>,
    taxonomy: Option<Vec<String>>,
    published_year: Option<i64>,
    duration_secs: Option<f64>,
    language: Option<String>,
}

/// Structured metadata stored in `DocumentInput.metadata_json` for `DocType::Video`.
#[derive(Serialize)]
struct VideoMetadata<'a> {
    media_hash: &'a str,
    media_filename: &'a str,
    mime_type: &'a str,
    size_bytes: u64,
    duration_secs: f64,
    cues: &'a [VttCue],
}

/// Parses a WebVTT transcript into ordered [`VttCue`] entries.
///
/// Supports standard `WEBVTT` headers (with optional UTF-8 BOM), `NOTE`/`STYLE`/`REGION`
/// blocks, optional cue identifiers, `HH:MM:SS.mmm --> HH:MM:SS.mmm` and
/// `MM:SS.mmm --> MM:SS.mmm` timestamps, trailing cue settings, multi-line cue payloads,
/// inline WebVTT tag stripping (such as `<c>`, `<b>`, `<v Speaker>`, `<00:01:02.000>`),
/// and basic HTML/WebVTT entity decoding.
#[must_use]
pub fn parse_webvtt(input: &str) -> Vec<VttCue> {
    let trimmed_bom = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let normalized = trimmed_bom.replace("\r\n", "\n").replace('\r', "\n");

    let mut cues = Vec::new();
    let mut block: Vec<&str> = Vec::new();

    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            if !block.is_empty() {
                if let Some(cue) = parse_vtt_block(&block) {
                    cues.push(cue);
                }
                block.clear();
            }
        } else {
            block.push(line);
        }
    }

    if !block.is_empty()
        && let Some(cue) = parse_vtt_block(&block)
    {
        cues.push(cue);
    }

    cues
}

fn parse_vtt_block(lines: &[&str]) -> Option<VttCue> {
    let first = lines.first()?.trim();
    if is_ignored_vtt_block(first) {
        return None;
    }

    let (timing_idx, (start_secs, end_secs)) = if let Some(timing) = parse_timing_line(first) {
        (0usize, timing)
    } else if lines.len() >= 2 {
        let timing = parse_timing_line(lines[1].trim())?;
        (1usize, timing)
    } else {
        return None;
    };

    let mut cleaned_lines = Vec::new();
    for &raw_line in &lines[timing_idx + 1..] {
        let stripped = strip_vtt_tags(raw_line);
        let decoded = decode_vtt_entities(&stripped);
        let collapsed = collapse_whitespace(&decoded);
        if !collapsed.is_empty() {
            cleaned_lines.push(collapsed);
        }
    }

    let text = cleaned_lines.join(" ");
    if text.is_empty() {
        return None;
    }

    Some(VttCue {
        start_secs,
        end_secs,
        text,
    })
}

fn is_ignored_vtt_block(first_line: &str) -> bool {
    for keyword in ["WEBVTT", "NOTE", "STYLE", "REGION"] {
        if first_line == keyword
            || first_line
                .strip_prefix(keyword)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    false
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    let start_token = left.trim();
    let end_token = right.split_whitespace().next()?;

    let start_secs = parse_vtt_timestamp(start_token)?;
    let end_secs = parse_vtt_timestamp(end_token)?;
    if !start_secs.is_finite() || !end_secs.is_finite() || start_secs < 0.0 || end_secs < start_secs
    {
        return None;
    }
    Some((start_secs, end_secs))
}

fn parse_vtt_timestamp(token: &str) -> Option<f64> {
    let parts: Vec<&str> = token.split(':').collect();
    let (hours, mins_str, secs_str) = match parts.as_slice() {
        [mm, ss] => (0u64, *mm, *ss),
        [hh, mm, ss] => {
            if hh.is_empty() || !hh.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (hh.parse::<u64>().ok()?, *mm, *ss)
        }
        _ => return None,
    };

    if mins_str.is_empty() || !mins_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mins = mins_str.parse::<u64>().ok()?;
    if mins >= 60 {
        return None;
    }

    let (whole_str, frac_opt) = match secs_str
        .split_once('.')
        .or_else(|| secs_str.split_once(','))
    {
        Some((whole, frac)) => (whole, Some(frac)),
        None => (secs_str, None),
    };

    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole_secs = whole_str.parse::<u64>().ok()?;
    if whole_secs >= 60 {
        return None;
    }

    let frac_secs = match frac_opt {
        Some(frac) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let frac_val = frac.parse::<u64>().ok()? as f64;
            let scale = 10f64.powi(i32::try_from(frac.len()).ok()?);
            frac_val / scale
        }
        None => 0.0,
    };

    Some((hours as f64) * 3600.0 + (mins as f64) * 60.0 + (whole_secs as f64) + frac_secs)
}

fn strip_vtt_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('>') {
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn decode_vtt_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lrm;", "")
        .replace("&rlm;", "")
        .replace("&amp;", "&")
}

/// Scans `input_dir` for `.mp4` and `.webm` videos, packages them with optional `.vtt`
/// transcripts and `.json` sidecars into a `.perg` archive at `output_path`, and copies
/// content-addressed video files into `<output_without_ext>.media/`.
///
/// Each video file is hashed and copied in 64 KiB streaming chunks (never buffered in RAM),
/// deduplicated by BLAKE3 hash and size, and registered in `integrity_chunks` so
/// `verify_pack(output_path)` verifies every companion media file.
///
/// # Errors
///
/// Returns an error if `input_dir` is not a directory, if companion media files cannot be
/// copied, or if the `.perg` pack cannot be created, written, or finalized.
pub fn build_video_pack(
    input_dir: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    if !input_dir.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("not a directory: {}", input_dir.display()),
        )
        .into());
    }

    let default_language = meta.language.clone();
    let media_root = media_root_for(output_path);
    let mut writer = PackWriter::create(output_path, meta, options.solid_block.clone())?;

    let limit = options.max_documents.unwrap_or(usize::MAX);
    let mut docs_added = 0usize;
    let mut seen_slugs = HashSet::new();
    let mut registered_media = HashSet::new();
    let mut blobs_stored = 0usize;
    let mut skipped_files = 0usize;

    for entry in WalkDir::new(input_dir).sort_by_file_name() {
        if docs_added >= limit {
            break;
        }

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
        let Some(ext) = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let Some(mime_type) = video_mime_for_ext(&ext) else {
            continue;
        };

        let (hash, size_bytes) = match stream_blake3_and_size(path) {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "skipping unreadable video");
                skipped_files += 1;
                continue;
            }
        };

        let blake3_hex = hash.to_hex().to_string();
        let media_filename = format!("{blake3_hex}.{ext}");
        let dest_path = media_root.join(&media_filename);

        copy_media_dedup(path, &dest_path, hash, size_bytes)?;
        writer.register_media_file(&media_filename, *hash.as_bytes())?;
        if registered_media.insert(media_filename.clone()) {
            blobs_stored += 1;
        }

        let sidecar = load_sidecar_json(path);
        let language = match sidecar.language.as_deref().map(str::trim) {
            Some(lang) if is_valid_language_tag(lang) => lang.to_owned(),
            Some(invalid) if !invalid.is_empty() => {
                tracing::warn!(
                    path = %path.display(),
                    language = invalid,
                    "ignoring invalid sidecar language tag; falling back to pack default"
                );
                default_language.clone()
            }
            _ => default_language.clone(),
        };

        let cues = load_companion_vtt(path, &language);
        let transcript_html = render_transcript_html(&cues);
        let plain_text = cues
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let word_count = plain_text.split_whitespace().count() as u64;

        let rel = rel_to_slash(path.strip_prefix(input_dir).unwrap_or(path));
        let rel_no_ext = Path::new(&rel).with_extension("");
        let slug = unique_slug(&slugify(&rel_no_ext.to_string_lossy()), &mut seen_slugs);

        let title = sidecar
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| humanize_stem(path));

        let subtitle = sidecar
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let author = sidecar
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let summary = sidecar
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| summarize_plain_text(&plain_text, 240));

        let dir_hints: Vec<&str> = rel
            .rsplit_once('/')
            .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect());
        let taxonomy = build_taxonomy(
            &options.default_taxonomy,
            sidecar.taxonomy.as_deref(),
            &title,
            &dir_hints,
            &plain_text,
        );

        let duration_secs = sidecar
            .duration_secs
            .filter(|d| d.is_finite() && *d >= 0.0)
            .unwrap_or_else(|| cues.iter().map(|c| c.end_secs).fold(0.0_f64, f64::max));

        let video_meta = VideoMetadata {
            media_hash: &blake3_hex,
            media_filename: &media_filename,
            mime_type,
            size_bytes,
            duration_secs,
            cues: &cues,
        };
        let metadata_json = serde_json::to_string(&video_meta).ok();

        writer.add_document(DocumentInput {
            slug,
            parent_slug: None,
            doc_type: DocType::Video,
            title,
            subtitle,
            author,
            published_year: sidecar.published_year,
            language,
            summary,
            content_format: ContentFormat::VideoRef,
            body: transcript_html.into_bytes(),
            plain_text,
            toc_json: None,
            metadata_json,
            word_count,
            taxonomy,
        });
        docs_added += 1;
    }

    let pack_meta = writer.finish()?;
    Ok(BuildStats {
        meta: pack_meta,
        blobs_stored,
        blobs_dropped: 0,
        skipped_files,
    })
}

/// Companion media directory matching `verify_pack`: `<pack_without_ext>.media/`.
fn media_root_for(pack_path: &Path) -> PathBuf {
    let mut root = pack_path.with_extension("").into_os_string();
    root.push(".media");
    PathBuf::from(root)
}

fn video_mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

fn stream_blake3_and_size(path: &Path) -> io::Result<(blake3::Hash, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut total_bytes = 0u64;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_bytes += n as u64;
    }

    Ok((hasher.finalize(), total_bytes))
}

/// Copies `src` to `dst` in 64 KiB streaming chunks unless `dst` already exists with the
/// exact expected size and BLAKE3 digest.
fn copy_media_dedup(
    src: &Path,
    dst: &Path,
    expected_hash: blake3::Hash,
    expected_size: u64,
) -> io::Result<bool> {
    if let Ok(meta) = fs::metadata(dst)
        && meta.is_file()
        && meta.len() == expected_size
        && let Ok((existing_hash, existing_size)) = stream_blake3_and_size(dst)
        && existing_size == expected_size
        && existing_hash == expected_hash
    {
        return Ok(false);
    }

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
    }
    writer.flush()?;
    Ok(true)
}

fn is_valid_language_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn load_companion_vtt(video_path: &Path, language: &str) -> Vec<VttCue> {
    let mut candidates = vec![video_path.with_extension("vtt")];
    let lang = language.trim();
    if is_valid_language_tag(lang) && !lang.eq_ignore_ascii_case("en") {
        candidates.push(video_path.with_extension(format!("{lang}.vtt")));
    }
    candidates.push(video_path.with_extension("en.vtt"));

    for candidate in candidates {
        if !candidate.is_file() {
            continue;
        }
        match fs::read(&candidate) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                return parse_webvtt(&text);
            }
            Err(err) => {
                tracing::warn!(path = %candidate.display(), error = %err, "failed to read companion VTT");
            }
        }
    }

    Vec::new()
}

fn load_sidecar_json(video_path: &Path) -> VideoSidecar {
    let json_path = video_path.with_extension("json");
    if !json_path.is_file() {
        return VideoSidecar::default();
    }
    match fs::read_to_string(&json_path) {
        Ok(raw) => match serde_json::from_str::<VideoSidecar>(&raw) {
            Ok(sidecar) => sidecar,
            Err(err) => {
                tracing::warn!(path = %json_path.display(), error = %err, "ignoring malformed video sidecar JSON");
                VideoSidecar::default()
            }
        },
        Err(err) => {
            tracing::warn!(path = %json_path.display(), error = %err, "failed to read video sidecar JSON");
            VideoSidecar::default()
        }
    }
}

fn render_transcript_html(cues: &[VttCue]) -> String {
    let mut out = String::from("<section class=\"video-transcript\"><ol class=\"vtt-cues\">");
    for cue in cues {
        let label = format_timestamp_label(cue.start_secs);
        let escaped = escape_html(&cue.text);
        let _ = write!(
            out,
            "<li class=\"vtt-cue\" data-start=\"{:.3}\" data-end=\"{:.3}\"><span class=\"vtt-time\">[{label}]</span> <span class=\"vtt-text\">{escaped}</span></li>",
            cue.start_secs, cue.end_secs
        );
    }
    out.push_str("</ol></section>");
    out
}

fn format_timestamp_label(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let rem_secs = total % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{rem_secs:02}")
    } else {
        format!("{mins:02}:{rem_secs:02}")
    }
}

fn build_taxonomy(
    default_taxonomy: &[String],
    sidecar_taxonomy: Option<&[String]>,
    title: &str,
    dir_hints: &[&str],
    plain_text: &str,
) -> Vec<String> {
    let mut taxonomy = Vec::new();
    for taxon in default_taxonomy {
        let trimmed = taxon.trim();
        if !trimmed.is_empty() && !taxonomy.iter().any(|t| t == trimmed) {
            taxonomy.push(trimmed.to_owned());
        }
    }
    if let Some(extra) = sidecar_taxonomy {
        for taxon in extra {
            let trimmed = taxon.trim();
            if !trimmed.is_empty() && !taxonomy.iter().any(|t| t == trimmed) {
                taxonomy.push(trimmed.to_owned());
            }
        }
    }
    for taxon in classify_taxonomy(title, dir_hints, plain_text) {
        if !taxonomy.contains(&taxon) {
            taxonomy.push(taxon);
        }
    }
    taxonomy
}

fn humanize_stem(path: &Path) -> String {
    let raw = path.file_stem().map_or_else(
        || "Untitled".to_owned(),
        |s| s.to_string_lossy().replace(['_', '-'], " "),
    );
    let collapsed = collapse_whitespace(&raw);
    if collapsed.is_empty() {
        "Untitled".to_owned()
    } else {
        collapsed
    }
}

fn rel_to_slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::MediaTier;
    use pergamon_core::pack::verify::verify_pack;

    use super::*;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Minimal valid ISO Base Media File Format (`ftypisom`) MP4 header bytes.
    const SAMPLE_MP4: &[u8] =
        b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2\x00\x00\x00\x08free";

    /// Minimal EBML header bytes representing a synthetic WebM video.
    const SAMPLE_WEBM: &[u8] = b"\x1a\x45\xdf\xa3\x01\x00\x00\x00\x00\x00\x00\x10webm_synthetic";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pergamon-video-{name}-{}-{seq}",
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

    fn sample_meta() -> PackMetaInput {
        PackMetaInput {
            pack_id: "video-field-demos".to_owned(),
            title: "Field Video Demos".to_owned(),
            description: "Curated offline instructional videos with transcripts".to_owned(),
            source_url: "https://example.org/videos".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Full,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        }
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write fixture");
    }

    #[test]
    fn parse_webvtt_handles_hh_mm_ss_mm_ss_settings_multiline_and_inline_tags() {
        let vtt = "\u{FEFF}WEBVTT - Field Demo\r\n\r\n\
            NOTE This comment block must be ignored\r\n\
            00:00:00.000 --> 00:00:01.000\r\n\
            Ignored note text\r\n\r\n\
            STYLE\r\n\
            ::cue { color: white; }\r\n\r\n\
            cue-1\r\n\
            00:00:01.250 --> 00:00:05.500 align:start position:10% line:85%\r\n\
            <b>Boil</b> drinking water\r\n\
            for <00:00:03.000><c.highlight>one full minute</c>.\r\n\r\n\
            01:05.750 --> 01:12.000\r\n\
            <v Instructor>Filter &amp; cool &lt;safely&gt;.</v>\r\n\r\n\
            01:02:03.500 --> 01:02:09.000\r\n\
            Final <i>storage</i> step.\r\n";

        let cues = parse_webvtt(vtt);
        assert_eq!(cues.len(), 3);

        assert_eq!(
            cues[0],
            VttCue {
                start_secs: 1.25,
                end_secs: 5.5,
                text: "Boil drinking water for one full minute.".to_owned(),
            }
        );
        assert_eq!(
            cues[1],
            VttCue {
                start_secs: 65.75,
                end_secs: 72.0,
                text: "Filter & cool <safely>.".to_owned(),
            }
        );
        assert_eq!(
            cues[2],
            VttCue {
                start_secs: 3723.5,
                end_secs: 3729.0,
                text: "Final storage step.".to_owned(),
            }
        );
    }

    #[test]
    fn build_video_pack_verifies_detects_tamper_and_indexes_vtt_in_fts() {
        let tmp = TempDir::new("e2e");
        let input = tmp.path().join("videos");
        let output = tmp.path().join("survival-videos.perg");

        write_file(&input, "medicine/tourniquet_demo.mp4", SAMPLE_MP4);
        write_file(
            &input,
            "medicine/tourniquet_demo.vtt",
            b"WEBVTT\n\n\
              1\n\
              00:00:02.500 --> 00:00:08.000 align:start\n\
              Place the <b>windlass tourniquet</b> high and tight above the wound.\n\n\
              2\n\
              00:01:05.000 --> 00:01:14.250\n\
              Twist until arterial bleeding stops and record the application time.\n",
        );
        write_file(
            &input,
            "medicine/tourniquet_demo.json",
            br#"{
                "title": "Emergency Tourniquet Application",
                "author": "Field Trauma Guild",
                "summary": "Step-by-step windlass tourniquet placement under pressure.",
                "taxonomy": ["medicine/first-aid"],
                "published_year": 2025
            }"#,
        );

        let stats = build_video_pack(&input, &output, sample_meta(), BuildOptions::default())
            .expect("build");
        assert_eq!(stats.meta.document_count, 1);
        assert_eq!(stats.blobs_stored, 1);
        assert_eq!(stats.skipped_files, 0);

        // 1. Companion media file exists at `<pack_without_ext>.media/<blake3>.mp4` and passes verify_pack.
        let expected_hash = blake3::hash(SAMPLE_MP4).to_hex().to_string();
        let expected_filename = format!("{expected_hash}.mp4");
        let media_path = tmp
            .path()
            .join("survival-videos.media")
            .join(&expected_filename);
        assert!(media_path.is_file(), "missing companion media file");

        let report = verify_pack(&output).expect("verify_pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);
        assert!(
            report.media_files_checked >= 1,
            "expected media_files_checked >= 1, got {}",
            report.media_files_checked
        );

        // 2. FTS search on spoken VTT phrase returns the DocType::Video document with cues in metadata_json.
        let reader = PackReader::open(&output, 4096, 4).expect("open PackReader");
        let hits = reader
            .search_fts("\"arterial bleeding\"", 10)
            .expect("search_fts");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_type, DocType::Video);
        assert_eq!(hits[0].title, "Emergency Tourniquet Application");
        assert_eq!(hits[0].author.as_deref(), Some("Field Trauma Guild"));

        let doc = reader
            .get_document_by_slug(&hits[0].slug)
            .expect("get_document_by_slug");
        assert_eq!(doc.doc_type, DocType::Video);
        assert_eq!(doc.content_format, ContentFormat::VideoRef);
        assert_eq!(doc.published_year, Some(2025));
        assert_eq!(
            doc.summary.as_deref(),
            Some("Step-by-step windlass tourniquet placement under pressure.")
        );

        let body_html =
            String::from_utf8(reader.read_document_body(&doc).expect("read body")).expect("utf8");
        assert!(
            body_html.starts_with("<section class=\"video-transcript\"><ol class=\"vtt-cues\">")
        );
        assert!(body_html.contains("data-start=\"2.500\""));
        assert!(body_html.contains("[00:02]"));
        assert!(body_html.contains("data-start=\"65.000\""));
        assert!(body_html.contains("[01:05]"));
        assert!(body_html.contains("windlass tourniquet"));

        let meta_val: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("parse metadata_json");
        assert_eq!(meta_val["media_hash"], expected_hash);
        assert_eq!(meta_val["media_filename"], expected_filename);
        assert_eq!(meta_val["mime_type"], "video/mp4");
        assert_eq!(meta_val["size_bytes"], SAMPLE_MP4.len() as u64);
        assert_eq!(meta_val["duration_secs"], 74.25);
        let parsed_cues: Vec<VttCue> =
            serde_json::from_value(meta_val["cues"].clone()).expect("cues array");
        assert_eq!(parsed_cues.len(), 2);
        assert_eq!(parsed_cues[0].start_secs, 2.5);
        assert_eq!(parsed_cues[1].end_secs, 74.25);

        drop(reader);

        // 3. Flipping a single byte in the companion `.media/*.mp4` must fail verify_pack.
        let mut tampered = fs::read(&media_path).expect("read companion media");
        tampered[4] ^= 0xFF;
        fs::write(&media_path, &tampered).expect("write tampered media");

        let bad_report = verify_pack(&output).expect("verify tampered pack");
        assert!(!bad_report.is_ok(), "tampered video must fail verification");
        assert!(
            bad_report
                .errors
                .iter()
                .any(|e| e.contains("integrity mismatch") && e.contains(&expected_filename)),
            "expected integrity mismatch error, got: {:?}",
            bad_report.errors
        );
    }

    #[test]
    fn supports_webm_en_vtt_deduplication_and_max_documents() {
        let tmp = TempDir::new("dedup_webm");
        let input = tmp.path().join("in");
        let output = tmp.path().join("mix.perg");

        // Two identical MP4s (must deduplicate to 1 file in .media/) + one WebM with `.en.vtt`.
        write_file(&input, "01_solar_still.mp4", SAMPLE_MP4);
        write_file(&input, "02_solar_still_copy.mp4", SAMPLE_MP4);
        write_file(&input, "03_biosand_filter.webm", SAMPLE_WEBM);
        write_file(
            &input,
            "03_biosand_filter.en.vtt",
            b"WEBVTT\n\n00:05.000 --> 00:12.500\nLayer coarse gravel beneath fine filtration sand.\n",
        );

        let stats = build_video_pack(&input, &output, sample_meta(), BuildOptions::default())
            .expect("build");
        assert_eq!(stats.meta.document_count, 3);
        assert_eq!(stats.blobs_stored, 2);

        let report = verify_pack(&output).expect("verify");
        assert!(report.is_ok(), "errors: {:?}", report.errors);
        assert_eq!(report.media_files_checked, 2);

        let reader = PackReader::open(&output, 4096, 4).expect("open");
        let hits = reader.search_fts("gravel", 10).expect("search webm vtt");
        assert_eq!(hits.len(), 1);
        let doc = reader
            .get_document_by_slug(&hits[0].slug)
            .expect("get webm doc");
        let meta_val: serde_json::Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("meta")).expect("json");
        assert_eq!(meta_val["mime_type"], "video/webm");

        // Respect max_documents.
        let capped_out = tmp.path().join("capped.perg");
        let capped_opts = BuildOptions {
            max_documents: Some(1),
            ..BuildOptions::default()
        };
        let capped =
            build_video_pack(&input, &capped_out, sample_meta(), capped_opts).expect("capped");
        assert_eq!(capped.meta.document_count, 1);
        assert!(verify_pack(&capped_out).expect("verify capped").is_ok());
    }

    #[test]
    fn invalid_sidecar_language_falls_back_to_pack_default() {
        let tmp = TempDir::new("bad_lang");
        let input = tmp.path().join("in");
        let output = tmp.path().join("bad-lang.perg");

        write_file(&input, "clip_slash.mp4", SAMPLE_MP4);
        write_file(
            &input,
            "clip_slash.json",
            br#"{"title": "Slash Clip", "language": "en/../../etc"}"#,
        );
        write_file(&input, "clip_dots.mp4", SAMPLE_WEBM);
        write_file(
            &input,
            "clip_dots.json",
            br#"{"title": "Dots Clip", "language": "..evil"}"#,
        );
        write_file(
            &input,
            "clip_dots.en.vtt",
            b"WEBVTT\n\n00:01.000 --> 00:04.000\nFallback English transcript cue.\n",
        );

        let stats = build_video_pack(&input, &output, sample_meta(), BuildOptions::default())
            .expect("build");
        assert_eq!(stats.meta.document_count, 2);
        assert!(verify_pack(&output).expect("verify").is_ok());

        let reader = PackReader::open(&output, 4096, 4).expect("open");
        let slash_doc = reader
            .get_document_by_slug("clip-slash")
            .expect("slash doc");
        assert_eq!(slash_doc.language, "en");

        let dots_doc = reader.get_document_by_slug("clip-dots").expect("dots doc");
        assert_eq!(dots_doc.language, "en");
        let hits = reader.search_fts("Fallback", 10).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "clip-dots");

        // Direct guard check on load_companion_vtt as well.
        assert!(load_companion_vtt(&input.join("clip_slash.mp4"), "../outside").is_empty());
        assert!(!is_valid_language_tag("en/../../etc"));
        assert!(!is_valid_language_tag("..evil"));
        assert!(is_valid_language_tag("pt-BR"));
        assert!(is_valid_language_tag("zh_Hant"));
    }

    #[test]
    fn missing_input_directory_returns_error() {
        let tmp = TempDir::new("missing");
        let res = build_video_pack(
            &tmp.path().join("nonexistent"),
            &tmp.path().join("out.perg"),
            sample_meta(),
            BuildOptions::default(),
        );
        assert!(res.is_err());
    }
}
