//! PMTiles v3 validation and offline gazetteer pack builder (PGM-208).
//!
//! Validates PMTiles v3 archives without external tile dependencies, copies
//! validated map files alongside the output `.perg` archive as `<stem>.perg-map`,
//! and ingests place records from GeoNames TSV, simple TSV, CSV, and GeoJSON
//! into searchable [`DocType::Place`] documents.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use pergamon_core::error::{PergamonError, Result};
use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;

use crate::builder::{BuildOptions, BuildStats, slugify, summarize_plain_text, unique_slug};

/// Fixed byte length of a PMTiles v3 binary header.
pub const PMTILES_V3_HEADER_LEN: usize = 127;

const PMTILES_MAGIC: &[u8; 7] = b"PMTiles";
const PMTILES_SPEC_VERSION_3: u8 = 3;
const E7_SCALE: f64 = 10_000_000.0;

/// Parsed metadata from a 127-byte PMTiles v3 binary header.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PmtilesHeader {
    pub spec_version: u8,
    pub tile_type: u8,
    pub tile_compression: u8,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
    pub center_zoom: u8,
    pub center_lon: f64,
    pub center_lat: f64,
    pub addressed_tiles_count: u64,
    pub tile_entries_count: u64,
    pub tile_contents_count: u64,
}

/// Parses and validates a 127-byte PMTiles v3 header.
///
/// Validates header length, `"PMTiles"` magic bytes, spec version `3`,
/// `min_zoom <= max_zoom`, and WGS-84 latitude (`-90..=90`) and longitude
/// (`-180..=180`) bounds for both the bounding box and center coordinate.
///
/// # Errors
///
/// Returns [`PergamonError::InvalidPack`] or [`PergamonError::UnsupportedVersion`]
/// if the header is truncated, malformed, uses an unsupported version, or has
/// out-of-range coordinates.
pub fn parse_pmtiles_v3_header(bytes: &[u8]) -> Result<PmtilesHeader> {
    if bytes.len() < PMTILES_V3_HEADER_LEN {
        return Err(PergamonError::InvalidPack(format!(
            "PMTiles header too short: expected at least {PMTILES_V3_HEADER_LEN} bytes, got {}",
            bytes.len()
        )));
    }

    if &bytes[0..7] != PMTILES_MAGIC {
        return Err(PergamonError::InvalidPack(
            "invalid PMTiles magic bytes: expected 'PMTiles'".to_string(),
        ));
    }

    let spec_version = bytes[7];
    if spec_version != PMTILES_SPEC_VERSION_3 {
        return Err(PergamonError::UnsupportedVersion(format!(
            "PMTiles spec version {spec_version} (expected 3)"
        )));
    }

    let addressed_tiles_count = read_u64_le(bytes, 72);
    let tile_entries_count = read_u64_le(bytes, 80);
    let tile_contents_count = read_u64_le(bytes, 88);

    let tile_compression = bytes[98];
    let tile_type = bytes[99];
    let min_zoom = bytes[100];
    let max_zoom = bytes[101];
    if min_zoom > max_zoom {
        return Err(PergamonError::InvalidPack(format!(
            "invalid PMTiles zoom range: min_zoom ({min_zoom}) > max_zoom ({max_zoom})"
        )));
    }

    let min_lon = f64::from(read_i32_le(bytes, 102)) / E7_SCALE;
    let min_lat = f64::from(read_i32_le(bytes, 106)) / E7_SCALE;
    let max_lon = f64::from(read_i32_le(bytes, 110)) / E7_SCALE;
    let max_lat = f64::from(read_i32_le(bytes, 114)) / E7_SCALE;
    let center_zoom = bytes[118];
    let center_lon = f64::from(read_i32_le(bytes, 119)) / E7_SCALE;
    let center_lat = f64::from(read_i32_le(bytes, 123)) / E7_SCALE;

    validate_lon("min_lon", min_lon)?;
    validate_lat("min_lat", min_lat)?;
    validate_lon("max_lon", max_lon)?;
    validate_lat("max_lat", max_lat)?;
    validate_lon("center_lon", center_lon)?;
    validate_lat("center_lat", center_lat)?;

    Ok(PmtilesHeader {
        spec_version,
        tile_type,
        tile_compression,
        min_zoom,
        max_zoom,
        min_lon,
        min_lat,
        max_lon,
        max_lat,
        center_zoom,
        center_lon,
        center_lat,
        addressed_tiles_count,
        tile_entries_count,
        tile_contents_count,
    })
}

/// Constructs a minimal valid 127-byte PMTiles v3 header for tests and fixtures.
///
/// Sets `tile_type = 1` (MVT), `tile_compression = 1` (None), and encodes
/// geographic bounds and center coordinates as little-endian E7 microdegrees.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_minimal_pmtiles_v3_header(
    min_zoom: u8,
    max_zoom: u8,
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
    center_zoom: u8,
    center_lon: f64,
    center_lat: f64,
) -> [u8; 127] {
    let mut buf = [0u8; 127];
    buf[0..7].copy_from_slice(PMTILES_MAGIC);
    buf[7] = PMTILES_SPEC_VERSION_3;
    // Root directory starts immediately after the 127-byte header.
    buf[8..16].copy_from_slice(&(PMTILES_V3_HEADER_LEN as u64).to_le_bytes());
    // Internal compression = None (1), tile compression = None (1), tile type = MVT (1).
    buf[97] = 1;
    buf[98] = 1;
    buf[99] = 1;
    buf[100] = min_zoom;
    buf[101] = max_zoom;
    buf[102..106].copy_from_slice(&encode_e7(min_lon).to_le_bytes());
    buf[106..110].copy_from_slice(&encode_e7(min_lat).to_le_bytes());
    buf[110..114].copy_from_slice(&encode_e7(max_lon).to_le_bytes());
    buf[114..118].copy_from_slice(&encode_e7(max_lat).to_le_bytes());
    buf[118] = center_zoom;
    buf[119..123].copy_from_slice(&encode_e7(center_lon).to_le_bytes());
    buf[123..127].copy_from_slice(&encode_e7(center_lat).to_le_bytes());
    buf
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    let slice: [u8; 8] = bytes[offset..offset + 8]
        .try_into()
        .expect("PMTiles header length already validated");
    u64::from_le_bytes(slice)
}

