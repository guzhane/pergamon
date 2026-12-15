//! Offline PMTiles Range serving and vector/gazetteer map viewer (PGM-308).
//!
//! Discovers validated PMTiles v3 archives (`*.perg-map` and `*.pmtiles`) in
//! `packs_dir`, serves bounded-RAM HTTP `206 Partial Content` byte ranges via a
//! 64 KiB chunked `futures_core::Stream`, and renders a zero-JS inline SVG
//! coordinate viewport + gazetteer search UI at `/maps`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

use askama::Template;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;

use pergamon_core::library::wiki::slugify_wiki_title;
use pergamon_core::pack::types::{DocType, DocumentRecord};

use crate::media_routes;
use crate::profiles_routes;
use crate::registry::PackCatalogEntry;
use crate::routes::{AppState, theme_from_headers};
use crate::search::{self, SearchParams};
use crate::theme::Theme;

/// Fixed byte length of a PMTiles v3 binary header.
pub const PMTILES_V3_HEADER_LEN: usize = 127;

const PMTILES_MAGIC: &[u8; 7] = b"PMTiles";
const PMTILES_SPEC_VERSION_3: u8 = 3;
const E7_SCALE: f64 = 10_000_000.0;

const MAX_MAP_ID_LEN: usize = 128;
const MAX_CACHED_MAP_FILES: usize = 64;
const MAX_PLACES: usize = 50;
const MAX_WIKI_LINKS_PER_PLACE: usize = 3;
const MAX_PIN_LABELS: usize = 18;
const DEFAULT_PLACE_ZOOM: u8 = 12;

// SVG coordinate plot box inside `viewBox="0 0 800 460"`.
const SVG_PLOT_X: f64 = 52.0;
const SVG_PLOT_Y: f64 = 24.0;
const SVG_PLOT_W: f64 = 720.0;
const SVG_PLOT_H: f64 = 396.0;

/// Content-Security-Policy for `/maps`: strictly `'self'`-only (zero external origins),
/// with `blob:` workers/images allowed for offline MapLibre GL JS & `maplibre-contour`.
const MAPS_HTML_CSP: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; worker-src 'self' blob:; child-src 'self' blob:; font-src 'self'; connect-src 'self' data: blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'self'";

const MAX_PMTILES_GZIP_DIR_BYTES: usize = 16 * 1024 * 1024;
const MAX_PMTILES_GZIP_TILE_BYTES: usize = 16 * 1024 * 1024;

const MAPS_JS: &str = include_str!("../static/maps.js");

const MAPLIBRE_GL_JS: &[u8] = include_bytes!("../static/vendor/maps/maplibre-gl.js");
const MAPLIBRE_GL_CSS: &[u8] = include_bytes!("../static/vendor/maps/maplibre-gl.css");
const PMTILES_JS: &[u8] = include_bytes!("../static/vendor/maps/pmtiles.js");
const MAPLIBRE_CONTOUR_JS: &[u8] = include_bytes!("../static/vendor/maps/maplibre-contour.js");
const OL_JS: &[u8] = include_bytes!("../static/vendor/maps/ol.js");
const OL_CSS: &[u8] = include_bytes!("../static/vendor/maps/ol.css");
const GLYPH_NOTO_REG_0_255: &[u8] =
    include_bytes!("../static/vendor/maps/glyphs/Noto Sans Regular/0-255.pbf");
const GLYPH_NOTO_REG_256_511: &[u8] =
    include_bytes!("../static/vendor/maps/glyphs/Noto Sans Regular/256-511.pbf");
const GLYPH_NOTO_MED_0_255: &[u8] =
    include_bytes!("../static/vendor/maps/glyphs/Noto Sans Medium/0-255.pbf");
const GLYPH_NOTO_MED_256_511: &[u8] =
    include_bytes!("../static/vendor/maps/glyphs/Noto Sans Medium/256-511.pbf");

/// Returns the sub-router for offline maps, gazetteer search, and PMTiles Range serving.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/maps", get(maps_handler))
        .route("/maps/tiles/{map_id}", get(maps_tile_handler))
        .route("/maps/tiles/{map_id}/{z}/{x}/{y}", get(maps_zxy_tile_handler))
        .route("/maps/elev/{map_id}/{z}/{x}/{y}", get(maps_elev_grid_handler))
        .route("/maps/api/places", get(maps_api_places_handler))
        .route("/maps/assets/maplibre-gl.js", get(asset_maplibre_js))
        .route("/maps/assets/maplibre-gl.css", get(asset_maplibre_css))
        .route("/maps/assets/pmtiles.js", get(asset_pmtiles_js))
        .route("/maps/assets/maplibre-contour.js", get(asset_contour_js))
        .route("/maps/assets/ol.js", get(asset_ol_js))
        .route("/maps/assets/ol.css", get(asset_ol_css))
        .route("/static/maps.js", get(asset_maps_js))
        .route(
            "/maps/assets/glyphs/{fontstack}/{range}",
            get(asset_glyph_pbf),
        )
}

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

/// Metadata for a validated `.perg-map` or `.pmtiles` archive discovered in `packs_dir`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiscoveredMap {
    pub map_id: String,
    pub file_name: String,
    pub tile_url: String,
    pub size_bytes: u64,
    pub size_human: String,
    pub tile_type_label: String,
    pub compression_label: String,
    pub header: PmtilesHeader,
}

/// Parses and validates a 127-byte PMTiles v3 binary header.
///
/// Validates length (`>= 127`), `"PMTiles"` magic bytes, spec version `3`,
/// `min_zoom <= max_zoom`, and WGS-84 coordinate bounds for the archive
/// bounding box and center point.
pub fn parse_pmtiles_v3_header(bytes: &[u8]) -> Result<PmtilesHeader, String> {
    if bytes.len() < PMTILES_V3_HEADER_LEN {
        return Err(format!(
            "PMTiles header too short: expected at least {PMTILES_V3_HEADER_LEN} bytes, got {}",
            bytes.len()
        ));
    }

    if &bytes[0..7] != PMTILES_MAGIC {
        return Err("invalid PMTiles magic bytes: expected 'PMTiles'".to_owned());
    }

    let spec_version = bytes[7];
    if spec_version != PMTILES_SPEC_VERSION_3 {
        return Err(format!(
            "unsupported PMTiles spec version {spec_version} (expected 3)"
        ));
    }

    let addressed_tiles_count = read_u64_le(bytes, 72);
    let tile_entries_count = read_u64_le(bytes, 80);
    let tile_contents_count = read_u64_le(bytes, 88);

    let tile_compression = bytes[98];
    let tile_type = bytes[99];
    let min_zoom = bytes[100];
    let max_zoom = bytes[101];
    if min_zoom > max_zoom {
        return Err(format!(
            "invalid PMTiles zoom range: min_zoom ({min_zoom}) > max_zoom ({max_zoom})"
        ));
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

/// Validates a `map_id` path parameter (ASCII alphanumeric, `-`, and `_`, no path traversal).
#[must_use]
pub fn is_valid_map_id(map_id: &str) -> bool {
    !map_id.is_empty()
        && map_id.len() <= MAX_MAP_ID_LEN
        && map_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Parses a single HTTP `Range: bytes=...` header against a file of length `total_len`.
///
/// Returns `Some((start, end_inclusive))` on a satisfiable single byte range, or `None`
/// for malformed, multi-range, or unsatisfiable ranges (which must respond with HTTP `416`).
#[must_use]
pub fn parse_http_range(range_header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }

    let trimmed = range_header.trim();
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let spec = trimmed.get(6..)?.trim();
    if spec.is_empty() || spec.contains(',') {
        return None;
    }

    let (start_str, end_str) = spec.split_once('-')?;
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    match (start_str.is_empty(), end_str.is_empty()) {
        // Suffix range: `bytes=-N`
        (true, false) => {
            let suffix: u64 = end_str.parse().ok()?;
            if suffix == 0 {
                return None;
            }
            let start = total_len.saturating_sub(suffix);
            Some((start, total_len - 1))
        }
        // Open-ended range: `bytes=N-`
        (false, true) => {
            let start: u64 = start_str.parse().ok()?;
            if start >= total_len {
                return None;
            }
            Some((start, total_len - 1))
        }
        // Closed range: `bytes=N-M`
        (false, false) => {
            let start: u64 = start_str.parse().ok()?;
            let raw_end: u64 = end_str.parse().ok()?;
            if start > raw_end || start >= total_len {
                return None;
            }
            let end = raw_end.min(total_len - 1);
            Some((start, end))
        }
        (true, true) => None,
    }
}

/// Discovers and validates all `*.perg-map` and `*.pmtiles` files in `packs_dir`.
///
/// Corrupt or unreadable map files are skipped gracefully with `tracing::warn!`.
/// When both `<id>.perg-map` and `<id>.pmtiles` exist, `.perg-map` takes precedence.
#[must_use]
pub fn discover_pmtiles(packs_dir: &Path) -> Vec<DiscoveredMap> {
    if !packs_dir.exists() {
        return Vec::new();
    }

    let entries = match fs::read_dir(packs_dir) {
        Ok(rd) => rd,
        Err(err) => {
            tracing::warn!(
                dir = %packs_dir.display(),
                error = %err,
                "failed to read packs_dir for PMTiles discovery"
            );
            return Vec::new();
        }
    };

    let mut candidates: Vec<(PathBuf, String, bool)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(error = %err, "skipping unreadable directory entry in packs_dir");
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let is_perg_map = match ext.as_str() {
            "perg-map" => true,
            "pmtiles" => false,
            _ => continue,
        };
        let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if !is_valid_map_id(stem) {
            tracing::warn!(
                path = %path.display(),
                "skipping PMTiles file with unsupported filename characters"
            );
            continue;
        }
        let map_id = stem.to_owned();
        candidates.push((path, map_id, is_perg_map));
    }

    // Sort deterministically: map_id ASC, then `.perg-map` before `.pmtiles`.
    candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));

    let mut discovered: BTreeMap<String, DiscoveredMap> = BTreeMap::new();
    for (path, map_id, _) in candidates {
        if discovered.contains_key(&map_id) {
            continue;
        }

        let (size_bytes, mtime) = match fs::metadata(&path) {
            Ok(meta) => (meta.len(), meta.modified().ok()),
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to stat PMTiles file; skipping"
                );
                continue;
            }
        };

        let header = match read_pmtiles_header_from_file(&path) {
            Ok(hdr) => hdr,
            Err(reason) => {
                tracing::warn!(
                    path = %path.display(),
                    reason = %reason,
                    "skipping invalid or corrupt PMTiles archive"
                );
                continue;
            }
        };

        cache_validated_map_file(
            packs_dir,
            &map_id,
            ValidatedMapFile {
                path: path.clone(),
                len: size_bytes,
                mtime,
            },
        );

        let file_name = path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_owned();
        let tile_url = format!("/maps/tiles/{map_id}");
        let tile_type_label = tile_type_name(header.tile_type).to_owned();
        let compression_label = tile_compression_name(header.tile_compression).to_owned();

        discovered.insert(
            map_id.clone(),
            DiscoveredMap {
                map_id,
                file_name,
                tile_url,
                size_bytes,
                size_human: format_bytes_human(size_bytes),
                tile_type_label,
                compression_label,
                header,
            },
        );
    }

    discovered.into_values().collect()
}

