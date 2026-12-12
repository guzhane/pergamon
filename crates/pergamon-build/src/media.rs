//! Media-tier classification for pack assets.
//!
//! Assets are first classified by their content role ([`classify_asset`]) and
//! then assigned a storage decision for a pack's [`MediaTier`]. Use
//! [`decide_media_for_asset`] when the file's format is known, so that
//! already-compressed rasters are stored raw while compressible formats are
//! zstd-compressed. [`decide_media`] is the format-agnostic variant.

use pergamon_core::pack::types::MediaTier;

/// Content role of an asset, used to decide whether it is worth keeping.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MediaClass {
    /// Diagrams, charts, maps, schematics and other information-bearing graphics.
    Diagram,
    /// Photographs whose content matters for safety or understanding (botany, injuries, ...).
    EssentialPhoto,
    /// Everything else: decorative or illustrative imagery.
    DecorativePhoto,
}

/// How a kept or dropped asset should be stored in a pack.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MediaDecision {
    /// Store the bytes as-is (already-compressed formats gain nothing from zstd).
    KeepRaw,
    /// Store the bytes zstd-compressed (lossless; pays off for SVG, BMP, TIFF).
    CompressZstd,
    /// Omit the asset and keep only its alt text in the document.
    DropToAltText,
}

const DIAGRAM_KEYWORDS: &[&str] = &[
    "diagram",
    "diagrams",
    "schematic",
    "schematics",
    "chart",
    "charts",
    "anatomy",
    "circuit",
    "circuits",
    "map",
    "maps",
    "formula",
    "formulas",
    "graph",
    "graphs",
];

const ESSENTIAL_KEYWORDS: &[&str] = &[
    "plant",
    "plants",
    "mushroom",
    "mushrooms",
    "fungus",
    "fungi",
    "botany",
    "botanical",
    "rash",
    "rashes",
    "wound",
    "wounds",
    "injury",
    "injuries",
    "fracture",
    "fractures",
    "symptom",
    "symptoms",
    "herb",
    "herbs",
    "edible",
    "poison",
    "poisonous",
];

/// Classifies an asset from its path, MIME type and alt text.
///
/// Keywords are matched against whole words in the path and alt text (split on
/// non-alphanumerics and camelCase boundaries), so `photograph` or `biography`
/// do not match `graph`. SVG files are always diagrams.
#[must_use]
pub fn classify_asset(path: &str, mime: &str, alt: &str) -> MediaClass {
    let is_svg = mime.trim().eq_ignore_ascii_case("image/svg+xml")
        || extension(path).is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    if is_svg {
        return MediaClass::Diagram;
    }

    let words = keyword_words(&format!("{path} {alt}"));
    if has_keyword(&words, DIAGRAM_KEYWORDS) {
        MediaClass::Diagram
    } else if has_keyword(&words, ESSENTIAL_KEYWORDS) {
        MediaClass::EssentialPhoto
    } else {
        MediaClass::DecorativePhoto
    }
}

/// Decides how an asset of `class` is stored for `tier`, without format information.
///
/// Kept assets are reported as [`MediaDecision::CompressZstd`], the lossless default.
/// Use [`decide_media_for_asset`] to pick `KeepRaw` for already-compressed formats.
#[must_use]
pub fn decide_media(class: MediaClass, tier: MediaTier) -> MediaDecision {
    decide_with_format(class, tier, Format::Unknown)
}

/// Decides storage for an asset using its path and MIME type to determine the format.
///
/// Dropped assets return [`MediaDecision::DropToAltText`]. Kept assets return
/// [`MediaDecision::KeepRaw`] for PNG, WebP, AVIF and JPEG, and
/// [`MediaDecision::CompressZstd`] for SVG, BMP, TIFF and anything unrecognised.
#[must_use]
pub fn decide_media_for_asset(
    class: MediaClass,
    tier: MediaTier,
    path: &str,
    mime: &str,
) -> MediaDecision {
    decide_with_format(class, tier, detect_format(path, mime))
}