fn read_i32_le(bytes: &[u8], offset: usize) -> i32 {
    let slice: [u8; 4] = bytes[offset..offset + 4]
        .try_into()
        .expect("PMTiles header length already validated");
    i32::from_le_bytes(slice)
}

fn encode_e7(degrees: f64) -> i32 {
    (degrees * E7_SCALE).round() as i32
}

fn validate_lat(field: &str, value: f64) -> Result<()> {
    if !value.is_finite() || !(-90.0..=90.0).contains(&value) {
        return Err(PergamonError::InvalidPack(format!(
            "PMTiles {field} out of range [-90, 90]: {value}"
        )));
    }
    Ok(())
}

fn validate_lon(field: &str, value: f64) -> Result<()> {
    if !value.is_finite() || !(-180.0..=180.0).contains(&value) {
        return Err(PergamonError::InvalidPack(format!(
            "PMTiles {field} out of range [-180, 180]: {value}"
        )));
    }
    Ok(())
}

/// Parsed gazetteer place record normalized across TSV, CSV, and GeoJSON inputs.
#[derive(Clone, Debug)]
struct PlaceRecord {
    name: String,
    lat: f64,
    lon: f64,
    elevation_m: Option<i64>,
    country: Option<String>,
    feature_class: Option<String>,
    population: Option<u64>,
    wiki_slug: Option<String>,
    summary: Option<String>,
}

/// Serialized `metadata_json` payload attached to each [`DocType::Place`] document.
#[derive(Serialize)]
struct PlaceMetadata<'a> {
    lat: f64,
    lon: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_m: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feature_class: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    population: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    map_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wiki_slug: Option<&'a str>,
}

/// Builds an offline gazetteer `.perg` pack (and optional companion `.perg-map`)
/// from a gazetteer file or directory.
///
/// `input_path` may be either:
/// - a directory containing `.tsv`, `.csv`, and/or `.geojson` gazetteer files and
///   optional `.pmtiles` / `.perg-map` files, or
/// - a single `.tsv`, `.csv`, or `.geojson` gazetteer file.
///
/// When a `.pmtiles` or `.perg-map` file is found, its 127-byte PMTiles v3 header
/// is validated, its BLAKE3 hash is computed in a streaming pass, and the file is
/// copied alongside `output_path` as `<output_stem>.perg-map` (unless already at
/// that path). Each emitted [`DocType::Place`] document records `map_id` in its
/// `metadata_json`.
///
/// # Errors
///
/// Returns an error if `input_path` does not exist, has an unsupported file
/// extension, contains an invalid PMTiles v3 archive, or if writing the `.perg`
/// pack fails.
pub fn build_maps_pack(
    input_path: &Path,
    output_path: &Path,
    mut meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    if !input_path.exists() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("input path does not exist: {}", input_path.display()),
        )
        .into());
    }

    let mut gazetteer_files = Vec::new();
    let mut map_files = Vec::new();
    let mut skipped_files = 0usize;

    if input_path.is_dir() {
        for entry in WalkDir::new(input_path).sort_by_file_name() {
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
            let Some(ext) = lower_extension(path) else {
                continue;
            };
            if is_gazetteer_ext(&ext) {
                gazetteer_files.push(path.to_path_buf());
            } else if is_pmtiles_ext(&ext) {
                map_files.push(path.to_path_buf());
            }
        }
    } else if input_path.is_file() {
        let ext = lower_extension(input_path).unwrap_or_default();
        if is_gazetteer_ext(&ext) {
            gazetteer_files.push(input_path.to_path_buf());
        } else {
            return Err(PergamonError::InvalidPack(format!(
                "unsupported gazetteer file '{}': expected .tsv, .csv, or .geojson",
                input_path.display()
            )));
        }
    } else {
        return Err(PergamonError::InvalidPack(format!(
            "input path is neither a file nor a directory: {}",
            input_path.display()
        )));
    }

    // Validate, stage, and collect BLAKE3 hashes for every companion PMTiles / .perg-map archive.
    let output_stem = output_path
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("map");
    let mut staged_maps: Vec<(String, [u8; 32])> = Vec::with_capacity(map_files.len());
    let mut seen_map_filenames: HashSet<String> = HashSet::new();

    for (idx, src_map) in map_files.iter().enumerate() {
        let (header, hash_bytes) = validate_and_hash_pmtiles(src_map)?;
        let dest_filename = if idx == 0 {
            let name = format!("{output_stem}.perg-map");
            seen_map_filenames.insert(name.clone());
            name
        } else {
            let src_stem = src_map
                .file_stem()
                .and_then(OsStr::to_str)
                .map(slugify)
                .unwrap_or_else(|| format!("map-{}", idx + 1));
            let base = format!("{output_stem}-{src_stem}");
            let mut candidate = format!("{base}.perg-map");
            let mut suffix = 2usize;
            while !seen_map_filenames.insert(candidate.clone()) {
                candidate = format!("{base}-{suffix}.perg-map");
                suffix += 1;
            }
            candidate
        };
        let dest_map_path = output_path.with_file_name(&dest_filename);

        if !paths_refer_to_same_file(src_map, &dest_map_path) {
            if let Some(parent) = dest_map_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src_map, &dest_map_path)?;
        }

        let blake3_hex = blake3::Hash::from_bytes(hash_bytes).to_hex();
        tracing::info!(
            source = %src_map.display(),
            dest = %dest_map_path.display(),
            min_zoom = header.min_zoom,
            max_zoom = header.max_zoom,
            blake3 = %blake3_hex,
            "validated and staged companion PMTiles map"
        );
        staged_maps.push((dest_filename, hash_bytes));
    }
    let map_id = (!staged_maps.is_empty()).then(|| output_stem.to_string());

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    meta.media_tier = options.media_tier;
    let language = meta.language.clone();
    let mut writer = PackWriter::create(output_path, meta, options.solid_block.clone())?;

    for (dest_filename, hash_bytes) in &staged_maps {
        writer.register_map_file(dest_filename, *hash_bytes)?;
    }

    let limit = options.max_documents.unwrap_or(usize::MAX);
    let mut docs_added = 0usize;
    let mut seen_slugs = HashSet::new();

    for file_path in &gazetteer_files {
        if docs_added >= limit {
            break;
        }
        let ext = lower_extension(file_path).unwrap_or_default();
        let file = match File::open(file_path) {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(path = %file_path.display(), error = %err, "skipping unreadable gazetteer file");
                skipped_files += 1;
                continue;
            }
        };
        let reader = BufReader::new(file);

        let mut emit_place = |place: PlaceRecord| -> bool {
            if docs_added >= limit {
                return false;
            }
            let doc = place_to_document(
                &place,
                &language,
                map_id.as_deref(),
                &options.default_taxonomy,
                &mut seen_slugs,
            );
            writer.add_document(doc);
            docs_added += 1;
            docs_added < limit
        };

        match ext.as_str() {
            "tsv" => {
                if let Err(err) = stream_tsv_gazetteer(reader, &mut emit_place) {
                    tracing::warn!(path = %file_path.display(), error = %err, "skipping unreadable TSV gazetteer");
                    skipped_files += 1;
                }
            }
            "csv" => {
                if let Err(err) = stream_csv_gazetteer(reader, &mut emit_place) {
                    tracing::warn!(path = %file_path.display(), error = %err, "skipping unreadable CSV gazetteer");
                    skipped_files += 1;
                }
            }
            "geojson" => match parse_geojson_gazetteer_reader(reader) {
                Ok(places) => {
                    for place in places {
                        if !emit_place(place) {
                            break;
                        }
                    }
                }
                Err(err) => {
                    if input_path.is_file() {
                        return Err(err);
                    }
                    tracing::warn!(path = %file_path.display(), error = %err, "skipping invalid GeoJSON file");
                    skipped_files += 1;
                }
            },
            _ => {}
        }
    }

    let final_meta = writer.finish()?;
    Ok(BuildStats {
        meta: final_meta,
        blobs_stored: 0,
        blobs_dropped: 0,
        skipped_files,
    })
}