fn read_pmtiles_header_from_file(path: &Path) -> Result<PmtilesHeader, String> {
    let mut file = File::open(path).map_err(|err| format!("open failed: {err}"))?;
    let mut buf = [0u8; PMTILES_V3_HEADER_LEN];
    let mut read_total = 0usize;
    while read_total < PMTILES_V3_HEADER_LEN {
        let n = file
            .read(&mut buf[read_total..])
            .map_err(|err| format!("read failed: {err}"))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    parse_pmtiles_v3_header(&buf[..read_total])
}

#[derive(Clone, Debug)]
struct ValidatedMapFile {
    path: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
}

type MapFileCache = RwLock<HashMap<(PathBuf, String), ValidatedMapFile>>;

static VALIDATED_MAP_CACHE: OnceLock<MapFileCache> = OnceLock::new();

fn map_file_cache() -> &'static MapFileCache {
    VALIDATED_MAP_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_validated_map_file(packs_dir: &Path, map_id: &str, entry: ValidatedMapFile) {
    if let Ok(mut guard) = map_file_cache().write() {
        if guard.len() >= MAX_CACHED_MAP_FILES
            && !guard.contains_key(&(packs_dir.to_path_buf(), map_id.to_owned()))
        {
            guard.clear();
        }
        guard.insert((packs_dir.to_path_buf(), map_id.to_owned()), entry);
    }
}

fn evict_cached_map_file(packs_dir: &Path, map_id: &str) {
    if let Ok(mut guard) = map_file_cache().write() {
        guard.remove(&(packs_dir.to_path_buf(), map_id.to_owned()));
    }
}

fn get_cached_map_file(packs_dir: &Path, map_id: &str) -> Option<ValidatedMapFile> {
    map_file_cache().read().ok().and_then(|guard| {
        guard
            .get(&(packs_dir.to_path_buf(), map_id.to_owned()))
            .cloned()
    })
}

/// Resolves `<packs_dir>/<map_id>.perg-map` (preferred) or `<packs_dir>/<map_id>.pmtiles`
/// asynchronously, reusing cached validated PMTiles v3 metadata when unchanged so tile
/// Range requests never synchronously re-read the 127-byte header on Tokio worker threads.
async fn resolve_map_file_path_async(packs_dir: &Path, map_id: &str) -> Option<PathBuf> {
    if !is_valid_map_id(map_id) {
        return None;
    }

    if let Some(cached) = get_cached_map_file(packs_dir, map_id)
        && let Ok(meta) = tokio::fs::metadata(&cached.path).await
        && meta.is_file()
        && meta.len() == cached.len
        && meta.modified().ok() == cached.mtime
    {
        return Some(cached.path);
    }

    for ext in ["perg-map", "pmtiles"] {
        let candidate = packs_dir.join(format!("{map_id}.{ext}"));
        let Ok(mut file) = tokio::fs::File::open(&candidate).await else {
            continue;
        };
        let Ok(meta) = file.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mut buf = [0u8; PMTILES_V3_HEADER_LEN];
        let mut read_total = 0usize;
        let mut read_ok = true;
        while read_total < PMTILES_V3_HEADER_LEN {
            match file.read(&mut buf[read_total..]).await {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(err) => {
                    tracing::warn!(
                        map_id = %map_id,
                        path = %candidate.display(),
                        error = %err,
                        "failed to read PMTiles header candidate"
                    );
                    read_ok = false;
                    break;
                }
            }
        }
        if !read_ok {
            continue;
        }
        match parse_pmtiles_v3_header(&buf[..read_total]) {
            Ok(_) => {
                cache_validated_map_file(
                    packs_dir,
                    map_id,
                    ValidatedMapFile {
                        path: candidate.clone(),
                        len: meta.len(),
                        mtime: meta.modified().ok(),
                    },
                );
                return Some(candidate);
            }
            Err(reason) => {
                tracing::warn!(
                    map_id = %map_id,
                    path = %candidate.display(),
                    reason = %reason,
                    "skipping corrupt PMTiles candidate during tile resolution"
                );
            }
        }
    }

    evict_cached_map_file(packs_dir, map_id);
    None
}

/// Resolves `<packs_dir>/<map_id>.perg-map` (preferred) or `<packs_dir>/<map_id>.pmtiles`,
/// validating the 127-byte PMTiles v3 header so corrupt files return `None` (`404`) and a
/// corrupt `.perg-map` never shadows a valid `.pmtiles`.
#[cfg(test)]
fn resolve_map_file_path(packs_dir: &Path, map_id: &str) -> Option<PathBuf> {
    if !is_valid_map_id(map_id) {
        return None;
    }
    for ext in ["perg-map", "pmtiles"] {
        let candidate = packs_dir.join(format!("{map_id}.{ext}"));
        if candidate.is_file() {
            match read_pmtiles_header_from_file(&candidate) {
                Ok(_) => return Some(candidate),
                Err(reason) => {
                    tracing::warn!(
                        map_id = %map_id,
                        path = %candidate.display(),
                        reason = %reason,
                        "skipping corrupt PMTiles candidate during tile resolution"
                    );
                }
            }
        }
    }
    None
}

// ============================================================================
// Query parsing & internal view models
// ============================================================================

#[derive(Deserialize, Default)]
struct MapsQueryParams {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    lat: Option<String>,
    #[serde(default)]
    lon: Option<String>,
    #[serde(default)]
    z: Option<String>,
    #[serde(default)]
    place: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ParsedMapsQuery {
    q: String,
    lat: Option<f64>,
    lon: Option<f64>,
    z: Option<u8>,
    place: Option<String>,
}

impl MapsQueryParams {
    fn parse(self) -> ParsedMapsQuery {
        let q = self
            .q
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let lat = self
            .lat
            .as_deref()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (-90.0..=90.0).contains(v));
        let lon = self
            .lon
            .as_deref()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && (-180.0..=180.0).contains(v));
        let z = self
            .z
            .as_deref()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .map(|v| v.min(18));
        let place = self
            .place
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        ParsedMapsQuery {
            q,
            lat,
            lon,
            z,
            place,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PlaceMetadata {
    lat: Option<f64>,
    lon: Option<f64>,
    elevation_m: Option<i64>,
    country: Option<String>,
    feature_class: Option<String>,
    population: Option<u64>,
    map_id: Option<String>,
    wiki_slug: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct WikiLinkView {
    title: String,
    href: String,
    source: String,
}

#[derive(Clone, Debug, Serialize)]
struct PlaceView {
    pack_id: String,
    pack_title: String,
    slug: String,
    title: String,
    lat: f64,
    lon: f64,
    coords_label: String,
    elevation_m: Option<i64>,
    elevation_label: Option<String>,
    country: Option<String>,
    feature_class: Option<String>,
    feature_label: Option<String>,
    population: Option<u64>,
    map_id: Option<String>,
    summary: String,
    read_href: String,
    map_href: String,
    is_selected: bool,
    wiki_links: Vec<WikiLinkView>,
}

struct MapArchiveView {
    map_id: String,
    tile_url: String,
    size_human: String,
    tile_type_label: String,
    min_zoom: u8,
    max_zoom: u8,
    min_lon: String,
    min_lat: String,
    max_lon: String,
    max_lat: String,
    center_href: String,
}

struct GraticuleLine {
    pos: String,
    label_y: String,
    label: String,
}

struct ArchiveBoxSvg {
    map_id: String,
    x: String,
    y: String,
    width: String,
    height: String,
    label_x: String,
    label_y: String,
}

struct PinSvg {
    title: String,
    short_title: String,
    lat: String,
    lon: String,
    coords_label: String,
    elevation_label: Option<String>,
    map_href: String,
    x: String,
    y: String,
    label_x: String,
    label_y: String,
    is_selected: bool,
    show_label: bool,
}

#[derive(Template)]
#[template(path = "maps.html")]
struct MapsTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    query: String,
    center_lat: String,
    center_lon: String,
    center_lat_str: String,
    center_lon_str: String,
    zoom: u8,
    view_min_lon: String,
    view_max_lon: String,
    view_min_lat: String,
    view_max_lat: String,
    center_svg_x: String,
    center_svg_y: String,
    center_cross_x1: String,
    center_cross_x2: String,
    center_cross_y1: String,
    center_cross_y2: String,
    scale_bar_px: String,
    scale_label: String,
    nav_zoom_in: String,
    nav_zoom_out: String,
    nav_pan_n: String,
    nav_pan_s: String,
    nav_pan_w: String,
    nav_pan_e: String,
    lon_lines: Vec<GraticuleLine>,
    lat_lines: Vec<GraticuleLine>,
    archive_boxes: Vec<ArchiveBoxSvg>,
    pins: Vec<PinSvg>,
    maps: Vec<MapArchiveView>,
    places: Vec<PlaceView>,
}

#[derive(Serialize)]
struct MapsApiResponse {
    query: String,
    center: MapsCenterJson,
    bounds: MapsBoundsJson,
    maps: Vec<DiscoveredMap>,
    places: Vec<PlaceView>,
}

#[derive(Serialize)]
struct MapsCenterJson {
    lat: f64,
    lon: f64,
    zoom: u8,
}

#[derive(Serialize)]
struct MapsBoundsJson {
    min_lon: f64,
    min_lat: f64,
    max_lon: f64,
    max_lat: f64,
}

#[derive(Clone, Copy, Debug)]
struct Viewport {
    center_lat: f64,
    center_lon: f64,
    zoom: u8,
    min_lon: f64,
    max_lon: f64,
    min_lat: f64,
    max_lat: f64,
}

// ============================================================================
// HTTP Handlers
// ============================================================================

async fn maps_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(raw_query): Query<MapsQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let parsed = raw_query.parse();

    let state_bg = Arc::clone(&state);
    let tmpl_res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let discovered = discover_pmtiles(state_bg.registry.packs_dir());
        let places = load_gazetteer_places(&state_bg, &parsed);
        let viewport = compute_viewport(&parsed, &places, &discovered);

        let (lon_lines, lat_lines) = build_graticule(viewport);
        let archive_boxes = build_archive_boxes(&discovered, viewport);
        let pins = build_svg_pins(&places, viewport);

        let (center_x, center_y) =
            project_to_svg(viewport.center_lat, viewport.center_lon, viewport);
        let (scale_bar_px, scale_label) = compute_scale_bar(viewport);

        let lon_step = ((viewport.max_lon - viewport.min_lon) * 0.35).max(0.01);
        let lat_step = ((viewport.max_lat - viewport.min_lat) * 0.35).max(0.01);
        let q_ref = (!parsed.q.is_empty()).then_some(parsed.q.as_str());

        let nav_zoom_in = build_maps_href(
            viewport.center_lat,
            viewport.center_lon,
            viewport.zoom.saturating_add(1).min(18),
            q_ref,
            None,
        );
        let nav_zoom_out = build_maps_href(
            viewport.center_lat,
            viewport.center_lon,
            viewport.zoom.saturating_sub(1),
            q_ref,
            None,
        );
        let nav_pan_n = build_maps_href(
            (viewport.center_lat + lat_step).clamp(-89.9, 89.9),
            viewport.center_lon,
            viewport.zoom,
            q_ref,
            None,
        );
        let nav_pan_s = build_maps_href(
            (viewport.center_lat - lat_step).clamp(-89.9, 89.9),
            viewport.center_lon,
            viewport.zoom,
            q_ref,
            None,
        );
        let nav_pan_w = build_maps_href(
            viewport.center_lat,
            (viewport.center_lon - lon_step).clamp(-180.0, 180.0),
            viewport.zoom,
            q_ref,
            None,
        );
        let nav_pan_e = build_maps_href(
            viewport.center_lat,
            (viewport.center_lon + lon_step).clamp(-180.0, 180.0),
            viewport.zoom,
            q_ref,
            None,
        );

        let maps: Vec<MapArchiveView> = discovered
            .iter()
            .map(|m| MapArchiveView {
                map_id: m.map_id.clone(),
                tile_url: m.tile_url.clone(),
                size_human: m.size_human.clone(),
                tile_type_label: m.tile_type_label.clone(),
                min_zoom: m.header.min_zoom,
                max_zoom: m.header.max_zoom,
                min_lon: format!("{:.6}", m.header.min_lon),
                min_lat: format!("{:.6}", m.header.min_lat),
                max_lon: format!("{:.6}", m.header.max_lon),
                max_lat: format!("{:.6}", m.header.max_lat),
                center_href: {
                    let lat_span = (m.header.max_lat - m.header.min_lat).abs();
                    let lon_span = (m.header.max_lon - m.header.min_lon).abs();
                    let fit_zoom = (360.0 / lon_span.max(lat_span * 1.6).max(0.05))
                        .log2()
                        .round()
                        .clamp(1.0, 14.0) as u8;
                    let target_zoom = if m.header.center_zoom > m.header.min_zoom {
                        m.header.center_zoom.min(18)
                    } else {
                        fit_zoom.clamp(m.header.min_zoom, m.header.max_zoom.min(18))
                    };
                    let center_lat = (m.header.min_lat + m.header.max_lat) / 2.0;
                    let center_lon = (m.header.min_lon + m.header.max_lon) / 2.0;
                    build_maps_href(center_lat, center_lon, target_zoom, q_ref, None)
                },
            })
            .collect();

        let tmpl = MapsTemplate {
            theme,
            active_profile,
            keeper_available,
            query: parsed.q,
            center_lat: format!("{:.6}", viewport.center_lat),
            center_lon: format!("{:.6}", viewport.center_lon),
            center_lat_str: format!("{:.5}", viewport.center_lat),
            center_lon_str: format!("{:.5}", viewport.center_lon),
            zoom: viewport.zoom,
            view_min_lon: format!("{:.6}", viewport.min_lon),
            view_max_lon: format!("{:.6}", viewport.max_lon),
            view_min_lat: format!("{:.6}", viewport.min_lat),
            view_max_lat: format!("{:.6}", viewport.max_lat),
            center_svg_x: format!("{center_x:.1}"),
            center_svg_y: format!("{center_y:.1}"),
            center_cross_x1: format!("{:.1}", center_x - 16.0),
            center_cross_x2: format!("{:.1}", center_x + 16.0),
            center_cross_y1: format!("{:.1}", center_y - 16.0),
            center_cross_y2: format!("{:.1}", center_y + 16.0),
            scale_bar_px: format!("{:.1}", scale_bar_px + 2.0),
            scale_label,
            nav_zoom_in,
            nav_zoom_out,
            nav_pan_n,
            nav_pan_s,
            nav_pan_w,
            nav_pan_e,
            lon_lines,
            lat_lines,
            archive_boxes,
            pins,
            maps,
            places,
        };

        tmpl.render()
    })
    .await;

    match tmpl_res {
        Ok(Ok(html)) => (
            StatusCode::OK,
            [(header::CONTENT_SECURITY_POLICY, MAPS_HTML_CSP)],
            Html(html),
        )
            .into_response(),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "maps template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking maps handler task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

async fn maps_api_places_handler(
    State(state): State<Arc<AppState>>,
    Query(raw_query): Query<MapsQueryParams>,
) -> Response {
    let parsed = raw_query.parse();
    let state_bg = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || {
        let maps = discover_pmtiles(state_bg.registry.packs_dir());
        let places = load_gazetteer_places(&state_bg, &parsed);
        let viewport = compute_viewport(&parsed, &places, &maps);

        MapsApiResponse {
            query: parsed.q,
            center: MapsCenterJson {
                lat: viewport.center_lat,
                lon: viewport.center_lon,
                zoom: viewport.zoom,
            },
            bounds: MapsBoundsJson {
                min_lon: viewport.min_lon,
                min_lat: viewport.min_lat,
                max_lon: viewport.max_lon,
                max_lat: viewport.max_lat,
            },
            maps,
            places,
        }
    })
    .await
    {
        Ok(payload) => Json(payload).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "blocking maps_api_places task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

async fn maps_tile_handler(
    State(state): State<Arc<AppState>>,
    AxumPath(map_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !is_valid_map_id(&map_id) {
        return (StatusCode::BAD_REQUEST, "Invalid map_id").into_response();
    }

    let Some(path) = resolve_map_file_path_async(state.registry.packs_dir(), &map_id).await else {
        return (StatusCode::NOT_FOUND, "Map archive not found").into_response();
    };

    let range_header = match headers.get(header::RANGE) {
        Some(raw) => match raw.to_str() {
            Ok(s) => Some(s),
            Err(_) => Some("invalid"),
        },
        None => None,
    };

    media_routes::stream_file_range(&path, "application/vnd.pmtiles", range_header).await
}

async fn asset_maplibre_js() -> Response {
    static_map_asset(MAPLIBRE_GL_JS, "application/javascript; charset=utf-8")
}

async fn asset_maplibre_css() -> Response {
    static_map_asset(MAPLIBRE_GL_CSS, "text/css; charset=utf-8")
}

async fn asset_pmtiles_js() -> Response {
    static_map_asset(PMTILES_JS, "application/javascript; charset=utf-8")
}

async fn asset_contour_js() -> Response {
    static_map_asset(MAPLIBRE_CONTOUR_JS, "application/javascript; charset=utf-8")
}

async fn asset_ol_js() -> Response {
    static_map_asset(OL_JS, "application/javascript; charset=utf-8")
}

async fn asset_ol_css() -> Response {
    static_map_asset(OL_CSS, "text/css; charset=utf-8")
}

async fn asset_maps_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        MAPS_JS,
    )
        .into_response()
}

async fn asset_glyph_pbf(AxumPath((fontstack, range)): AxumPath<(String, String)>) -> Response {
    let is_medium = fontstack.to_ascii_lowercase().contains("medium")
        || fontstack.to_ascii_lowercase().contains("bold");
    let bytes: &'static [u8] = match (is_medium, range.as_str()) {
        (false, "0-255.pbf") => GLYPH_NOTO_REG_0_255,
        (false, "256-511.pbf") => GLYPH_NOTO_REG_256_511,
        (true, "0-255.pbf") => GLYPH_NOTO_MED_0_255,
        (true, "256-511.pbf") => GLYPH_NOTO_MED_256_511,
        // Return an empty valid protobuf for unbundled Unicode blocks so MapLibre never errors offline.
        _ => &[],
    };
    static_map_asset(bytes, "application/x-protobuf")
}

fn static_map_asset(bytes: &'static [u8], content_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

/// Serves an individual `(z, x, y)` tile directly from a validated PMTiles v3 archive.
/// Used by offline Web Workers (such as `maplibre-contour`) that request standard ZXY tile URLs.
async fn maps_zxy_tile_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((map_id, z, x, y)): AxumPath<(String, u8, u64, u64)>,
) -> Response {
    if !is_valid_map_id(&map_id) || z > 24 {
        return (StatusCode::BAD_REQUEST, "Invalid tile coordinates").into_response();
    }
    let Some(path) = resolve_map_file_path_async(state.registry.packs_dir(), &map_id).await else {
        return (StatusCode::NOT_FOUND, "Map archive not found").into_response();
    };

    let res = tokio::task::spawn_blocking(move || read_pmtiles_zxy_tile(&path, z, x, y)).await;
    match res {
        Ok(Ok(Some((bytes, content_type, is_gzip)))) => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, "public, max-age=86400");
            if is_gzip {
                builder = builder.header(header::CONTENT_ENCODING, "gzip");
            }
            builder
                .body(axum::body::Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "PMTiles ZXY tile read failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking PMTiles ZXY tile task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Decodes a Terrarium WebP DEM tile server-side into a compact 65x65 little-endian `i16`
/// elevation grid (meters). Decoding in Rust guarantees bit-exact elevation values immune to
/// browser `<canvas>` fingerprinting noise (`getImageData` RGB perturbation).
async fn maps_elev_grid_handler(
    State(state): State<Arc<AppState>>,
    AxumPath((map_id, z, x, y)): AxumPath<(String, u8, u64, u64)>,
) -> Response {
    if !is_valid_map_id(&map_id) || z > 24 {
        return (StatusCode::BAD_REQUEST, "Invalid tile coordinates").into_response();
    }
    let Some(path) = resolve_map_file_path_async(state.registry.packs_dir(), &map_id).await else {
        return (StatusCode::NOT_FOUND, "Map archive not found").into_response();
    };

    let res = tokio::task::spawn_blocking(move || decode_terrarium_elev_grid(&path, z, x, y)).await;
    match res {
        Ok(Ok(Some(grid_bytes))) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(axum::body::Body::from(grid_bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "Terrarium elevation grid decode failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking elevation grid task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn decompress_gzip_capped(bytes: &[u8], max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let mut dec = flate2::read::GzDecoder::new(bytes).take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "gzip payload exceeds maximum decompressed size",
        ));
    }
    Ok(out)
}

fn decode_terrarium_elev_grid(
    path: &Path,
    z: u8,
    x: u64,
    y: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    let Some((raw_bytes, content_type, is_gzip)) = read_pmtiles_zxy_tile(path, z, x, y)? else {
        return Ok(None);
    };
    if content_type != "image/webp" {
        return Ok(None);
    }
    let webp_bytes = if is_gzip {
        decompress_gzip_capped(&raw_bytes, MAX_PMTILES_GZIP_TILE_BYTES)?
    } else {
        raw_bytes
    };

    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(&webp_bytes))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let (w_u32, h_u32) = decoder.dimensions();
    let w = w_u32 as usize;
    let h = h_u32 as usize;
    if w < 2 || h < 2 || w > 2048 || h > 2048 {
        return Ok(None);
    }
    let bpp = if decoder.has_alpha() { 4usize } else { 3usize };
    let mut pixels = vec![0u8; w * h * bpp];
    decoder
        .read_image(&mut pixels)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    const G: usize = 64;
    const SIDE: usize = G + 1;
    let mut raw_grid = [0.0f32; SIDE * SIDE];
    for gy in 0..SIDE {
        let sy = (gy * (h - 1) + G / 2) / G;
        let row = sy * w;
        for gx in 0..SIDE {
            let sx = (gx * (w - 1) + G / 2) / G;
            let p = (row + sx) * bpp;
            let elev = f32::from(pixels[p]) * 256.0
                + f32::from(pixels[p + 1])
                + f32::from(pixels[p + 2]) / 256.0
                - 32768.0;
            raw_grid[gy * SIDE + gx] = elev;
        }
    }

    // Gentle 3x3 Gaussian smoothing on interior cells (preserve exact border cells so tile seams align).
    let mut out = Vec::with_capacity(SIDE * SIDE * 2);
    for gy in 0..SIDE {
        for gx in 0..SIDE {
            let idx = gy * SIDE + gx;
            let val = if gy == 0 || gy == G || gx == 0 || gx == G || raw_grid[idx] <= 0.5 {
                raw_grid[idx]
            } else {
                let s = raw_grid[idx - SIDE - 1]
                    + 2.0 * raw_grid[idx - SIDE]
                    + raw_grid[idx - SIDE + 1]
                    + 2.0 * raw_grid[idx - 1]
                    + 4.0 * raw_grid[idx]
                    + 2.0 * raw_grid[idx + 1]
                    + raw_grid[idx + SIDE - 1]
                    + 2.0 * raw_grid[idx + SIDE]
                    + raw_grid[idx + SIDE + 1];
                s / 16.0
            };
            let meters = val.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            out.extend_from_slice(&meters.to_le_bytes());
        }
    }
    Ok(Some(out))
}

struct PmtilesDirEntry {
    tile_id: u64,
    offset: u64,
    length: u32,
    run_length: u32,
}

fn read_pmtiles_zxy_tile(
    path: &Path,
    z: u8,
    x: u64,
    y: u64,
) -> std::io::Result<Option<(Vec<u8>, &'static str, bool)>> {
    use std::io::{Seek as _, SeekFrom};

    let mut file = File::open(path)?;
    let mut hdr = [0u8; PMTILES_V3_HEADER_LEN];
    file.read_exact(&mut hdr)?;
    if &hdr[0..7] != PMTILES_MAGIC || hdr[7] != PMTILES_SPEC_VERSION_3 {
        return Ok(None);
    }

    let root_dir_offset = read_u64_le(&hdr, 8);
    let root_dir_len = read_u64_le(&hdr, 16);
    let leaf_dirs_offset = read_u64_le(&hdr, 40);
    let tile_data_offset = read_u64_le(&hdr, 56);
    let internal_comp = hdr[97];
    let tile_comp = hdr[98];
    let tile_type = hdr[99];

    let max_idx = 1u64 << z;
    if x >= max_idx || y >= max_idx {
        return Ok(None);
    }
    let tile_id = pmtiles_zxy_to_id(z, x, y);

    let mut dir_off = root_dir_offset;
    let mut dir_len = root_dir_len;
    let found = 'lookup: {
        for _ in 0..3 {
            if dir_len == 0 || dir_len > 16 * 1024 * 1024 {
                break 'lookup None;
            }
            let mut raw = vec![0u8; dir_len as usize];
            file.seek(SeekFrom::Start(dir_off))?;
            file.read_exact(&mut raw)?;
            let dir_bytes = match internal_comp {
                1 => raw,
                2 => decompress_gzip_capped(&raw, MAX_PMTILES_GZIP_DIR_BYTES)?,
                _ => break 'lookup None,
            };
            let entries = decode_pmtiles_dir(&dir_bytes);
            let Some(entry) = find_pmtiles_entry(&entries, tile_id) else {
                break 'lookup None;
            };
            if entry.run_length == 0 {
                dir_off = leaf_dirs_offset.saturating_add(entry.offset);
                dir_len = u64::from(entry.length);
            } else {
                break 'lookup Some((entry.offset, entry.length));
            }
        }
        None
    };

    let Some((off, len)) = found else {
        return Ok(None);
    };
    if len == 0 || len > 16 * 1024 * 1024 {
        return Ok(None);
    }

    let mut tile_bytes = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(tile_data_offset.saturating_add(off)))?;
    file.read_exact(&mut tile_bytes)?;

    let content_type = match tile_type {
        1 => "application/vnd.mapbox-vector-tile",
        2 => "image/png",
        3 => "image/jpeg",
        4 => "image/webp",
        5 => "image/avif",
        _ => "application/octet-stream",
    };
    Ok(Some((tile_bytes, content_type, tile_comp == 2)))
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut res = 0u64;
    let mut shift = 0u32;
    while *pos < bytes.len() && shift < 64 {
        let b = bytes[*pos];
        *pos += 1;
        res |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
    }
    res
}