/// Minifies an SVG document without changing how it renders.
///
/// Removes XML comments, `<metadata>` blocks, Inkscape/Sodipodi editor elements
/// and attributes (including their `xmlns` declarations), and collapses
/// whitespace between tags. Whitespace inside `<text>` is collapsed to a single
/// space rather than removed, because it separates `<tspan>` runs.
#[must_use]
pub fn minify_svg(svg: &str) -> String {
    let uncommented = strip_comments(svg);
    let without_elements = remove_elements(&uncommented, is_editor_element);
    let without_attrs = strip_editor_attributes(&without_elements);
    collapse_inter_tag_whitespace(&without_attrs)
}

// ---------------------------------------------------------------------------
// Classification helpers
// ---------------------------------------------------------------------------

/// Splits text into lowercase words on non-alphanumeric characters and on
/// lower-to-upper camelCase transitions.
fn keyword_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        let boundary =
            !ch.is_alphanumeric() || prev.is_some_and(|p| p.is_lowercase() && ch.is_uppercase());
        if boundary && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        }
        prev = Some(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn has_keyword(words: &[String], keywords: &[&str]) -> bool {
    words.iter().any(|w| keywords.contains(&w.as_str()))
}

fn extension(path: &str) -> Option<&str> {
    let (_, ext) = path.rsplit_once('.')?;
    (!ext.contains(['/', '\\'])).then_some(ext)
}

// ---------------------------------------------------------------------------
// Decision helpers
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Format {
    Svg,
    Bmp,
    Tiff,
    Png,
    WebP,
    Avif,
    Jpeg,
    Unknown,
}

impl Format {
    /// Already-compressed formats gain nothing from another zstd pass.
    fn is_precompressed(self) -> bool {
        matches!(self, Self::Png | Self::WebP | Self::Avif | Self::Jpeg)
    }
}

fn detect_format(path: &str, mime: &str) -> Format {
    let from_mime = match mime.trim().to_ascii_lowercase().as_str() {
        "image/svg+xml" => Some(Format::Svg),
        "image/bmp" | "image/x-ms-bmp" => Some(Format::Bmp),
        "image/tiff" => Some(Format::Tiff),
        "image/png" => Some(Format::Png),
        "image/webp" => Some(Format::WebP),
        "image/avif" => Some(Format::Avif),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(Format::Jpeg),
        _ => None,
    };
    if let Some(format) = from_mime {
        return format;
    }

    match extension(path).map(str::to_ascii_lowercase).as_deref() {
        Some("svg") => Format::Svg,
        Some("bmp") => Format::Bmp,
        Some("tif" | "tiff") => Format::Tiff,
        Some("png") => Format::Png,
        Some("webp") => Format::WebP,
        Some("avif") => Format::Avif,
        Some("jpg" | "jpeg" | "jfif") => Format::Jpeg,
        _ => Format::Unknown,
    }
}

fn decide_with_format(class: MediaClass, tier: MediaTier, format: Format) -> MediaDecision {
    let kept = match (tier, class) {
        (MediaTier::Text, _) => false,
        (MediaTier::Diagrams, MediaClass::Diagram) => true,
        (MediaTier::Diagrams, _) => false,
        (MediaTier::Standard, MediaClass::DecorativePhoto) => false,
        (MediaTier::Standard, _) => true,
        (MediaTier::Full, _) => true,
    };

    if !kept {
        MediaDecision::DropToAltText
    } else if format.is_precompressed() {
        MediaDecision::KeepRaw
    } else {
        MediaDecision::CompressZstd
    }
}

// ---------------------------------------------------------------------------
// SVG minification helpers
// ---------------------------------------------------------------------------

fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn is_editor_element(name: &str) -> bool {
    name == "metadata" || name.starts_with("sodipodi:") || name.starts_with("inkscape:")
}

fn is_editor_attribute(name: &str) -> bool {
    name.starts_with("inkscape:")
        || name.starts_with("sodipodi:")
        || name.starts_with("xmlns:inkscape")
        || name.starts_with("xmlns:sodipodi")
}

/// Name of the start tag whose `<` is at `lt`, or `""` for closing tags,
/// declarations and non-tags.
fn start_tag_name(s: &str, lt: usize) -> &str {
    let rest = &s[lt + 1..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        name
    } else {
        ""
    }
}

/// Index of the `>` closing the tag that starts at `lt`, ignoring `>` inside quotes.
fn tag_end(s: &str, lt: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (offset, &b) in s.as_bytes()[lt..].iter().enumerate() {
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

/// Removes every element for which `matches` is true, including its content.
fn remove_elements(input: &str, matches: fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(rel) = input[i..].find('<') {
        let lt = i + rel;
        out.push_str(&input[i..lt]);

        let name = start_tag_name(input, lt);
        if name.is_empty() || !matches(name) {
            out.push('<');
            i = lt + 1;
            continue;
        }
        let Some(end) = tag_end(input, lt) else {
            i = input.len();
            break;
        };
        if input[lt..=end].ends_with("/>") {
            i = end + 1;
        } else {
            i = skip_element(input, end + 1, name);
        }
    }
    out.push_str(&input[i..]);
    out
}

/// Returns the index just past the close tag matching an already-opened `name`.
fn skip_element(input: &str, from: usize, name: &str) -> usize {
    let mut depth = 1usize;
    let mut i = from;
    while let Some(rel) = input[i..].find('<') {
        let lt = i + rel;
        let is_close = input[lt..].strip_prefix("</").is_some_and(|rest| {
            rest.starts_with(name)
                && rest[name.len()..].starts_with(|c: char| c == '>' || c.is_whitespace())
        });
        let is_open = !is_close && start_tag_name(input, lt) == name;
        if !is_close && !is_open {
            i = lt + 1;
            continue;
        }
        let Some(end) = tag_end(input, lt) else {
            return input.len();
        };
        if is_open && !input[lt..=end].ends_with("/>") {
            depth += 1;
        }
        if is_close {
            depth -= 1;
            if depth == 0 {
                return end + 1;
            }
        }
        i = end + 1;
    }
    input.len()
}

fn strip_editor_attributes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(rel) = input[i..].find('<') {
        let lt = i + rel;
        out.push_str(&input[i..lt]);
        let name = start_tag_name(input, lt);
        match tag_end(input, lt) {
            Some(end) if !name.is_empty() => {
                out.push_str(&strip_tag_attributes(&input[lt..=end]));
                i = end + 1;
            }
            _ => {
                out.push('<');
                i = lt + 1;
            }
        }
    }
    out.push_str(&input[i..]);
    out
}

/// Removes editor attributes from a single start tag, leaving every other byte intact.
fn strip_tag_attributes(tag: &str) -> String {
    let bytes = tag.as_bytes();
    let end = bytes.len() - 1; // index of the closing '>'
    let mut out = String::with_capacity(tag.len());
    let mut p = 1;

    // Element name, copied verbatim.
    while p < end && !is_ws(bytes[p]) && bytes[p] != b'/' {
        p += 1;
    }
    out.push_str(&tag[..p]);
    let mut copied = p;

    loop {
        while p < end && (is_ws(bytes[p]) || bytes[p] == b'/') {
            p += 1;
        }
        if p >= end {
            break;
        }
        let attr_start = p;
        while p < end && !is_ws(bytes[p]) && !matches!(bytes[p], b'=' | b'/') {
            p += 1;
        }
        if p == attr_start {
            p += 1;
            continue;
        }
        let attr_name = &tag[attr_start..p];

        let mut q = p;
        while q < end && is_ws(bytes[q]) {
            q += 1;
        }
        if q < end && bytes[q] == b'=' {
            q += 1;
            while q < end && is_ws(bytes[q]) {
                q += 1;
            }
            if q < end && (bytes[q] == b'"' || bytes[q] == b'\'') {
                let quote = bytes[q];
                q += 1;
                while q < end && bytes[q] != quote {
                    q += 1;
                }
                q = (q + 1).min(end);
            } else {
                while q < end && !is_ws(bytes[q]) {
                    q += 1;
                }
            }
            p = q;
        }

        if is_editor_attribute(attr_name) {
            out.push_str(tag[copied..attr_start].trim_end());
            copied = p;
        }
    }
    out.push_str(&tag[copied..]);
    out
}

fn is_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

/// Drops whitespace-only runs between tags, except inside `<text>` where a run
/// separates `<tspan>` glyph runs and is collapsed to one space.
fn collapse_inter_tag_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_text = false;
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if rest.starts_with('<') {
            let end = tag_end(input, i).map_or(input.len(), |e| e + 1);
            let tag = &input[i..end];
            if tag == "</text>" {
                in_text = false;
            } else if start_tag_name(input, i) == "text" && !tag.ends_with("/>") {
                in_text = true;
            }
            out.push_str(tag);
            i = end;
        } else {
            let end = rest.find('<').map_or(input.len(), |e| i + e);
            let run = &input[i..end];
            if run.trim().is_empty() {
                if in_text && !run.is_empty() {
                    out.push(' ');
                }
            } else {
                out.push_str(run);
            }
            i = end;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_TIERS: [MediaTier; 4] = [
        MediaTier::Text,
        MediaTier::Diagrams,
        MediaTier::Standard,
        MediaTier::Full,
    ];

    const ALL_CLASSES: [MediaClass; 3] = [
        MediaClass::Diagram,
        MediaClass::EssentialPhoto,
        MediaClass::DecorativePhoto,
    ];

    #[test]
    fn svg_is_always_a_diagram() {
        assert_eq!(classify_asset("img/logo.svg", "", ""), MediaClass::Diagram);
        assert_eq!(classify_asset("LOGO.SVG", "", ""), MediaClass::Diagram);
        assert_eq!(
            classify_asset("img/blob", "image/svg+xml", "Sunset"),
            MediaClass::Diagram
        );
    }

    #[test]
    fn diagram_keywords_in_filename_or_alt_classify_as_diagram() {
        assert_eq!(
            classify_asset("Circuit_board.jpg", "", ""),
            MediaClass::Diagram
        );
        assert_eq!(
            classify_asset("x.png", "", "Anatomy of the heart"),
            MediaClass::Diagram
        );
        assert_eq!(
            classify_asset("gdp.png", "", "Bar chart of GDP"),
            MediaClass::Diagram
        );
        assert_eq!(classify_asset("Formula-1.png", "", ""), MediaClass::Diagram);
        assert_eq!(
            classify_asset("Map_of_Europe.jpg", "", ""),
            MediaClass::Diagram
        );
        assert_eq!(
            classify_asset("Graph_theory.png", "", ""),
            MediaClass::Diagram
        );
        assert_eq!(
            classify_asset("CircuitDiagram.png", "", ""),
            MediaClass::Diagram
        );
        assert_eq!(
            classify_asset("schematics/x.png", "", ""),
            MediaClass::Diagram
        );
    }

    #[test]
    fn keywords_match_whole_words_only() {
        assert_eq!(
            classify_asset("Photograph_of_the_moon.jpg", "image/jpeg", ""),
            MediaClass::DecorativePhoto
        );
        assert_eq!(
            classify_asset("biography.jpg", "", "Portrait of a painter"),
            MediaClass::DecorativePhoto
        );
        assert_eq!(
            classify_asset("mapping.jpg", "", ""),
            MediaClass::DecorativePhoto
        );
        assert_eq!(
            classify_asset("charter.jpg", "", ""),
            MediaClass::DecorativePhoto
        );
        assert_eq!(
            classify_asset("crash.jpg", "", "rash"),
            MediaClass::EssentialPhoto
        );
    }

    #[test]
    fn essential_keywords_classify_as_essential_photo() {
        assert_eq!(
            classify_asset("Amanita_muscaria_mushroom.jpg", "", ""),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("radius.jpg", "", "Fracture of the radius"),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("ivy.jpg", "", "Poison ivy rash on an arm"),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("herbs.jpg", "", ""),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("p.jpg", "", "Botany specimen"),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("p.jpg", "", "Early symptom"),
            MediaClass::EssentialPhoto
        );
        assert_eq!(
            classify_asset("wound.jpg", "", ""),
            MediaClass::EssentialPhoto
        );
    }

    #[test]
    fn diagram_wins_over_essential_when_both_match() {
        assert_eq!(
            classify_asset("plant_diagram.png", "", ""),
            MediaClass::Diagram
        );
    }

    #[test]
    fn everything_else_is_decorative() {
        assert_eq!(
            classify_asset("banner.jpg", "image/jpeg", "Sunset over the sea"),
            MediaClass::DecorativePhoto
        );
        assert_eq!(classify_asset("", "", ""), MediaClass::DecorativePhoto);
    }

    #[test]
    fn decide_media_text_tier_drops_everything() {
        for class in ALL_CLASSES {
            assert_eq!(
                decide_media(class, MediaTier::Text),
                MediaDecision::DropToAltText,
                "{class:?}"
            );
        }
    }

    #[test]
    fn decide_media_diagrams_tier_keeps_only_diagrams() {
        assert_eq!(
            decide_media(MediaClass::Diagram, MediaTier::Diagrams),
            MediaDecision::CompressZstd
        );
        assert_eq!(
            decide_media(MediaClass::EssentialPhoto, MediaTier::Diagrams),
            MediaDecision::DropToAltText
        );
        assert_eq!(
            decide_media(MediaClass::DecorativePhoto, MediaTier::Diagrams),
            MediaDecision::DropToAltText
        );
    }

    #[test]
    fn decide_media_standard_tier_drops_only_decorative() {
        assert_eq!(
            decide_media(MediaClass::Diagram, MediaTier::Standard),
            MediaDecision::CompressZstd
        );
        assert_eq!(
            decide_media(MediaClass::EssentialPhoto, MediaTier::Standard),
            MediaDecision::CompressZstd
        );
        assert_eq!(
            decide_media(MediaClass::DecorativePhoto, MediaTier::Standard),
            MediaDecision::DropToAltText
        );
    }

    #[test]
    fn decide_media_full_tier_keeps_everything() {
        for class in ALL_CLASSES {
            assert_eq!(
                decide_media(class, MediaTier::Full),
                MediaDecision::CompressZstd,
                "{class:?}"
            );
        }
    }

    #[test]
    fn decide_media_table_covers_every_tier_and_class() {
        let expected = [
            // Text
            [
                MediaDecision::DropToAltText,
                MediaDecision::DropToAltText,
                MediaDecision::DropToAltText,
            ],
            // Diagrams
            [
                MediaDecision::CompressZstd,
                MediaDecision::DropToAltText,
                MediaDecision::DropToAltText,
            ],
            // Standard
            [
                MediaDecision::CompressZstd,
                MediaDecision::CompressZstd,
                MediaDecision::DropToAltText,
            ],
            // Full
            [
                MediaDecision::CompressZstd,
                MediaDecision::CompressZstd,
                MediaDecision::CompressZstd,
            ],
        ];
        for (t, tier) in ALL_TIERS.into_iter().enumerate() {
            for (c, class) in ALL_CLASSES.into_iter().enumerate() {
                assert_eq!(
                    decide_media(class, tier),
                    expected[t][c],
                    "{tier} {class:?}"
                );
            }
        }
    }

    #[test]
    fn format_aware_decision_keeps_precompressed_rasters_raw() {
        let cases = [
            ("plant.png", "image/png"),
            ("plant.webp", ""),
            ("plant.avif", ""),
            ("plant.jpg", "image/jpeg"),
            ("plant.JPEG", ""),
            ("plant.bin", "image/png"),
        ];
        for (path, mime) in cases {
            assert_eq!(
                decide_media_for_asset(MediaClass::EssentialPhoto, MediaTier::Standard, path, mime),
                MediaDecision::KeepRaw,
                "{path} {mime}"
            );
        }
    }

    #[test]
    fn format_aware_decision_compresses_compressible_formats() {
        let cases = [
            ("fig.svg", "image/svg+xml"),
            ("fig.bmp", ""),
            ("fig.tif", "image/tiff"),
            ("fig.tiff", ""),
            ("unknown.xyz", ""),
        ];
        for (path, mime) in cases {
            assert_eq!(
                decide_media_for_asset(MediaClass::Diagram, MediaTier::Diagrams, path, mime),
                MediaDecision::CompressZstd,
                "{path} {mime}"
            );
        }
    }

    #[test]
    fn format_aware_decision_still_drops_by_tier_and_class() {
        assert_eq!(
            decide_media_for_asset(MediaClass::Diagram, MediaTier::Text, "a.svg", ""),
            MediaDecision::DropToAltText
        );
        assert_eq!(
            decide_media_for_asset(
                MediaClass::DecorativePhoto,
                MediaTier::Standard,
                "banner.jpg",
                "image/jpeg"
            ),
            MediaDecision::DropToAltText
        );
        assert_eq!(
            decide_media_for_asset(
                MediaClass::DecorativePhoto,
                MediaTier::Full,
                "banner.jpg",
                "image/jpeg"
            ),
            MediaDecision::KeepRaw
        );
    }

    #[test]
    fn minify_svg_removes_comments_metadata_and_editor_noise() {
        let input = r##"<?xml version="1.0" encoding="UTF-8"?>
<!-- Created with Inkscape (http://www.inkscape.org/) -->
<svg xmlns="http://www.w3.org/2000/svg" xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape" xmlns:sodipodi="http://sodipodi.sourceforge.net/DTD/sodipodi-0.dtd" width="100" height="50" inkscape:version="1.2" sodipodi:docname="chart.svg">
  <sodipodi:namedview id="base" pagecolor="#ffffff" inkscape:zoom="2"/>
  <metadata id="metadata7">
    <rdf:RDF><cc:Work rdf:about=""/></rdf:RDF>
  </metadata>
  <g inkscape:label="Layer 1" id="layer1">
    <!-- a note -->
    <path d="M 0,0 L 10,10" style="fill:red"/>
  </g>
</svg>
"##;
        assert_eq!(
            minify_svg(input),
            r##"<?xml version="1.0" encoding="UTF-8"?><svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><g id="layer1"><path d="M 0,0 L 10,10" style="fill:red"/></g></svg>"##
        );
    }

    #[test]
    fn minify_svg_strips_unquoted_and_spaced_editor_attributes() {
        let input = r#"<svg><rect inkscape:connector-curvature = "0" sodipodi:nodetypes=cc x="1" y='2'/></svg>"#;
        assert_eq!(minify_svg(input), r#"<svg><rect x="1" y='2'/></svg>"#);
    }

    #[test]
    fn minify_svg_keeps_text_content_and_tspan_separators() {
        let input = "<svg>\n  <text x=\"0\">\n    <tspan>Hello</tspan>\n    <tspan>World</tspan>\n  </text>\n</svg>";
        assert_eq!(
            minify_svg(input),
            "<svg><text x=\"0\"> <tspan>Hello</tspan> <tspan>World</tspan> </text></svg>"
        );
    }

    #[test]
    fn minify_svg_leaves_comment_markers_inside_text_alone() {
        let input = "<svg><text>a &lt;!-- b</text><!-- gone --></svg>";
        assert_eq!(minify_svg(input), "<svg><text>a &lt;!-- b</text></svg>");
    }

    #[test]
    fn minify_svg_is_idempotent() {
        let input = "<svg>\n  <g>\n    <circle r=\"1\"/>\n  </g>\n</svg>\n";
        let once = minify_svg(input);
        assert_eq!(once, "<svg><g><circle r=\"1\"/></g></svg>");
        assert_eq!(minify_svg(&once), once);
    }

    #[test]
    fn minify_svg_handles_unterminated_input_without_panicking() {
        let _ = minify_svg("<svg><metadata>never closed");
        let _ = minify_svg("<svg><!-- never closed");
        let _ = minify_svg("<svg attr=\"unterminated");
        assert_eq!(minify_svg(""), "");
    }
}