fn validate_and_hash_pmtiles(path: &Path) -> Result<(PmtilesHeader, [u8; 32])> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut header_buf = [0u8; PMTILES_V3_HEADER_LEN];
    let mut read_so_far = 0usize;

    while read_so_far < PMTILES_V3_HEADER_LEN {
        let n = reader.read(&mut header_buf[read_so_far..])?;
        if n == 0 {
            break;
        }
        read_so_far += n;
    }

    let header = parse_pmtiles_v3_header(&header_buf[..read_so_far])?;

    let mut hasher = blake3::Hasher::new();
    hasher.update(&header_buf[..read_so_far]);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }

    Ok((header, *hasher.finalize().as_bytes()))
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn lower_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
}

fn is_gazetteer_ext(ext: &str) -> bool {
    matches!(ext, "tsv" | "csv" | "geojson")
}

fn is_pmtiles_ext(ext: &str) -> bool {
    matches!(ext, "pmtiles" | "perg-map")
}

fn is_valid_coords(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_optional_i64(raw: Option<&str>) -> Option<i64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<i64>().ok().or_else(|| {
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
    })
}

fn parse_optional_u64(raw: Option<&str>) -> Option<u64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Streams either standard 19-column GeoNames TSV or simple tab-separated gazetteer rows
/// line-by-line via `BufRead`, never buffering the entire file in memory.
fn stream_tsv_gazetteer<R: BufRead, F: FnMut(PlaceRecord) -> bool>(
    mut reader: R,
    mut on_place: F,
) -> io::Result<()> {
    let mut header_map: Option<HashMap<String, usize>> = None;
    let mut first_data_line = true;
    let mut line_buf = String::new();

    loop {
        line_buf.clear();
        let n = reader.read_line(&mut line_buf)?;
        if n == 0 {
            break;
        }

        let line = line_buf.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let cols: Vec<&str> = line.split('\t').collect();

        if first_data_line {
            first_data_line = false;
            if is_tabular_header(&cols) {
                header_map = Some(build_header_map(&cols));
                continue;
            }
        }

        if let Some(ref map) = header_map {
            if let Some(place) = place_from_mapped_row(&cols, map)
                && !on_place(place)
            {
                break;
            }
            continue;
        }

        // Standard 19-column GeoNames format:
        // 0:geonameid, 1:name, 2:asciiname, 3:alternatenames, 4:lat, 5:lon,
        // 6:feature_class, 7:feature_code, 8:country_code, ..., 14:population,
        // 15:elevation, 16:dem, 17:timezone, 18:modification_date
        if cols.len() >= 15
            && cols[0].trim().parse::<u64>().is_ok()
            && let (Ok(lat), Ok(lon)) =
                (cols[4].trim().parse::<f64>(), cols[5].trim().parse::<f64>())
        {
            let Some(name) = non_empty(cols[1]).or_else(|| non_empty(cols[2])) else {
                continue;
            };
            if !is_valid_coords(lat, lon) {
                tracing::warn!(name = %name, lat, lon, "skipping GeoNames row with invalid coordinates");
                continue;
            }
            let elevation_m = parse_optional_i64(cols.get(15).copied())
                .or_else(|| parse_optional_i64(cols.get(16).copied()));
            let country = cols.get(8).and_then(|s| non_empty(s));
            let feature_class = cols.get(6).and_then(|s| non_empty(s));
            let population = parse_optional_u64(cols.get(14).copied());

            if !on_place(PlaceRecord {
                name,
                lat,
                lon,
                elevation_m,
                country,
                feature_class,
                population,
                wiki_slug: None,
                summary: None,
            }) {
                break;
            }
            continue;
        }

        // Simple TSV format:
        // name \t lat \t lon [\t elevation_m [\t country [\t feature_class [\t wiki_slug]]]]
        if cols.len() >= 3
            && let (Ok(lat), Ok(lon)) =
                (cols[1].trim().parse::<f64>(), cols[2].trim().parse::<f64>())
        {
            let Some(name) = non_empty(cols[0]) else {
                continue;
            };
            if !is_valid_coords(lat, lon) {
                tracing::warn!(name = %name, lat, lon, "skipping TSV row with invalid coordinates");
                continue;
            }
            if !on_place(PlaceRecord {
                name,
                lat,
                lon,
                elevation_m: parse_optional_i64(cols.get(3).copied()),
                country: cols.get(4).and_then(|s| non_empty(s)),
                feature_class: cols.get(5).and_then(|s| non_empty(s)),
                population: None,
                wiki_slug: cols.get(6).and_then(|s| non_empty(s)),
                summary: cols.get(7).and_then(|s| non_empty(s)),
            }) {
                break;
            }
        }
    }

    Ok(())
}