fn decode_pmtiles_dir(bytes: &[u8]) -> Vec<PmtilesDirEntry> {
    let mut pos = 0usize;
    let n = read_varint(bytes, &mut pos) as usize;
    if n == 0 || n > 200_000 || n > bytes.len() / 4 {
        return Vec::new();
    }
    let mut entries = Vec::with_capacity(n);
    let mut last_id = 0u64;
    for _ in 0..n {
        last_id = last_id.wrapping_add(read_varint(bytes, &mut pos));
        entries.push(PmtilesDirEntry {
            tile_id: last_id,
            offset: 0,
            length: 0,
            run_length: 0,
        });
    }
    for e in &mut entries {
        e.run_length = read_varint(bytes, &mut pos) as u32;
    }
    for e in &mut entries {
        e.length = read_varint(bytes, &mut pos) as u32;
    }
    for i in 0..n {
        let tmp = read_varint(bytes, &mut pos);
        if i > 0 && tmp == 0 {
            entries[i].offset = entries[i - 1]
                .offset
                .saturating_add(u64::from(entries[i - 1].length));
        } else {
            entries[i].offset = tmp.saturating_sub(1);
        }
    }
    entries
}

fn find_pmtiles_entry(entries: &[PmtilesDirEntry], tile_id: u64) -> Option<&PmtilesDirEntry> {
    let mut m = 0isize;
    let mut n = entries.len() as isize - 1;
    while m <= n {
        let k = (m + n) >> 1;
        let e = &entries[k as usize];
        if tile_id < e.tile_id {
            n = k - 1;
        } else if tile_id > e.tile_id {
            m = k + 1;
        } else {
            return Some(e);
        }
    }
    if n >= 0 {
        let cand = &entries[n as usize];
        if cand.run_length == 0 || tile_id.saturating_sub(cand.tile_id) < u64::from(cand.run_length)
        {
            return Some(cand);
        }
    }
    None
}

