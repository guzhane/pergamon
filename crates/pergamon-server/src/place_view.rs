//! Dedicated Gazetteer Place metadata parser and presentation helpers for [`DocType::Place`].
//!
//! Offline gazetteer packs (e.g. `world-gazetteer` from GeoNames) store structured
//! geographic metadata (`lat`, `lon`, `elevation_m`, `country`, `feature_class`,
//! `population`, `map_id`, `wiki_slug`) in `DocumentRecord::metadata_json`.
//!
//! At render time this module powers:
//! - A dedicated **Gazetteer Place View** with formatted hemisphere coordinates,
//!   elevation, population, feature classification, and direct **Open on Offline Map**
//!   and **Search Library** actions (avoiding duplicate `<h1>` titles and raw `<dl>` dumps).
//! - Clean Place badges (`BR · Pop. 912 · 8 m`) and population-first Featured sorting on
//!   `/topic/local` cards.

use serde::Deserialize;

/// Parsed GeoNames / gazetteer metadata from `DocumentRecord::metadata_json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaceMeta {
    pub lat: f64,
    pub lon: f64,
    pub elevation_m: Option<i64>,
    pub country: String,
    pub feature_class: String,
    pub population: Option<u64>,
    pub map_id: Option<String>,
    pub wiki_slug: Option<String>,
}

#[derive(Deserialize)]
struct RawPlaceMeta {
    lat: f64,
    lon: f64,
    #[serde(default)]
    elevation_m: Option<i64>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    feature_class: Option<String>,
    #[serde(default)]
    population: Option<u64>,
    #[serde(default)]
    map_id: Option<String>,
    #[serde(default)]
    wiki_slug: Option<String>,
}

/// Parses gazetteer place metadata JSON if present and valid.
#[must_use]
pub fn parse_place_metadata(metadata_json: Option<&str>) -> Option<PlaceMeta> {
    let raw = metadata_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: RawPlaceMeta = serde_json::from_str(raw).ok()?;
    if !parsed.lat.is_finite() || !parsed.lon.is_finite() {
        return None;
    }
    Some(PlaceMeta {
        lat: parsed.lat,
        lon: parsed.lon,
        elevation_m: parsed.elevation_m,
        country: parsed.country.unwrap_or_default().trim().to_owned(),
        feature_class: parsed.feature_class.unwrap_or_default().trim().to_owned(),
        population: parsed.population,
        map_id: parsed.map_id.filter(|s| !s.trim().is_empty()),
        wiki_slug: parsed.wiki_slug.filter(|s| !s.trim().is_empty()),
    })
}

/// Formats decimal coordinates with N/S and E/W hemispheres, e.g. `41.0082° N, 28.9784° E`.
#[must_use]
pub fn format_hemisphere_coords(lat: f64, lon: f64) -> String {
    let lat_dir = if lat >= 0.0 { 'N' } else { 'S' };
    let lon_dir = if lon >= 0.0 { 'E' } else { 'W' };
    format!("{:.4}° {lat_dir}, {:.4}° {lon_dir}", lat.abs(), lon.abs())
}

/// Maps GeoNames 1-letter feature classes to human-readable labels.
#[must_use]
pub fn feature_class_label(code: &str) -> String {
    match code.trim() {
        "P" => "Populated Place".to_owned(),
        "A" => "Administrative Region".to_owned(),
        "H" => "Waterway / Water Body".to_owned(),
        "L" => "Park / Area".to_owned(),
        "R" => "Road / Railroad".to_owned(),
        "S" => "Landmark / Facility".to_owned(),
        "T" => "Mountain / Terrain".to_owned(),
        "U" => "Undersea Feature".to_owned(),
        "V" => "Forest / Heath".to_owned(),
        "" => "Geographic Place".to_owned(),
        other => other.to_owned(),
    }
}

/// Formats an integer with ASCII thousands commas (`1234567` -> `"1,234,567"`).
#[must_use]
pub fn format_population(pop: u64) -> String {
    let s = pop.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats compact population for topic cards (`1250000` -> `"1.3M"`, `45200` -> `"45k"`).
#[must_use]
pub fn format_population_compact(pop: u64) -> String {
    if pop >= 1_000_000 {
        format!("{:.1}M", pop as f64 / 1_000_000.0)
    } else if pop >= 10_000 {
        format!("{}k", (pop + 500) / 1_000)
    } else {
        format_population(pop)
    }
}

/// Builds the `/maps` viewer URL centered on this place.
#[must_use]
pub fn build_map_href(meta: &PlaceMeta, slug: &str) -> String {
    let zoom = match meta.population.unwrap_or(0) {
        p if p >= 1_000_000 => 10,
        p if p >= 100_000 => 11,
        _ => 12,
    };
    format!(
        "/maps?lat={:.5}&lon={:.5}&z={zoom}&place={slug}",
        meta.lat, meta.lon
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_place_metadata_and_formats_fields() {
        let json = r#"{"lat":41.0082,"lon":28.9784,"elevation_m":40,"country":"TR","feature_class":"P","population":15460000}"#;
        let meta = parse_place_metadata(Some(json)).expect("parse place meta");
        assert_eq!(meta.country, "TR");
        assert_eq!(meta.elevation_m, Some(40));
        assert_eq!(meta.population, Some(15_460_000));
        assert_eq!(
            format_hemisphere_coords(meta.lat, meta.lon),
            "41.0082° N, 28.9784° E"
        );
        assert_eq!(feature_class_label(&meta.feature_class), "Populated Place");
        assert_eq!(format_population(15_460_000), "15,460,000");
        assert_eq!(format_population_compact(15_460_000), "15.5M");
        assert_eq!(
            build_map_href(&meta, "istanbul"),
            "/maps?lat=41.00820&lon=28.97840&z=10&place=istanbul"
        );
    }
}