/// Streams a header-driven CSV gazetteer file line-by-line via `BufRead`.
fn stream_csv_gazetteer<R: BufRead, F: FnMut(PlaceRecord) -> bool>(
    mut reader: R,
    mut on_place: F,
) -> io::Result<()> {
    let mut header_map: Option<HashMap<String, usize>> = None;
    let mut line_buf = String::new();

    loop {
        line_buf.clear();
        let n = reader.read_line(&mut line_buf)?;
        if n == 0 {
            break;
        }
        let line = line_buf.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let cols = parse_csv_line(line);
        let col_refs: Vec<&str> = cols.iter().map(String::as_str).collect();

        if header_map.is_none() {
            header_map = Some(build_header_map(&col_refs));
            continue;
        }

        if let Some(ref map) = header_map
            && let Some(place) = place_from_mapped_row(&col_refs, map)
            && !on_place(place)
        {
            break;
        }
    }

    Ok(())
}

fn is_tabular_header(cols: &[&str]) -> bool {
    if cols.len() < 3 {
        return false;
    }
    let first = cols[0]
        .trim_start_matches('\u{feff}')
        .trim()
        .to_ascii_lowercase();
    let second = cols[1].trim().to_ascii_lowercase();
    matches!(first.as_str(), "name" | "title" | "place")
        && matches!(second.as_str(), "lat" | "latitude")
}

fn build_header_map(cols: &[&str]) -> HashMap<String, usize> {
    cols.iter()
        .enumerate()
        .map(|(idx, col)| {
            let key = col
                .trim_start_matches('\u{feff}')
                .trim()
                .to_ascii_lowercase();
            (key, idx)
        })
        .collect()
}

fn place_from_mapped_row(cols: &[&str], map: &HashMap<String, usize>) -> Option<PlaceRecord> {
    let get = |keys: &[&str]| -> Option<&str> {
        for key in keys {
            if let Some(&idx) = map.get(*key)
                && let Some(&val) = cols.get(idx)
            {
                return Some(val);
            }
        }
        None
    };

    let name = non_empty(get(&["name", "title", "place"])?)?;
    let lat = get(&["lat", "latitude"])?.trim().parse::<f64>().ok()?;
    let lon = get(&["lon", "lng", "longitude"])?
        .trim()
        .parse::<f64>()
        .ok()?;

    if !is_valid_coords(lat, lon) {
        tracing::warn!(name = %name, lat, lon, "skipping row with invalid coordinates");
        return None;
    }

    Some(PlaceRecord {
        name,
        lat,
        lon,
        elevation_m: parse_optional_i64(get(&["elevation_m", "elevation", "elev"])),
        country: get(&["country", "country_code"]).and_then(non_empty),
        feature_class: get(&["feature_class", "type", "category"]).and_then(non_empty),
        population: parse_optional_u64(get(&["population", "pop"])),
        wiki_slug: get(&["wiki_slug", "wikipedia"]).and_then(non_empty),
        summary: get(&["summary", "description"]).and_then(non_empty),
    })
}

/// RFC 4180-compatible single-line CSV field splitter.
fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else {
            match ch {
                ',' => {
                    fields.push(std::mem::take(&mut current));
                }
                '"' if current.is_empty() => {
                    in_quotes = true;
                }
                _ => current.push(ch),
            }
        }
    }
    fields.push(current);
    fields
}