fn pmtiles_zxy_to_id(z: u8, x: u64, y: u64) -> u64 {
    if z == 0 {
        return 0;
    }
    let base = ((1u64 << (2 * u32::from(z))) - 1) / 3;
    let n = 1u64 << z;
    let mut tx = x;
    let mut ty = y;
    let mut d = 0u64;
    let mut s = n >> 1;
    while s > 0 {
        let rx = u64::from((tx & s) > 0);
        let ry = u64::from((ty & s) > 0);
        d += s * s * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                tx = n - 1 - tx;
                ty = n - 1 - ty;
            }
            std::mem::swap(&mut tx, &mut ty);
        }
        s >>= 1;
    }
    base + d
}

// ============================================================================
// Gazetteer Place Loading & Wiki Link Resolution
// ============================================================================

fn load_gazetteer_places(state: &AppState, query: &ParsedMapsQuery) -> Vec<PlaceView> {
    let mut raw_docs: Vec<(PackCatalogEntry, DocumentRecord)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    if !query.q.is_empty() {
        let hits = search::federated_search(
            &state.registry,
            &SearchParams {
                q: query.q.clone(),
                pack: None,
                taxon: None,
                doc_type: Some(DocType::Place),
                limit: MAX_PLACES,
            },
        );
        for hit in hits {
            if !seen.insert((hit.pack_id.clone(), hit.slug.clone())) {
                continue;
            }
            if let Some(entry) = state.registry.get_catalog(&hit.pack_id)
                && let Some(reader) = state.registry.get_reader(&hit.pack_id)
            {
                match reader.get_document_by_slug(&hit.slug) {
                    Ok(doc) => raw_docs.push((entry, doc)),
                    Err(err) => {
                        tracing::warn!(
                            pack_id = %hit.pack_id,
                            slug = %hit.slug,
                            error = %err,
                            "failed to load matched Place document"
                        );
                    }
                }
            }
        }
    } else {
        for entry in state.registry.list_catalog() {
            let Some(reader) = state.registry.get_reader(&entry.pack_id) else {
                continue;
            };
            for taxon in ["local/maps", "local"] {
                if raw_docs.len() >= MAX_PLACES {
                    break;
                }
                match reader.list_documents_by_taxon(taxon, MAX_PLACES, 0) {
                    Ok(docs) => {
                        for doc in docs {
                            if doc.doc_type != DocType::Place {
                                continue;
                            }
                            if seen.insert((entry.pack_id.clone(), doc.slug.clone())) {
                                raw_docs.push((entry.clone(), doc));
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            pack_id = %entry.pack_id,
                            taxon,
                            error = %err,
                            "failed to list place documents by taxon"
                        );
                    }
                }
            }
        }

        raw_docs.sort_by(|a, b| {
            a.1.title
                .to_lowercase()
                .cmp(&b.1.title.to_lowercase())
                .then_with(|| a.1.title.cmp(&b.1.title))
                .then_with(|| a.0.pack_id.cmp(&b.0.pack_id))
                .then_with(|| a.1.slug.cmp(&b.1.slug))
        });
        raw_docs.truncate(MAX_PLACES);
    }

    let all_catalog = state.registry.list_catalog();
    let q_ref = (!query.q.is_empty()).then_some(query.q.as_str());
    let mut places = Vec::with_capacity(raw_docs.len());

    for (entry, doc) in raw_docs {
        let Some(meta) = parse_place_metadata(doc.metadata_json.as_deref()) else {
            continue;
        };
        let (Some(lat), Some(lon)) = (meta.lat, meta.lon) else {
            continue;
        };
        if !is_valid_coords(lat, lon) {
            continue;
        }

        let is_selected = query
            .place
            .as_deref()
            .is_some_and(|sel| sel.eq_ignore_ascii_case(&doc.slug));
        let wiki_links = find_wiki_links_for_place(
            state,
            &all_catalog,
            &entry.pack_id,
            &doc.slug,
            &doc.title,
            meta.wiki_slug.as_deref(),
        );
        let read_href = format!("/read/{}/{}", entry.pack_id, doc.slug);
        let map_href = build_maps_href(lat, lon, DEFAULT_PLACE_ZOOM, q_ref, Some(&doc.slug));
        let feature_label = meta
            .feature_class
            .as_deref()
            .map(|fc| feature_class_label(fc).to_owned());
        let elevation_label = meta.elevation_m.map(|m| format!("{m} m"));

        places.push(PlaceView {
            pack_id: entry.pack_id.clone(),
            pack_title: entry.meta.title.clone(),
            slug: doc.slug,
            title: doc.title,
            lat,
            lon,
            coords_label: format!("{lat:.5}, {lon:.5}"),
            elevation_m: meta.elevation_m,
            elevation_label,
            country: meta.country,
            feature_class: meta.feature_class,
            feature_label,
            population: meta.population,
            map_id: meta.map_id,
            summary: doc.summary.unwrap_or_default(),
            read_href,
            map_href,
            is_selected,
            wiki_links,
        });
    }

    places
}

fn parse_place_metadata(raw: Option<&str>) -> Option<PlaceMetadata> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// Resolves direct `O(log N)` slug lookups across local wiki articles and cataloged packs
/// via the bounded LRU reader pool without running any FTS5 fan-out queries.
fn find_wiki_links_for_place(
    state: &AppState,
    catalog: &[PackCatalogEntry],
    place_pack_id: &str,
    place_slug: &str,
    place_title: &str,
    wiki_slug: Option<&str>,
) -> Vec<WikiLinkView> {
    let mut links: Vec<WikiLinkView> = Vec::new();
    let mut seen_hrefs: HashSet<String> = HashSet::new();

    let candidates = build_place_slug_candidates(wiki_slug, place_title);
    if candidates.is_empty() {
        return links;
    }

    for cand in &candidates {
        if links.len() >= MAX_WIKI_LINKS_PER_PLACE {
            return links;
        }
        if let Ok(Some(local_doc)) = state.library.get_wiki_article(cand) {
            let href = format!("/wiki/{}", local_doc.article.slug);
            if seen_hrefs.insert(href.clone()) {
                links.push(WikiLinkView {
                    title: local_doc.article.title,
                    href,
                    source: "Field Notes".to_owned(),
                });
            }
        }
    }

    for entry in catalog {
        if links.len() >= MAX_WIKI_LINKS_PER_PLACE {
            return links;
        }
        let Some(reader) = state.registry.get_reader(&entry.pack_id) else {
            continue;
        };
        for cand in &candidates {
            if let Ok(doc) = reader.get_document_by_slug(cand) {
                if doc.doc_type == DocType::Place
                    || (entry.pack_id == place_pack_id && doc.slug == place_slug)
                {
                    continue;
                }
                let href = match doc.doc_type {
                    DocType::Video => format!("/video/{}/{}", entry.pack_id, doc.slug),
                    _ => format!("/read/{}/{}", entry.pack_id, doc.slug),
                };
                if seen_hrefs.insert(href.clone()) {
                    links.push(WikiLinkView {
                        title: doc.title,
                        href,
                        source: entry.meta.title.clone(),
                    });
                    break;
                }
            }
        }
    }

    links
}

fn build_place_slug_candidates(wiki_slug: Option<&str>, place_title: &str) -> Vec<String> {
    let mut candidates = Vec::with_capacity(6);
    let mut push_unique = |val: String| {
        if !val.is_empty() && !candidates.contains(&val) {
            candidates.push(val);
        }
    };

    if let Some(raw_slug) = wiki_slug.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(raw_slug.to_owned());
        let lower = raw_slug.to_ascii_lowercase();
        push_unique(lower.clone());
        push_unique(raw_slug.replace('_', "-"));
        push_unique(lower.replace('_', "-"));
        push_unique(raw_slug.replace('-', "_"));
        push_unique(lower.replace('-', "_"));
        push_unique(slugify_wiki_title(raw_slug));
    } else {
        let slugified = slugify_wiki_title(place_title);
        push_unique(slugified.clone());
        push_unique(slugified.replace('-', "_"));
    }

    candidates
}

// ============================================================================
// Viewport Projection, Graticule & SVG Helpers
// ============================================================================

fn compute_viewport(
    query: &ParsedMapsQuery,
    places: &[PlaceView],
    maps: &[DiscoveredMap],
) -> Viewport {
    let explicit_coords = query.lat.zip(query.lon);
    let selected_place = places.iter().find(|p| p.is_selected);

    // 1. Explicit coordinates or zoom derive the viewport directly from zoom.
    if explicit_coords.is_some() || query.z.is_some() {
        let (center_lat, center_lon) = if let Some((lat, lon)) = explicit_coords {
            (lat, lon)
        } else if let Some(p) = selected_place {
            (p.lat, p.lon)
        } else if let Some(first) = places.first() {
            (first.lat, first.lon)
        } else if let Some(first_map) = maps.first() {
            (first_map.header.center_lat, first_map.header.center_lon)
        } else {
            (0.0, 0.0)
        };
        let zoom = query
            .z
            .or_else(|| selected_place.map(|_| DEFAULT_PLACE_ZOOM))
            .or_else(|| maps.first().map(|m| m.header.center_zoom.min(18)))
            .unwrap_or(if places.is_empty() { 2 } else { 10 });
        return viewport_from_center_and_zoom(center_lat, center_lon, zoom);
    }

    // 2. Selected place (?place=<slug>) without explicit lat/lon/z centers on that place.
    if let Some(p) = selected_place {
        return viewport_from_center_and_zoom(p.lat, p.lon, DEFAULT_PLACE_ZOOM);
    }

    // 3. Multiple matched places: auto-fit bounding box and anchor center at its midpoint.
    if places.len() >= 2 {
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        for p in places {
            min_lat = min_lat.min(p.lat);
            max_lat = max_lat.max(p.lat);
            min_lon = min_lon.min(p.lon);
            max_lon = max_lon.max(p.lon);
        }
        let mid_lat = (min_lat + max_lat) * 0.5;
        let mid_lon = (min_lon + max_lon) * 0.5;
        let raw_lon_span = (max_lon - min_lon).max(0.08);
        let raw_lat_span = (max_lat - min_lat).max(0.05);
        let aspect = SVG_PLOT_H / SVG_PLOT_W;
        let cos_lat = mid_lat.to_radians().cos().abs().max(0.25);

        let mut lon_span = (raw_lon_span * 1.35).max((raw_lat_span * 1.35) / (aspect * cos_lat));
        lon_span = lon_span.clamp(0.08, 360.0);
        let lat_span = (lon_span * aspect * cos_lat).clamp(0.05, 170.0);

        let est_zoom = ((360.0 / lon_span).log2().round() as i32).clamp(1, 16) as u8;
        let half_lon = lon_span * 0.5;
        let half_lat = lat_span * 0.5;

        let vp_min_lon = (mid_lon - half_lon).clamp(-180.0, 180.0);
        let vp_max_lon = (mid_lon + half_lon).clamp(-180.0, 180.0);
        let vp_min_lat = (mid_lat - half_lat).clamp(-90.0, 90.0);
        let vp_max_lat = (mid_lat + half_lat).clamp(-90.0, 90.0);

        return Viewport {
            center_lat: (vp_min_lat + vp_max_lat) * 0.5,
            center_lon: (vp_min_lon + vp_max_lon) * 0.5,
            zoom: est_zoom,
            min_lon: vp_min_lon,
            max_lon: vp_max_lon,
            min_lat: vp_min_lat,
            max_lat: vp_max_lat,
        };
    }

    // 4. Single matched place.
    if let Some(first) = places.first() {
        let zoom = maps
            .first()
            .map(|m| m.header.center_zoom.clamp(6, 14))
            .unwrap_or(10);
        return viewport_from_center_and_zoom(first.lat, first.lon, zoom);
    }

    // 5. Mounted PMTiles archive fallback: midpoint-anchor the archive bbox.
    if let Some(first_map) = maps.first() {
        let h = &first_map.header;
        if h.max_lon > h.min_lon && h.max_lat > h.min_lat {
            let pad_lon = ((h.max_lon - h.min_lon) * 0.1).max(0.05);
            let pad_lat = ((h.max_lat - h.min_lat) * 0.1).max(0.05);
            let vp_min_lon = (h.min_lon - pad_lon).clamp(-180.0, 180.0);
            let vp_max_lon = (h.max_lon + pad_lon).clamp(-180.0, 180.0);
            let vp_min_lat = (h.min_lat - pad_lat).clamp(-90.0, 90.0);
            let vp_max_lat = (h.max_lat + pad_lat).clamp(-90.0, 90.0);
            return Viewport {
                center_lat: (vp_min_lat + vp_max_lat) * 0.5,
                center_lon: (vp_min_lon + vp_max_lon) * 0.5,
                zoom: h.center_zoom.min(18),
                min_lon: vp_min_lon,
                max_lon: vp_max_lon,
                min_lat: vp_min_lat,
                max_lat: vp_max_lat,
            };
        }
        return viewport_from_center_and_zoom(h.center_lat, h.center_lon, h.center_zoom.min(18));
    }

    Viewport {
        center_lat: 0.0,
        center_lon: 0.0,
        zoom: 1,
        min_lon: -180.0,
        max_lon: 180.0,
        min_lat: -85.0,
        max_lat: 85.0,
    }
}

fn viewport_from_center_and_zoom(center_lat: f64, center_lon: f64, zoom: u8) -> Viewport {
    let lon_span = (360.0 / 2.0_f64.powi(i32::from(zoom))).clamp(0.015, 360.0);
    let aspect = SVG_PLOT_H / SVG_PLOT_W;
    let cos_lat = center_lat.to_radians().cos().abs().max(0.25);
    let lat_span = (lon_span * aspect * cos_lat).clamp(0.01, 170.0);

    let mut min_lon = center_lon - lon_span * 0.5;
    let mut max_lon = center_lon + lon_span * 0.5;
    if min_lon < -180.0 {
        let shift = -180.0 - min_lon;
        min_lon = -180.0;
        max_lon = (max_lon + shift).min(180.0);
    } else if max_lon > 180.0 {
        let shift = max_lon - 180.0;
        max_lon = 180.0;
        min_lon = (min_lon - shift).max(-180.0);
    }

    let mut min_lat = center_lat - lat_span * 0.5;
    let mut max_lat = center_lat + lat_span * 0.5;
    if min_lat < -90.0 {
        let shift = -90.0 - min_lat;
        min_lat = -90.0;
        max_lat = (max_lat + shift).min(90.0);
    } else if max_lat > 90.0 {
        let shift = max_lat - 90.0;
        max_lat = 90.0;
        min_lat = (min_lat - shift).max(-90.0);
    }

    if (max_lon - min_lon).abs() < 1e-6 {
        min_lon = (center_lon - 0.01).max(-180.0);
        max_lon = (center_lon + 0.01).min(180.0);
    }
    if (max_lat - min_lat).abs() < 1e-6 {
        min_lat = (center_lat - 0.01).max(-90.0);
        max_lat = (center_lat + 0.01).min(90.0);
    }

    Viewport {
        center_lat,
        center_lon,
        zoom,
        min_lon,
        max_lon,
        min_lat,
        max_lat,
    }
}

fn project_to_svg(lat: f64, lon: f64, vp: Viewport) -> (f64, f64) {
    let lon_span = (vp.max_lon - vp.min_lon).max(1e-6);
    let lat_span = (vp.max_lat - vp.min_lat).max(1e-6);
    let x = SVG_PLOT_X + ((lon - vp.min_lon) / lon_span) * SVG_PLOT_W;
    let y = SVG_PLOT_Y + ((vp.max_lat - lat) / lat_span) * SVG_PLOT_H;
    (
        x.clamp(SVG_PLOT_X, SVG_PLOT_X + SVG_PLOT_W),
        y.clamp(SVG_PLOT_Y, SVG_PLOT_Y + SVG_PLOT_H),
    )
}

fn build_graticule(vp: Viewport) -> (Vec<GraticuleLine>, Vec<GraticuleLine>) {
    let lon_step = nice_degree_step((vp.max_lon - vp.min_lon) / 6.0);
    let lat_step = nice_degree_step((vp.max_lat - vp.min_lat) / 5.0);

    let mut lon_lines = Vec::new();
    let start_lon = (vp.min_lon / lon_step).ceil() * lon_step;
    let mut lon = start_lon;
    let mut guard = 0usize;
    while lon <= vp.max_lon + 1e-9 && guard < 16 {
        let (x, _) = project_to_svg(vp.center_lat, lon, vp);
        if (SVG_PLOT_X + 6.0..=SVG_PLOT_X + SVG_PLOT_W - 6.0).contains(&x) {
            lon_lines.push(GraticuleLine {
                pos: format!("{x:.1}"),
                label_y: String::new(),
                label: format_degree_label(lon, true, lon_step),
            });
        }
        lon += lon_step;
        guard += 1;
    }

    let mut lat_lines = Vec::new();
    let start_lat = (vp.min_lat / lat_step).ceil() * lat_step;
    let mut lat = start_lat;
    guard = 0;
    while lat <= vp.max_lat + 1e-9 && guard < 16 {
        let (_, y) = project_to_svg(lat, vp.center_lon, vp);
        if (SVG_PLOT_Y + 6.0..=SVG_PLOT_Y + SVG_PLOT_H - 6.0).contains(&y) {
            lat_lines.push(GraticuleLine {
                pos: format!("{y:.1}"),
                label_y: format!("{:.1}", y + 3.5),
                label: format_degree_label(lat, false, lat_step),
            });
        }
        lat += lat_step;
        guard += 1;
    }

    (lon_lines, lat_lines)
}

fn nice_degree_step(raw: f64) -> f64 {
    const STEPS: &[f64] = &[
        0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0,
    ];
    for &step in STEPS {
        if step >= raw {
            return step;
        }
    }
    60.0
}

fn format_degree_label(val: f64, is_lon: bool, step: f64) -> String {
    let hemi = if is_lon {
        if val >= 0.0 { "E" } else { "W" }
    } else if val >= 0.0 {
        "N"
    } else {
        "S"
    };
    let abs = val.abs();
    if step < 0.05 {
        format!("{abs:.3}°{hemi}")
    } else if step < 0.5 {
        format!("{abs:.2}°{hemi}")
    } else if step < 1.0 {
        format!("{abs:.1}°{hemi}")
    } else {
        format!("{abs:.0}°{hemi}")
    }
}

fn build_archive_boxes(maps: &[DiscoveredMap], vp: Viewport) -> Vec<ArchiveBoxSvg> {
    let mut boxes = Vec::new();
    for m in maps {
        let h = &m.header;
        if h.max_lon <= h.min_lon || h.max_lat <= h.min_lat {
            continue;
        }
        // Check intersection with current viewport.
        if h.max_lon < vp.min_lon
            || h.min_lon > vp.max_lon
            || h.max_lat < vp.min_lat
            || h.min_lat > vp.max_lat
        {
            continue;
        }
        let (x1, y1) = project_to_svg(h.max_lat.min(vp.max_lat), h.min_lon.max(vp.min_lon), vp);
        let (x2, y2) = project_to_svg(h.min_lat.max(vp.min_lat), h.max_lon.min(vp.max_lon), vp);
        let width = (x2 - x1).max(2.0);
        let height = (y2 - y1).max(2.0);
        boxes.push(ArchiveBoxSvg {
            map_id: m.map_id.clone(),
            x: format!("{x1:.1}"),
            y: format!("{y1:.1}"),
            width: format!("{width:.1}"),
            height: format!("{height:.1}"),
            label_x: format!("{:.1}", (x1 + 6.0).min(SVG_PLOT_X + SVG_PLOT_W - 70.0)),
            label_y: format!("{:.1}", (y1 + 14.0).min(SVG_PLOT_Y + SVG_PLOT_H - 6.0)),
        });
    }
    boxes
}