/// Parses a GeoJSON `FeatureCollection` of `Point` features from a reader.
fn parse_geojson_gazetteer_reader<R: Read>(reader: R) -> Result<Vec<PlaceRecord>> {
    let root: Value = serde_json::from_reader(reader)
        .map_err(|err| PergamonError::InvalidPack(format!("invalid GeoJSON gazetteer: {err}")))?;

    let kind = root.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "FeatureCollection" {
        return Err(PergamonError::InvalidPack(format!(
            "expected GeoJSON FeatureCollection, got '{kind}'"
        )));
    }

    let features = root
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PergamonError::InvalidPack("GeoJSON FeatureCollection missing 'features' array".into())
        })?;

    let mut places = Vec::new();
    for feature in features {
        let Some(geom) = feature.get("geometry") else {
            continue;
        };
        if geom.get("type").and_then(Value::as_str) != Some("Point") {
            continue;
        }
        let Some(coords) = geom.get("coordinates").and_then(Value::as_array) else {
            continue;
        };
        if coords.len() < 2 {
            continue;
        }
        let Some(lon) = coords[0].as_f64() else {
            continue;
        };
        let Some(lat) = coords[1].as_f64() else {
            continue;
        };
        if !is_valid_coords(lat, lon) {
            tracing::warn!(lat, lon, "skipping GeoJSON Point with invalid coordinates");
            continue;
        }

        let props = feature.get("properties").and_then(Value::as_object);
        let prop_str = |keys: &[&str]| -> Option<String> {
            let map = props?;
            for key in keys {
                if let Some(val) = map.get(*key).and_then(Value::as_str)
                    && let Some(clean) = non_empty(val)
                {
                    return Some(clean);
                }
            }
            None
        };
        let prop_i64 = |keys: &[&str]| -> Option<i64> {
            let map = props?;
            for key in keys {
                if let Some(val) = map.get(*key) {
                    if let Some(n) = val.as_i64() {
                        return Some(n);
                    }
                    if let Some(f) = val.as_f64()
                        && f.is_finite()
                    {
                        return Some(f.round() as i64);
                    }
                    if let Some(s) = val.as_str()
                        && let Some(n) = parse_optional_i64(Some(s))
                    {
                        return Some(n);
                    }
                }
            }
            None
        };
        let prop_u64 = |keys: &[&str]| -> Option<u64> {
            let map = props?;
            for key in keys {
                if let Some(val) = map.get(*key) {
                    if let Some(n) = val.as_u64() {
                        return Some(n);
                    }
                    if let Some(s) = val.as_str()
                        && let Some(n) = parse_optional_u64(Some(s))
                    {
                        return Some(n);
                    }
                }
            }
            None
        };

        let Some(name) = prop_str(&["name", "title", "place"]) else {
            continue;
        };
        let coord_elev = coords
            .get(2)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64);
        let elevation_m = prop_i64(&["elevation_m", "elevation", "elev"]).or(coord_elev);

        places.push(PlaceRecord {
            name,
            lat,
            lon,
            elevation_m,
            country: prop_str(&["country", "country_code"]),
            feature_class: prop_str(&["feature_class", "type", "category"]),
            population: prop_u64(&["population", "pop"]),
            wiki_slug: prop_str(&["wiki_slug", "wikipedia"]),
            summary: prop_str(&["summary", "description"]),
        });
    }

    Ok(places)
}

fn feature_class_label(code: &str) -> &str {
    match code.trim() {
        "A" => "Administrative Region (A)",
        "H" => "Water / Hydrographic (H)",
        "L" => "Park / Area (L)",
        "P" => "Populated Place (P)",
        "R" => "Road / Rail (R)",
        "S" => "Spot / Building (S)",
        "T" => "Mountain / Terrain (T)",
        "U" => "Undersea (U)",
        "V" => "Forest / Vegetation (V)",
        other => other,
    }
}

fn url_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn place_to_document(
    place: &PlaceRecord,
    language: &str,
    map_id: Option<&str>,
    default_taxonomy: &[String],
    seen_slugs: &mut HashSet<String>,
) -> DocumentInput {
    let slug = unique_slug(&slugify(&place.name), seen_slugs);
    let escaped_name = escape_html(&place.name);
    let lat = place.lat;
    let lon = place.lon;

    let mut html = String::with_capacity(512);
    let _ = write!(html, "<article class=\"place\"><h1>{escaped_name}</h1>");
    if let Some(summary) = &place.summary {
        let _ = write!(html, "<p>{}</p>", escape_html(summary));
    }

    html.push_str("<dl>");
    let _ = write!(html, "<dt>Coordinates</dt><dd>{lat:.5}, {lon:.5}</dd>");
    if let Some(elev) = place.elevation_m {
        let _ = write!(html, "<dt>Elevation</dt><dd>{elev} m</dd>");
    }
    if let Some(fc) = &place.feature_class {
        let label = feature_class_label(fc);
        let _ = write!(html, "<dt>Feature Type</dt><dd>{}</dd>", escape_html(label));
    }
    if let Some(country) = &place.country {
        let _ = write!(html, "<dt>Country</dt><dd>{}</dd>", escape_html(country));
    }
    if let Some(pop) = place.population {
        let _ = write!(html, "<dt>Population</dt><dd>{pop}</dd>");
    }
    html.push_str("</dl>");

    let _ = write!(
        html,
        "<p><a href=\"/maps?lat={lat}&amp;lon={lon}&amp;z=12&amp;place={slug}\">Open on Offline Map</a></p>"
    );

    let encoded_name = url_encode_query(&place.name);
    let _ = write!(
        html,
        "<p><a href=\"/search?q={encoded_name}\">Search the library for {escaped_name}</a></p>"
    );
    html.push_str("</article>");

    // Build rich plain text for FTS5 indexing.
    let mut plain_parts = vec![place.name.clone()];
    if let Some(fc) = &place.feature_class {
        let label = feature_class_label(fc);
        plain_parts.push(label.to_string());
    }
    if let Some(country) = &place.country {
        plain_parts.push(country.clone());
    }
    if let Some(elev) = place.elevation_m {
        plain_parts.push(format!("{elev} m elevation"));
    }
    plain_parts.push(format!("{lat:.5}, {lon:.5}"));
    if let Some(summary) = &place.summary {
        plain_parts.push(summary.clone());
    }
    let plain_text = plain_parts.join(" — ");
    let word_count = plain_text.split_whitespace().count() as u64;
    let summary = place
        .summary
        .clone()
        .or_else(|| summarize_plain_text(&plain_text, 240));

    let subtitle = match (&place.feature_class, &place.country) {
        (Some(fc), Some(c)) => Some(format!("{} · {c}", feature_class_label(fc))),
        (Some(fc), None) => Some(feature_class_label(fc).to_string()),
        (None, Some(c)) => Some(c.clone()),
        (None, None) => None,
    };

    let metadata = PlaceMetadata {
        lat,
        lon,
        elevation_m: place.elevation_m,
        country: place.country.as_deref(),
        feature_class: place.feature_class.as_deref(),
        population: place.population,
        map_id,
        wiki_slug: place.wiki_slug.as_deref(),
    };
    let metadata_json = serde_json::to_string(&metadata).ok();

    let mut taxonomy = vec!["local".to_string(), "local/maps".to_string()];
    for taxon in default_taxonomy {
        if !taxonomy.contains(taxon) {
            taxonomy.push(taxon.clone());
        }
    }

    DocumentInput {
        slug,
        parent_slug: None,
        doc_type: DocType::Place,
        title: place.name.clone(),
        subtitle,
        author: None,
        published_year: None,
        language: language.to_string(),
        summary,
        content_format: ContentFormat::Html,
        body: html.into_bytes(),
        plain_text,
        toc_json: None,
        metadata_json,
        word_count,
        taxonomy,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::MediaTier;
    use pergamon_core::pack::verify::verify_pack;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pergamon-maps-{name}-{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_meta() -> PackMetaInput {
        PackMetaInput {
            pack_id: "alpine-gazetteer".to_string(),
            title: "Alpine Offline Gazetteer".to_string(),
            description: "Synthetic gazetteer and offline map test pack".to_string(),
            source_url: "https://example.org/maps".to_string(),
            license: "ODbL-1.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Text,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn pmtiles_v3_header_roundtrip_and_counts() {
        let mut bytes = build_minimal_pmtiles_v3_header(
            2, 14, 5.9559, 45.8179, 10.4921, 47.8084, 8, 8.2275, 46.8182,
        );
        // Set tile counts, tile_type=2 (PNG), tile_compression=2 (Gzip).
        bytes[72..80].copy_from_slice(&1234u64.to_le_bytes());
        bytes[80..88].copy_from_slice(&567u64.to_le_bytes());
        bytes[88..96].copy_from_slice(&456u64.to_le_bytes());
        bytes[98] = 2;
        bytes[99] = 2;

        let hdr = parse_pmtiles_v3_header(&bytes).expect("valid PMTiles v3 header");
        assert_eq!(hdr.spec_version, 3);
        assert_eq!(hdr.tile_type, 2);
        assert_eq!(hdr.tile_compression, 2);
        assert_eq!(hdr.min_zoom, 2);
        assert_eq!(hdr.max_zoom, 14);
        assert_eq!(hdr.center_zoom, 8);
        assert_eq!(hdr.addressed_tiles_count, 1234);
        assert_eq!(hdr.tile_entries_count, 567);
        assert_eq!(hdr.tile_contents_count, 456);
        assert!((hdr.min_lon - 5.9559).abs() < 1e-6);
        assert!((hdr.min_lat - 45.8179).abs() < 1e-6);
        assert!((hdr.max_lon - 10.4921).abs() < 1e-6);
        assert!((hdr.max_lat - 47.8084).abs() < 1e-6);
        assert!((hdr.center_lon - 8.2275).abs() < 1e-6);
        assert!((hdr.center_lat - 46.8182).abs() < 1e-6);
    }

    #[test]
    fn pmtiles_v3_header_rejects_short_bad_magic_and_bad_version() {
        assert!(parse_pmtiles_v3_header(&[0u8; 64]).is_err());

        let mut bad_magic =
            build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 10.0, 10.0, 5, 0.0, 0.0);
        bad_magic[0..7].copy_from_slice(b"NotPMTs");
        assert!(parse_pmtiles_v3_header(&bad_magic).is_err());

        let mut bad_ver =
            build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 10.0, 10.0, 5, 0.0, 0.0);
        bad_ver[7] = 2;
        assert!(parse_pmtiles_v3_header(&bad_ver).is_err());

        let mut bad_zoom =
            build_minimal_pmtiles_v3_header(12, 8, -10.0, -10.0, 10.0, 10.0, 10, 0.0, 0.0);
        assert!(parse_pmtiles_v3_header(&bad_zoom).is_err());
        bad_zoom[100] = 8;
        assert!(parse_pmtiles_v3_header(&bad_zoom).is_ok());
    }

    #[test]
    fn pmtiles_v3_header_rejects_out_of_range_coordinates() {
        let bad_lat = build_minimal_pmtiles_v3_header(0, 10, -10.0, -91.0, 10.0, 10.0, 5, 0.0, 0.0);
        assert!(parse_pmtiles_v3_header(&bad_lat).is_err());

        let bad_lon =
            build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 181.0, 10.0, 5, 0.0, 0.0);
        assert!(parse_pmtiles_v3_header(&bad_lon).is_err());

        let bad_center_lat =
            build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 10.0, 10.0, 5, 0.0, 95.0);
        assert!(parse_pmtiles_v3_header(&bad_center_lat).is_err());

        let bad_center_lon =
            build_minimal_pmtiles_v3_header(0, 10, -10.0, -10.0, 10.0, 10.0, 5, -185.0, 0.0);
        assert!(parse_pmtiles_v3_header(&bad_center_lon).is_err());
    }

    #[test]
    fn build_maps_pack_end_to_end_csv_tsv_geojson_and_pmtiles() {
        let dir = temp_dir("e2e");
        let input_dir = dir.join("input");
        let output_dir = dir.join("output");
        fs::create_dir_all(&input_dir).expect("input dir");
        fs::create_dir_all(&output_dir).expect("output dir");

        // 1. Valid synthetic PMTiles v3 file.
        let mut pmtiles_bytes =
            build_minimal_pmtiles_v3_header(0, 14, 5.95, 45.81, 10.50, 47.81, 10, 7.6586, 45.9763)
                .to_vec();
        pmtiles_bytes.extend_from_slice(b"synthetic-pmtiles-payload");
        fs::write(input_dir.join("alps.pmtiles"), &pmtiles_bytes).expect("write pmtiles");

        // 2. CSV fixture.
        let csv = "\
name,lat,lon,elevation_m,country,feature_class,population,wiki_slug,summary
Matterhorn,45.9763,7.6586,4478,CH,peak,,Matterhorn,\"Iconic pyramidal peak in the Pennine Alps\"
";
        fs::write(input_dir.join("peaks.csv"), csv).expect("write csv");

        // 3. Standard 19-column GeoNames TSV + simple TSV fixture.
        let geonames_tsv = "\
2657928\tZermatt\tZermatt\tZermatt\t46.0207\t7.7491\tP\tPPL\tCH\t\tVS\t\t\t\t5800\t1608\t1616\tEurope/Zurich\t2025-01-01
";
        fs::write(input_dir.join("geonames.tsv"), geonames_tsv).expect("write geonames tsv");

        let simple_tsv = "Rhone Glacier\t46.5719\t8.3822\t2208\tCH\tglacier\tRhone_Glacier\n";
        fs::write(input_dir.join("simple.tsv"), simple_tsv).expect("write simple tsv");

        // 4. GeoJSON FeatureCollection fixture.
        let geojson = r#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [6.8652, 45.8326, 4808] },
                    "properties": {
                        "name": "Mont Blanc",
                        "country": "FR",
                        "feature_class": "peak",
                        "wiki_slug": "Mont_Blanc"
                    }
                }
            ]
        }"#;
        fs::write(input_dir.join("alps.geojson"), geojson).expect("write geojson");

        let output_pack = output_dir.join("alps-pack.perg");
        let options = BuildOptions {
            default_taxonomy: vec!["geography/europe".to_string()],
            ..Default::default()
        };

        let stats = build_maps_pack(&input_dir, &output_pack, sample_meta(), options)
            .expect("build_maps_pack");
        assert_eq!(stats.meta.document_count, 4);
        assert_eq!(stats.skipped_files, 0);

        // Verify companion .perg-map was copied with identical bytes.
        let companion_map = output_dir.join("alps-pack.perg-map");
        assert!(companion_map.is_file());
        assert_eq!(fs::read(&companion_map).expect("read map"), pmtiles_bytes);

        // Verify .perg pack integrity.
        let report = verify_pack(&output_pack).expect("verify_pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        // Search via PackReader::search_fts and verify metadata_json + HTML body.
        let reader = PackReader::open(&output_pack, 4096, 4).expect("open pack");

        let peak_hits = reader.search_fts("Matterhorn", 5).expect("search peak");
        assert_eq!(peak_hits.len(), 1);
        assert_eq!(peak_hits[0].doc_type, DocType::Place);
        let peak_doc = reader
            .get_document_by_slug(&peak_hits[0].slug)
            .expect("get Matterhorn");
        let peak_meta: Value =
            serde_json::from_str(peak_doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("parse metadata_json");
        assert!((peak_meta["lat"].as_f64().expect("lat") - 45.9763).abs() < 1e-6);
        assert!((peak_meta["lon"].as_f64().expect("lon") - 7.6586).abs() < 1e-6);
        assert_eq!(peak_meta["elevation_m"].as_i64(), Some(4478));
        assert_eq!(peak_meta["country"].as_str(), Some("CH"));
        assert_eq!(peak_meta["feature_class"].as_str(), Some("peak"));
        assert_eq!(peak_meta["map_id"].as_str(), Some("alps-pack"));
        assert_eq!(peak_meta["wiki_slug"].as_str(), Some("Matterhorn"));

        let body_html = String::from_utf8(reader.read_document_body(&peak_doc).expect("read body"))
            .expect("utf8 html");
        assert!(body_html.contains(
            "<a href=\"/maps?lat=45.9763&amp;lon=7.6586&amp;z=12&amp;place=matterhorn\">Open on Offline Map</a>"
        ));
        assert!(
            body_html
                .contains("<a href=\"/search?q=Matterhorn\">Search the library for Matterhorn</a>"),
            "{body_html}"
        );
        assert!(!body_html.contains("/wiki/"), "{body_html}");

        // Verify GeoNames town search.
        let town_hits = reader.search_fts("Zermatt", 5).expect("search town");
        assert_eq!(town_hits.len(), 1);
        let town_doc = reader
            .get_document_by_slug(&town_hits[0].slug)
            .expect("get Zermatt");
        let town_meta: Value =
            serde_json::from_str(town_doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("parse metadata_json");
        assert!((town_meta["lat"].as_f64().expect("lat") - 46.0207).abs() < 1e-6);
        assert!((town_meta["lon"].as_f64().expect("lon") - 7.7491).abs() < 1e-6);
        assert_eq!(town_meta["elevation_m"].as_i64(), Some(1608));
        assert_eq!(town_meta["population"].as_u64(), Some(5800));
        assert_eq!(town_meta["country"].as_str(), Some("CH"));
        assert_eq!(town_meta["feature_class"].as_str(), Some("P"));

        // Verify GeoJSON peak search (including 3rd coordinate elevation).
        let geo_hits = reader
            .search_fts("Mont Blanc", 5)
            .expect("search Mont Blanc");
        assert_eq!(geo_hits.len(), 1);
        let geo_doc = reader
            .get_document_by_slug(&geo_hits[0].slug)
            .expect("get Mont Blanc");
        let geo_meta: Value =
            serde_json::from_str(geo_doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("parse metadata_json");
        assert!((geo_meta["lat"].as_f64().expect("lat") - 45.8326).abs() < 1e-6);
        assert!((geo_meta["lon"].as_f64().expect("lon") - 6.8652).abs() < 1e-6);
        assert_eq!(geo_meta["elevation_m"].as_i64(), Some(4808));
        assert_eq!(geo_meta["country"].as_str(), Some("FR"));
        assert_eq!(geo_meta["map_id"].as_str(), Some("alps-pack"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_maps_pack_single_file_and_max_documents() {
        let dir = temp_dir("single");
        let csv_path = dir.join("towns.csv");
        let csv = "\
name,lat,lon,country
Alpha,10.0,20.0,US
Beta,11.0,21.0,US
Gamma,12.0,22.0,US
";
        fs::write(&csv_path, csv).expect("write csv");

        let output_pack = dir.join("towns.perg");
        let options = BuildOptions {
            max_documents: Some(2),
            ..Default::default()
        };

        let stats = build_maps_pack(&csv_path, &output_pack, sample_meta(), options)
            .expect("build single file pack");
        assert_eq!(stats.meta.document_count, 2);
        assert!(!dir.join("towns.perg-map").exists());

        let report = verify_pack(&output_pack).expect("verify_pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_maps_pack_rejects_corrupt_pmtiles() {
        let dir = temp_dir("corrupt-pmtiles");
        fs::write(dir.join("broken.pmtiles"), b"not a valid pmtiles file").expect("write broken");
        fs::write(dir.join("places.csv"), "name,lat,lon\nTown,1.0,2.0\n").expect("write csv");

        let output_pack = dir.join("out.perg");
        let err = build_maps_pack(&dir, &output_pack, sample_meta(), BuildOptions::default());
        assert!(err.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_maps_pack_registers_multiple_pmtiles_and_verify_detects_tamper() {
        let dir = temp_dir("multi-map-verify");
        let input_dir = dir.join("input");
        let output_dir = dir.join("output");
        fs::create_dir_all(&input_dir).expect("input dir");
        fs::create_dir_all(&output_dir).expect("output dir");

        let mut map_a =
            build_minimal_pmtiles_v3_header(0, 10, 5.0, 45.0, 10.0, 48.0, 6, 7.5, 46.5).to_vec();
        map_a.extend_from_slice(b"region-a-tiles");
        fs::write(input_dir.join("01-alps.pmtiles"), &map_a).expect("write map a");

        let mut map_b =
            build_minimal_pmtiles_v3_header(0, 12, -2.0, 42.0, 3.0, 44.0, 7, 0.5, 43.0).to_vec();
        map_b.extend_from_slice(b"region-b-tiles");
        fs::write(input_dir.join("02-pyrenees.pmtiles"), &map_b).expect("write map b");

        fs::write(
            input_dir.join("places.tsv"),
            "Mont Blanc\t45.8326\t6.8652\t4808\tFR\tpeak\tMont_Blanc\n",
        )
        .expect("write tsv");

        let output_pack = output_dir.join("europe.perg");
        let stats = build_maps_pack(
            &input_dir,
            &output_pack,
            sample_meta(),
            BuildOptions::default(),
        )
        .expect("build multi-map pack");
        assert_eq!(stats.meta.document_count, 1);

        let first_map = output_dir.join("europe.perg-map");
        let second_map = output_dir.join("europe-02-pyrenees.perg-map");
        assert!(first_map.is_file());
        assert!(second_map.is_file());
        assert_eq!(fs::read(&first_map).expect("read first"), map_a);
        assert_eq!(fs::read(&second_map).expect("read second"), map_b);

        // Clean verification passes (including both `map:` integrity chunks).
        let ok_report = verify_pack(&output_pack).expect("verify ok");
        assert!(
            ok_report.is_ok(),
            "unexpected errors: {:?}",
            ok_report.errors
        );

        // Verify URL-encoded search link on place page.
        let reader = PackReader::open(&output_pack, 4096, 4).expect("open pack");
        let doc = reader
            .get_document_by_slug("mont-blanc")
            .expect("mont blanc");
        let body =
            String::from_utf8(reader.read_document_body(&doc).expect("read body")).expect("utf8");
        assert!(
            body.contains(
                "<a href=\"/search?q=Mont%20Blanc\">Search the library for Mont Blanc</a>"
            ),
            "{body}"
        );
        assert!(!body.contains("/wiki/"), "{body}");

        // Tampering the second companion map file MUST fail verify_pack on `map:` integrity!
        let mut tampered = map_b.clone();
        if let Some(last) = tampered.last_mut() {
            *last ^= 0xff;
        }
        fs::write(&second_map, &tampered).expect("write tampered map");
        let tampered_report = verify_pack(&output_pack).expect("verify tampered");
        assert!(
            !tampered_report.is_ok(),
            "tampered map must fail verify_pack"
        );
        assert!(
            tampered_report
                .errors
                .iter()
                .any(|e| e.contains("map:europe-02-pyrenees.perg-map")),
            "expected map: integrity error, got: {:?}",
            tampered_report.errors
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