fn build_svg_pins(places: &[PlaceView], vp: Viewport) -> Vec<PinSvg> {
    let mut pins = Vec::new();
    let mut labeled = 0usize;

    for place in places {
        if place.lon < vp.min_lon
            || place.lon > vp.max_lon
            || place.lat < vp.min_lat
            || place.lat > vp.max_lat
        {
            continue;
        }
        let (x, y) = project_to_svg(place.lat, place.lon, vp);
        let show_label = place.is_selected || labeled < MAX_PIN_LABELS;
        if show_label {
            labeled += 1;
        }
        let label_x = if x > SVG_PLOT_X + SVG_PLOT_W - 140.0 {
            (x - 100.0).max(SVG_PLOT_X + 6.0)
        } else {
            x + 9.0
        };
        let label_y = (y - 6.0).clamp(SVG_PLOT_Y + 14.0, SVG_PLOT_Y + SVG_PLOT_H - 6.0);

        pins.push(PinSvg {
            title: place.title.clone(),
            short_title: truncate_chars(&place.title, 22),
            lat: format!("{:.5}", place.lat),
            lon: format!("{:.5}", place.lon),
            coords_label: place.coords_label.clone(),
            elevation_label: place.elevation_label.clone(),
            map_href: place.map_href.clone(),
            x: format!("{x:.1}"),
            y: format!("{y:.1}"),
            label_x: format!("{label_x:.1}"),
            label_y: format!("{label_y:.1}"),
            is_selected: place.is_selected,
            show_label,
        });
    }

    pins
}

fn compute_scale_bar(vp: Viewport) -> (f64, String) {
    let meters_per_deg_lon = 111_320.0 * vp.center_lat.to_radians().cos().abs().max(0.1);
    let meters_per_px = ((vp.max_lon - vp.min_lon) * meters_per_deg_lon) / SVG_PLOT_W;
    if !meters_per_px.is_finite() || meters_per_px <= 0.0 {
        return (80.0, "10 km".to_owned());
    }

    let target_m = meters_per_px * 90.0;
    let nice_m = nice_metric_distance(target_m);
    let px = (nice_m / meters_per_px).clamp(36.0, 114.0);
    let label = if nice_m >= 1000.0 {
        format!("{:.0} km", nice_m / 1000.0)
    } else {
        format!("{nice_m:.0} m")
    };
    (px, label)
}

fn nice_metric_distance(raw_m: f64) -> f64 {
    const CANDIDATES: &[f64] = &[
        50.0,
        100.0,
        200.0,
        500.0,
        1_000.0,
        2_000.0,
        5_000.0,
        10_000.0,
        20_000.0,
        50_000.0,
        100_000.0,
        200_000.0,
        500_000.0,
        1_000_000.0,
        2_000_000.0,
        5_000_000.0,
    ];
    for &c in CANDIDATES {
        if c >= raw_m {
            return c;
        }
    }
    5_000_000.0
}

// ============================================================================
// Low-level Helpers
// ============================================================================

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

fn validate_lat(field: &str, value: f64) -> Result<(), String> {
    if !value.is_finite() || !(-90.0..=90.0).contains(&value) {
        return Err(format!("PMTiles {field} out of range [-90, 90]: {value}"));
    }
    Ok(())
}

fn validate_lon(field: &str, value: f64) -> Result<(), String> {
    if !value.is_finite() || !(-180.0..=180.0).contains(&value) {
        return Err(format!("PMTiles {field} out of range [-180, 180]: {value}"));
    }
    Ok(())
}

fn is_valid_coords(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

fn tile_type_name(code: u8) -> &'static str {
    match code {
        1 => "MVT Vector",
        2 => "PNG Raster",
        3 => "JPEG Raster",
        4 => "WebP Raster",
        5 => "AVIF Raster",
        _ => "Unknown",
    }
}

fn tile_compression_name(code: u8) -> &'static str {
    match code {
        1 => "None",
        2 => "Gzip",
        3 => "Brotli",
        4 => "Zstd",
        _ => "Unknown",
    }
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

fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.1} GB", b / GB)
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn build_maps_href(lat: f64, lon: f64, z: u8, q: Option<&str>, place: Option<&str>) -> String {
    let mut out = String::with_capacity(64);
    let _ = write!(out, "/maps?lat={lat:.5}&lon={lon:.5}&z={z}");
    if let Some(slug) = place.filter(|s| !s.is_empty()) {
        let _ = write!(out, "&place={}", percent_encode(slug));
    }
    if let Some(query) = q.filter(|s| !s.is_empty()) {
        let _ = write!(out, "&q={}", percent_encode(query));
    }
    out
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push_str("%20"),
            b => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::config::Config;
    use pergamon_core::library::LibraryDb;
    use pergamon_core::pack::types::{ContentFormat, DocumentInput, MediaTier, PackMetaInput};
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::registry::PackRegistry;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("pergamon_maps_routes_{name}_{pid}_{seq}"));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_synthetic_pmtiles_header(
        min_zoom: u8,
        max_zoom: u8,
        min_lon: f64,
        min_lat: f64,
        max_lon: f64,
        max_lat: f64,
        center_zoom: u8,
        center_lon: f64,
        center_lat: f64,
        addressed_tiles: u64,
    ) -> [u8; PMTILES_V3_HEADER_LEN] {
        let mut buf = [0u8; PMTILES_V3_HEADER_LEN];
        buf[0..7].copy_from_slice(PMTILES_MAGIC);
        buf[7] = PMTILES_SPEC_VERSION_3;
        buf[8..16].copy_from_slice(&(PMTILES_V3_HEADER_LEN as u64).to_le_bytes());
        buf[72..80].copy_from_slice(&addressed_tiles.to_le_bytes());
        buf[80..88].copy_from_slice(&addressed_tiles.to_le_bytes());
        buf[88..96].copy_from_slice(&addressed_tiles.to_le_bytes());
        buf[97] = 1; // internal compression = None
        buf[98] = 2; // tile compression = Gzip
        buf[99] = 1; // tile type = MVT
        buf[100] = min_zoom;
        buf[101] = max_zoom;
        buf[102..106].copy_from_slice(&((min_lon * E7_SCALE).round() as i32).to_le_bytes());
        buf[106..110].copy_from_slice(&((min_lat * E7_SCALE).round() as i32).to_le_bytes());
        buf[110..114].copy_from_slice(&((max_lon * E7_SCALE).round() as i32).to_le_bytes());
        buf[114..118].copy_from_slice(&((max_lat * E7_SCALE).round() as i32).to_le_bytes());
        buf[118] = center_zoom;
        buf[119..123].copy_from_slice(&((center_lon * E7_SCALE).round() as i32).to_le_bytes());
        buf[123..127].copy_from_slice(&((center_lat * E7_SCALE).round() as i32).to_le_bytes());
        buf
    }

    struct HttpResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl HttpResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        fn body_str(&self) -> &str {
            std::str::from_utf8(&self.body).expect("utf-8 response body")
        }
    }

    async fn send_http(addr: SocketAddr, request: &str) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect to server");
        let wire_request = if request.to_ascii_lowercase().contains("\r\nconnection:") {
            request.to_owned()
        } else {
            request.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1)
        };
        stream
            .write_all(wire_request.as_bytes())
            .await
            .expect("write request");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read response");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header terminator");
        let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
        let raw_body = &buf[split_pos + 4..];

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let headers: Vec<(String, String)> = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            })
            .collect();

        let is_chunked = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        });
        let body = if is_chunked {
            decode_chunked_body(raw_body)
        } else {
            raw_body.to_vec()
        };

        HttpResponse {
            status,
            headers,
            body,
        }
    }

    fn decode_chunked_body(mut data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
            let size_hex = std::str::from_utf8(&data[..pos])
                .expect("chunk size utf8")
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let size = usize::from_str_radix(size_hex, 16).expect("valid chunk size hex");
            data = &data[pos + 2..];
            if size == 0 {
                break;
            }
            out.extend_from_slice(&data[..size]);
            data = &data[size + 2..];
        }
        out
    }

    fn write_gazetteer_and_wiki_packs(packs_dir: &Path) {
        let cfg = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };

        // 1. Gazetteer pack with DocType::Place records.
        let gaz_meta = PackMetaInput {
            pack_id: "alpine-gazetteer".to_owned(),
            title: "Alpine Offline Gazetteer".to_owned(),
            description: "Synthetic mountain gazetteer".to_owned(),
            source_url: "https://example.org/alpine".to_owned(),
            license: "ODbL-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut gaz_writer = PackWriter::create(
            &packs_dir.join("01-alpine-gazetteer.perg"),
            gaz_meta,
            cfg.clone(),
        )
        .expect("create gazetteer pack");

        let alpine_meta = json!({
            "lat": 45.9763,
            "lon": 7.6586,
            "elevation_m": 4478,
            "country": "CH",
            "feature_class": "T",
            "map_id": "alps-topo",
            "wiki_slug": "Matterhorn"
        });
        gaz_writer.add_document(DocumentInput {
            slug: "alpine-matterhorn".to_owned(),
            parent_slug: None,
            doc_type: DocType::Place,
            title: "Alpine Matterhorn Peak".to_owned(),
            subtitle: Some("Mountain / Terrain (T) · CH".to_owned()),
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: Some("Iconic pyramidal peak in the Pennine Alps.".to_owned()),
            content_format: ContentFormat::Html,
            body: b"<article><h1>Alpine Matterhorn Peak</h1></article>".to_vec(),
            plain_text: "Alpine Matterhorn Peak Pennine Alps 4478 m elevation".to_owned(),
            toc_json: None,
            metadata_json: Some(alpine_meta.to_string()),
            word_count: 8,
            taxonomy: vec!["local".to_owned(), "local/maps".to_owned()],
        });

        let zermatt_meta = json!({
            "lat": 46.0207,
            "lon": 7.7491,
            "elevation_m": 1608,
            "country": "CH",
            "feature_class": "P",
            "population": 5800,
            "map_id": "alps-topo",
            "wiki_slug": "zermatt-valley"
        });
        gaz_writer.add_document(DocumentInput {
            slug: "zermatt".to_owned(),
            parent_slug: None,
            doc_type: DocType::Place,
            title: "Zermatt".to_owned(),
            subtitle: Some("Populated Place (P) · CH".to_owned()),
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: Some("Mountain village in Valais below the Matterhorn.".to_owned()),
            content_format: ContentFormat::Html,
            body: b"<article><h1>Zermatt</h1></article>".to_vec(),
            plain_text: "Zermatt Valais mountain village Switzerland".to_owned(),
            toc_json: None,
            metadata_json: Some(zermatt_meta.to_string()),
            word_count: 6,
            taxonomy: vec!["local".to_owned(), "local/maps".to_owned()],
        });
        gaz_writer.finish().expect("finish gazetteer pack");

        // 2. Companion Wikipedia-style pack with an encyclopedia article matching `Matterhorn`.
        let wiki_pack_meta = PackMetaInput {
            pack_id: "wikipedia-mini".to_owned(),
            title: "Offline Wikipedia Mini".to_owned(),
            description: "Synthetic encyclopedia pack".to_owned(),
            source_url: "https://example.org/wiki".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut wiki_writer =
            PackWriter::create(&packs_dir.join("02-wiki.perg"), wiki_pack_meta, cfg)
                .expect("create wiki pack");
        wiki_writer.add_document(DocumentInput {
            slug: "matterhorn".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Matterhorn".to_owned(),
            subtitle: None,
            author: Some("Encyclopedia Editors".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some(
                "The Matterhorn is a mountain of the Alps straddling Switzerland and Italy."
                    .to_owned(),
            ),
            content_format: ContentFormat::Html,
            body: b"<p>The Matterhorn rises to 4,478 metres in the Pennine Alps.</p>".to_vec(),
            plain_text: "Matterhorn mountain Alps Switzerland Italy 4478 metres".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 10,
            taxonomy: vec!["reference".to_owned()],
        });
        wiki_writer.finish().expect("finish wiki pack");
    }

    async fn spawn_maps_test_server(
        packs_dir: &Path,
        library: LibraryDb,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = packs_dir.to_path_buf();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);

        let registry = PackRegistry::new(&cfg).expect("create registry");
        let state = Arc::new(AppState {
            keeper: Arc::new(crate::keeper::client::KeeperClient::from_config(&cfg)),
            config: cfg,
            registry,
            library: Arc::new(library),
        });
        let app = router().with_state(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    #[test]
    fn pmtiles_v3_header_parsing_validates_fields_and_rejects_corrupt() {
        let hdr_bytes = build_synthetic_pmtiles_header(
            2, 14, 5.9559, 45.8179, 10.4921, 47.8084, 9, 7.6586, 45.9763, 4096,
        );
        let parsed = parse_pmtiles_v3_header(&hdr_bytes).expect("valid header");
        assert_eq!(parsed.spec_version, 3);
        assert_eq!(parsed.tile_type, 1);
        assert_eq!(parsed.tile_compression, 2);
        assert_eq!(parsed.min_zoom, 2);
        assert_eq!(parsed.max_zoom, 14);
        assert_eq!(parsed.center_zoom, 9);
        assert_eq!(parsed.addressed_tiles_count, 4096);
        assert!((parsed.min_lon - 5.9559).abs() < 1e-6);
        assert!((parsed.max_lat - 47.8084).abs() < 1e-6);
        assert!((parsed.center_lat - 45.9763).abs() < 1e-6);

        // Too short
        assert!(parse_pmtiles_v3_header(&hdr_bytes[..64]).is_err());

        // Bad magic
        let mut bad_magic = hdr_bytes;
        bad_magic[0..7].copy_from_slice(b"Invalid");
        assert!(parse_pmtiles_v3_header(&bad_magic).is_err());

        // Bad version
        let mut bad_ver = hdr_bytes;
        bad_ver[7] = 2;
        assert!(parse_pmtiles_v3_header(&bad_ver).is_err());

        // Invalid zoom order
        let mut bad_zoom = hdr_bytes;
        bad_zoom[100] = 15;
        bad_zoom[101] = 10;
        assert!(parse_pmtiles_v3_header(&bad_zoom).is_err());

        // Out-of-range latitude
        let bad_lat =
            build_synthetic_pmtiles_header(0, 10, -10.0, -95.0, 10.0, 10.0, 5, 0.0, 0.0, 1);
        assert!(parse_pmtiles_v3_header(&bad_lat).is_err());
    }

    #[test]
    fn http_range_parser_handles_standard_and_edge_cases() {
        assert_eq!(parse_http_range("bytes=0-126", 1024), Some((0, 126)));
        assert_eq!(parse_http_range("BYTES=100-199", 1024), Some((100, 199)));
        assert_eq!(parse_http_range("bytes=500-", 1024), Some((500, 1023)));
        assert_eq!(parse_http_range("bytes=-100", 1024), Some((924, 1023)));
        assert_eq!(parse_http_range("bytes=-5000", 1024), Some((0, 1023)));
        // End beyond EOF clamps to total_len - 1 per RFC 9110.
        assert_eq!(
            parse_http_range("bytes=1000-5000", 1024),
            Some((1000, 1023))
        );

        // Unsatisfiable / invalid ranges (including non-ASCII inputs that cross byte index 6)
        assert!(parse_http_range("bytes=1024-2000", 1024).is_none());
        assert!(parse_http_range("bytes=200-100", 1024).is_none());
        assert!(parse_http_range("bytes=-0", 1024).is_none());
        assert!(parse_http_range("bytes=-", 1024).is_none());
        assert!(parse_http_range("bytes=0-10, 20-30", 1024).is_none());
        assert!(parse_http_range("items=0-10", 1024).is_none());
        assert!(parse_http_range("bytes=0-0", 0).is_none());
        assert!(parse_http_range("a€€", 1024).is_none());
        assert!(parse_http_range("🦀🦀", 1024).is_none());
        assert!(parse_http_range("bytes=🦀-10", 1024).is_none());
    }

    #[test]
    fn map_id_validation_blocks_path_traversal() {
        assert!(is_valid_map_id("alps-topo"));
        assert!(is_valid_map_id("world_z0_z6"));
        assert!(is_valid_map_id("Map123"));

        assert!(!is_valid_map_id(""));
        assert!(!is_valid_map_id(".."));
        assert!(!is_valid_map_id("../secret"));
        assert!(!is_valid_map_id("foo/bar"));
        assert!(!is_valid_map_id("foo\\bar"));
        assert!(!is_valid_map_id("alps.perg-map"));
        assert!(!is_valid_map_id("has space"));
    }

    #[test]
    fn discover_pmtiles_skips_corrupt_files_gracefully() {
        let guard = TempDirGuard::new("discover");
        let valid_hdr =
            build_synthetic_pmtiles_header(0, 12, 5.95, 45.81, 10.50, 47.81, 8, 8.22, 46.81, 321);
        let mut valid_bytes = valid_hdr.to_vec();
        valid_bytes.extend_from_slice(b"tile-directory-and-data");
        fs::write(guard.path.join("alps-topo.perg-map"), &valid_bytes).expect("write valid map");
        fs::write(guard.path.join("corrupt-map.pmtiles"), b"not-a-pmtiles").expect("write corrupt");

        let maps = discover_pmtiles(&guard.path);
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].map_id, "alps-topo");
        assert_eq!(maps[0].header.min_zoom, 0);
        assert_eq!(maps[0].header.max_zoom, 12);
        assert_eq!(maps[0].header.addressed_tiles_count, 321);

        // Corrupt `.perg-map` must not shadow a valid `.pmtiles` with the same stem.
        fs::write(guard.path.join("fallback.perg-map"), b"corrupt-header")
            .expect("write corrupt perg-map");
        fs::write(guard.path.join("fallback.pmtiles"), &valid_bytes).expect("write valid pmtiles");
        assert_eq!(
            resolve_map_file_path(&guard.path, "fallback"),
            Some(guard.path.join("fallback.pmtiles"))
        );
        assert_eq!(resolve_map_file_path(&guard.path, "corrupt-map"), None);
    }

    #[test]
    fn compute_viewport_centers_midpoints_and_respects_selected_place() {
        let make_place = |slug: &str, lat: f64, lon: f64, is_selected: bool| PlaceView {
            pack_id: "gaz".to_owned(),
            pack_title: "Gazetteer".to_owned(),
            slug: slug.to_owned(),
            title: slug.to_owned(),
            lat,
            lon,
            coords_label: format!("{lat:.5}, {lon:.5}"),
            elevation_m: None,
            elevation_label: None,
            country: None,
            feature_class: None,
            feature_label: None,
            population: None,
            map_id: None,
            summary: String::new(),
            read_href: format!("/read/gaz/{slug}"),
            map_href: format!("/maps?place={slug}"),
            is_selected,
            wiki_links: Vec::new(),
        };

        // 1. Multi-place auto-fit anchors center at the bounding-box midpoint, not places[0].
        let places = vec![
            make_place("south", 40.0, 10.0, false),
            make_place("north", 44.0, 14.0, false),
        ];
        let vp_multi = compute_viewport(&ParsedMapsQuery::default(), &places, &[]);
        assert!((vp_multi.center_lat - 42.0).abs() < 1e-6);
        assert!((vp_multi.center_lon - 12.0).abs() < 1e-6);

        // 2. Selected place without explicit lat/lon/z centers directly on that place at DEFAULT_PLACE_ZOOM.
        let places_with_sel = vec![
            make_place("south", 40.0, 10.0, false),
            make_place("north", 44.0, 14.0, true),
        ];
        let vp_sel = compute_viewport(
            &ParsedMapsQuery {
                place: Some("north".to_owned()),
                ..Default::default()
            },
            &places_with_sel,
            &[],
        );
        assert_eq!(vp_sel.zoom, DEFAULT_PLACE_ZOOM);
        assert!((vp_sel.center_lat - 44.0).abs() < 1e-6);
        assert!((vp_sel.center_lon - 14.0).abs() < 1e-6);

        // 3. Archive bbox fallback is midpoint-anchored rather than off-center.
        let hdr = parse_pmtiles_v3_header(&build_synthetic_pmtiles_header(
            2, 12, 6.0, 46.0, 10.0, 48.0, 8, 6.2, 46.1, 10,
        ))
        .expect("valid header");
        let map = DiscoveredMap {
            map_id: "region".to_owned(),
            file_name: "region.perg-map".to_owned(),
            tile_url: "/maps/tiles/region".to_owned(),
            size_bytes: 127,
            size_human: "127 B".to_owned(),
            tile_type_label: "MVT Vector".to_owned(),
            compression_label: "Gzip".to_owned(),
            header: hdr,
        };
        let vp_archive = compute_viewport(&ParsedMapsQuery::default(), &[], &[map]);
        assert!((vp_archive.center_lat - 47.0).abs() < 1e-6);
        assert!((vp_archive.center_lon - 8.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn end_to_end_maps_viewer_gazetteer_and_pmtiles_range_serving() {
        let guard = TempDirGuard::new("e2e");
        write_gazetteer_and_wiki_packs(&guard.path);

        // Create a valid synthetic .perg-map archive larger than 64 KiB so multi-chunk streaming is exercised.
        let header_bytes = build_synthetic_pmtiles_header(
            1, 14, 5.9559, 45.8179, 10.4921, 47.8084, 9, 7.6586, 45.9763, 2048,
        );
        let mut map_bytes = Vec::with_capacity(PMTILES_V3_HEADER_LEN + 80_000);
        map_bytes.extend_from_slice(&header_bytes);
        for i in 0..80_000u32 {
            map_bytes.push((i % 251) as u8);
        }
        fs::write(guard.path.join("alps-topo.perg-map"), &map_bytes).expect("write perg-map");
        // Also add a corrupt file to ensure it is gracefully skipped.
        fs::write(guard.path.join("broken.pmtiles"), b"garbage").expect("write broken");

        let library = LibraryDb::open_in_memory().expect("open library");
        library
            .create_wiki_article(
                "Zermatt Valley Field Notes",
                Some("zermatt-valley"),
                "Local shelter and water cache notes near Zermatt.",
                "Ada",
                &["local/maps".to_owned()],
                "Initial field note",
            )
            .expect("create local wiki article");

        let (addr, handle) = spawn_maps_test_server(&guard.path, library).await;

        // 1. GET /maps renders mounted map info, SVG graticule, compass rose, and gazetteer places.
        let resp = send_http(addr, "GET /maps HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(resp.status, 200);
        let html = resp.body_str();
        assert!(html.contains("alps-topo"), "mounted map_id should appear");
        assert!(
            html.contains("Verified PMTiles v3"),
            "PMTiles v3 verification badge should appear"
        );
        assert!(
            html.contains("id=\"offline-map-svg\""),
            "inline SVG viewport should be rendered"
        );
        assert!(
            html.contains("id=\"map-graticule\""),
            "SVG graticule should be rendered"
        );
        assert!(
            html.contains("id=\"map-compass-rose\""),
            "SVG compass rose should be rendered"
        );
        assert!(
            html.contains("id=\"map-center-crosshair\""),
            "SVG center crosshair should be rendered"
        );
        assert!(html.contains("Alpine Matterhorn Peak"));
        assert!(html.contains("Zermatt"));
        assert!(
            html.contains("/wiki/zermatt-valley"),
            "local wiki link should appear for Zermatt"
        );
        // Zero external requests invariant.
        assert!(!html.contains("http://"), "no external http:// URLs");
        assert!(!html.contains("https://"), "no external https:// URLs");

        // 2. GET /maps?q=Alpine returns matching place with coordinates, /read/... and Wikipedia link.
        let search_resp = send_http(
            addr,
            "GET /maps?q=Alpine HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(search_resp.status, 200);
        let search_html = search_resp.body_str();
        assert!(search_html.contains("Alpine Matterhorn Peak"));
        assert!(search_html.contains("45.97630, 7.65860"));
        assert!(search_html.contains("4478 m"));
        assert!(search_html.contains("/read/alpine-gazetteer/alpine-matterhorn"));
        assert!(
            search_html.contains("/read/wikipedia-mini/matterhorn"),
            "matching mounted Wikipedia article link should appear"
        );
        assert!(!search_html.contains("Zermatt Valley Field Notes"));

        // Empty coordinate form query parameters should also succeed cleanly (200 OK).
        let empty_coords = send_http(
            addr,
            "GET /maps?q=Alpine&lat=&lon=&z= HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(empty_coords.status, 200);

        // 3. GET /maps/tiles/alps-topo with Range: bytes=0-126 returns 206 + exact PMTiles header.
        let range_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-126\r\n\r\n",
        )
        .await;
        assert_eq!(range_resp.status, 206);
        assert_eq!(range_resp.header("accept-ranges"), Some("bytes"));
        assert_eq!(
            range_resp.header("content-range"),
            Some(format!("bytes 0-126/{}", map_bytes.len()).as_str())
        );
        assert_eq!(range_resp.header("content-length"), Some("127"));
        assert_eq!(range_resp.body.as_slice(), &header_bytes[..]);

        // 4. Multi-chunk (> 64 KiB) Range request streams exact bytes without buffering whole file.
        let big_range_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\nRange: bytes=127-75000\r\n\r\n",
        )
        .await;
        assert_eq!(big_range_resp.status, 206);
        assert_eq!(big_range_resp.body.len(), 75_000 - 127 + 1);
        assert_eq!(big_range_resp.body.as_slice(), &map_bytes[127..=75_000]);

        // 5. Suffix Range, full 200 OK streaming, and unsatisfiable Range -> 416.
        let suffix_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\nRange: bytes=-16\r\n\r\n",
        )
        .await;
        assert_eq!(suffix_resp.status, 206);
        assert_eq!(
            suffix_resp.body.as_slice(),
            &map_bytes[map_bytes.len() - 16..]
        );

        let full_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(full_resp.status, 200);
        assert_eq!(full_resp.header("accept-ranges"), Some("bytes"));
        assert_eq!(full_resp.body.len(), map_bytes.len());
        assert_eq!(full_resp.body.as_slice(), map_bytes.as_slice());

        let oob_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\nRange: bytes=999999-1000000\r\n\r\n",
        )
        .await;
        assert_eq!(oob_resp.status, 416);
        assert_eq!(
            oob_resp.header("content-range"),
            Some(format!("bytes */{}", map_bytes.len()).as_str())
        );

        // Explicit coordinates + E-Ink theme cookie.
        let eink_resp = send_http(
            addr,
            "GET /maps?lat=46.0207&lon=7.7491&z=12&place=zermatt HTTP/1.1\r\nHost: localhost\r\nCookie: pergamon_theme=eink\r\n\r\n",
        )
        .await;
        assert_eq!(eink_resp.status, 200);
        let eink_html = eink_resp.body_str();
        assert!(eink_html.contains("theme-eink"));
        assert!(eink_html.contains("46.02070, 7.74910"));
        assert!(eink_html.contains("place-item-selected"));

        // 6. Path traversal and invalid map_id return 400 or 404.
        let trav1 = send_http(
            addr,
            "GET /maps/tiles/..%2Fsecret HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(matches!(trav1.status, 400 | 404), "got {}", trav1.status);

        let trav2 = send_http(
            addr,
            "GET /maps/tiles/../../etc/passwd HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(matches!(trav2.status, 400 | 404), "got {}", trav2.status);

        let trav3 = send_http(
            addr,
            "GET /maps/tiles/alps.perg-map HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(trav3.status, 400);

        // Corrupt PMTiles file returns 404 rather than serving garbage bytes.
        let corrupt_tile = send_http(
            addr,
            "GET /maps/tiles/broken HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-6\r\n\r\n",
        )
        .await;
        assert_eq!(corrupt_tile.status, 404);

        // 7. JSON API endpoint returns matched places and mounted PMTiles metadata.
        let api_resp = send_http(
            addr,
            "GET /maps/api/places?q=Alpine HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(api_resp.status, 200);
        let api_json: serde_json::Value =
            serde_json::from_slice(&api_resp.body).expect("valid JSON response");
        assert_eq!(api_json["maps"].as_array().expect("maps").len(), 1);
        assert_eq!(api_json["maps"][0]["map_id"], "alps-topo");
        assert_eq!(api_json["places"].as_array().expect("places").len(), 1);
        assert_eq!(api_json["places"][0]["slug"], "alpine-matterhorn");

        // 8. Tile Range responses include `X-Content-Type-Options: nosniff` and fall back to
        //    200 OK on RFC 9110 multi-range headers via `media_routes::stream_file_range`.
        assert_eq!(
            range_resp.header("x-content-type-options"),
            Some("nosniff"),
            "206 Range response must include X-Content-Type-Options: nosniff"
        );
        assert_eq!(
            full_resp.header("x-content-type-options"),
            Some("nosniff"),
            "200 full response must include X-Content-Type-Options: nosniff"
        );
        assert_eq!(
            oob_resp.header("x-content-type-options"),
            Some("nosniff"),
            "416 response must include X-Content-Type-Options: nosniff"
        );

        let multi_range_resp = send_http(
            addr,
            "GET /maps/tiles/alps-topo HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-10, 20-30\r\n\r\n",
        )
        .await;
        assert_eq!(
            multi_range_resp.status, 200,
            "syntactically valid multi-range header must fall back to 200 OK full response"
        );
        assert_eq!(
            multi_range_resp.header("x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(multi_range_resp.body.len(), map_bytes.len());

        // 9. Verify progressive offline PMTiles canvas renderer markup & touch-action CSS exist.
        assert!(crate::theme::ARCHIVAL_CSS.contains("touch-action: manipulation;"));
        assert!(html.contains("maps-canvas"));

        handle.abort();
    }

    #[test]
    fn find_wiki_links_uses_direct_slug_lookup_without_fts_fan_out() {
        let guard = TempDirGuard::new("direct_slug_only");
        let cfg_block = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };

        let meta = PackMetaInput {
            pack_id: "enc-pack".to_owned(),
            title: "Encyclopedia".to_owned(),
            description: "Test encyclopedia".to_owned(),
            source_url: "https://example.org/enc".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer =
            PackWriter::create(&guard.path.join("enc.perg"), meta, cfg_block).expect("create pack");

        // Doc 1: slug matches normalized underscore->hyphen `mont-blanc`.
        writer.add_document(DocumentInput {
            slug: "mont-blanc".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Mont Blanc".to_owned(),
            subtitle: None,
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: Some("Highest mountain in the Alps.".to_owned()),
            content_format: ContentFormat::Html,
            body: b"<p>Mont Blanc rises to 4,808 m.</p>".to_vec(),
            plain_text: "Mont Blanc rises to 4,808 m.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 6,
            taxonomy: vec!["reference".to_owned()],
        });

        // Doc 2: unrelated slug, mentions `Mont Blanc` repeatedly in plain_text/title so an
        // FTS5 fan-out would have matched it, whereas direct slug lookup must NOT return it!
        writer.add_document(DocumentInput {
            slug: "unrelated-alpine-diary".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Climbing Mont Blanc in Winter".to_owned(),
            subtitle: None,
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: Some("Mont Blanc expedition notes.".to_owned()),
            content_format: ContentFormat::Html,
            body: b"<p>Mont Blanc Mont Blanc Mont Blanc.</p>".to_vec(),
            plain_text: "Mont Blanc Mont Blanc Mont Blanc climbing winter diary".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 8,
            taxonomy: vec!["reference".to_owned()],
        });
        writer.finish().expect("finish pack");

        let mut cfg = Config::default();
        cfg.storage.packs_dir = guard.path.clone();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);
        let registry = PackRegistry::new(&cfg).expect("registry");
        let library = LibraryDb::open_in_memory().expect("library");
        library
            .create_wiki_article(
                "Mont Blanc Local Shelter",
                Some("mont-blanc"),
                "Emergency bivouac hut notes.",
                "Ada",
                &["local/maps".to_owned()],
                "init",
            )
            .expect("local wiki");

        let state = AppState {
            keeper: Arc::new(crate::keeper::client::KeeperClient::from_config(&cfg)),
            config: cfg,
            registry,
            library: Arc::new(library),
        };
        let catalog = state.registry.list_catalog();

        let links = find_wiki_links_for_place(
            &state,
            &catalog,
            "gaz-pack",
            "place-mont-blanc",
            "Mont Blanc",
            Some("Mont_Blanc"),
        );

        assert_eq!(links.len(), 2);
        assert!(links.iter().any(|l| l.href == "/wiki/mont-blanc"));
        assert!(links.iter().any(|l| l.href == "/read/enc-pack/mont-blanc"));
        assert!(
            !links
                .iter()
                .any(|l| l.href.contains("unrelated-alpine-diary")),
            "find_wiki_links_for_place must NOT run FTS5 fan-out"
        );
    }

    #[test]
    fn decompress_gzip_capped_accepts_within_cap_and_rejects_over_cap() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write as _;

        let payload = vec![b'A'; 1024];
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&payload).expect("write gzip");
        let gz = enc.finish().expect("finish gzip");

        let exact = decompress_gzip_capped(&gz, 1024).expect("exact cap should succeed");
        assert_eq!(exact, payload);

        let larger_cap = decompress_gzip_capped(&gz, 2048).expect("larger cap should succeed");
        assert_eq!(larger_cap, payload);

        let err = decompress_gzip_capped(&gz, 1023).expect_err("over-cap payload must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn decode_pmtiles_dir_rejects_inflated_entry_count_on_small_buffer() {
        // Varint for n = 199_999 (0x9f, 0x9a, 0x0c) with no actual entry bytes.
        let tiny = [0x9f_u8, 0x9a, 0x0c, 0x00, 0x01, 0x02];
        assert!(decode_pmtiles_dir(&tiny).is_empty());
    }

    #[tokio::test]
    async fn maps_csp_has_no_unsafe_inline_script_src_and_serves_static_maps_js() {
        let script_src = MAPS_HTML_CSP
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("script-src"))
            .expect("script-src directive");
        assert!(
            !script_src.contains("'unsafe-inline'"),
            "script-src must not allow 'unsafe-inline': {script_src}"
        );
        assert!(script_src.contains("'self'"));

        let guard = TempDirGuard::new("maps_static_js");
        let library = LibraryDb::open_in_memory().expect("library");
        let (addr, handle) = spawn_maps_test_server(&guard.path, library).await;

        let resp = send_http(addr, "GET /static/maps.js HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(resp.status, 200);
        let ct = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(
            ct.contains("application/javascript"),
            "unexpected content-type: {ct}"
        );
        let cc = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert_eq!(cc, "public, max-age=3600");
        assert!(resp.body_str().contains("bootWithFallback"));

        handle.abort();
    }
}
