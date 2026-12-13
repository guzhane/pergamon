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
    "svg",
    "blueprint",
    "blueprints",
    "structure",
    "structures",
    "molecule",
    "molecular",
    "chemical",
    "reaction",
    "cycle",
    "mechanism",
    "cutaway",
    "skeleton",
    "organ",
    "artery",
    "nerve",
    "muscle",
    "cell",
    "equation",
    "equations",
    "geometry",
    "triangle",
    "spectrum",
    "wave",
    "orbit",
    "constellation",
    "periodic",
    "wiring",
    "gear",
    "valve",
    "pump",
    "engine",
    "joinery",
    "knot",
    "knots",
    "topographic",
    "contour",
    "elevation",
    "atlas",
    "vector",
    "flowchart",
    "plot",
    "histogram",
    "ecg",
    "ekg",
    "radiograph",
    "xray",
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
    "leaf",
    "leaves",
    "flower",
    "bark",
    "berry",
    "berries",
    "seed",
    "seeds",
    "spore",
    "spores",
    "toxic",
    "venomous",
    "medicinal",
    "lesion",
    "infection",
    "burn",
    "burns",
    "bite",
    "splint",
    "bandage",
    "tourniquet",
    "suture",
    "cpr",
    "repair",
    "disassembly",
    "step",
    "filter",
    "stove",
    "kiln",
    "solar",
    "battery",
    "antenna",
    "radio",
    "lathe",
    "forge",
    "weld",
    "welding",
    "masonry",
    "carpentry",
];

/// Classifies an asset from its path, MIME type and alt text.
///
/// Keywords are matched against whole words in the path and alt text (split on
/// non-alphanumerics and camelCase boundaries), so `photograph` or `biography`
/// do not match `graph`. SVG files are always diagrams.
#[must_use]
pub fn classify_asset(path: &str, mime: &str, alt: &str) -> MediaClass {
    let base_mime = mime.split(';').next().unwrap_or("").trim();
    let is_svg = base_mime.eq_ignore_ascii_case("image/svg+xml")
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

/// Maximum number of sanitization passes run to reach a fixed point against tag-splitting.
const MAX_SANITIZE_PASSES: usize = 8;

/// Sanitizes an SVG document by removing executable/animation elements, inline event handlers,
/// and dangerous URL schemes in `href` / `xlink:href` attributes.
///
/// Runs in a bounded fixed-point loop so nested tag-splitting payloads (such as
/// `<scr<script/>ipt>`) cannot reconstruct blocked tags or attributes.
///
/// Strips `<script>`, `<foreignObject>`, `<iframe>`, `<object>`, `<embed>`, `<set>`,
/// `<animate>`, `<animateMotion>`, `<animateTransform>`, `<handler>`, and `<listener>`
/// elements (along with their contents), all `on*` attributes, and any `href` / `xlink:href`
/// attribute whose decoded, control- and whitespace-stripped scheme is `javascript:`,
/// `vbscript:`, or any `data:` URI other than raster `data:image/{png,jpeg,gif,webp}`.
#[must_use]
pub fn sanitize_svg(svg: &str) -> String {
    let mut current = svg.to_string();
    for _ in 0..MAX_SANITIZE_PASSES {
        let without_elements = remove_elements(&current, is_dangerous_svg_element);
        let next = strip_attributes(&without_elements, is_dangerous_svg_attribute);
        if next == current {
            return current;
        }
        current = next;
    }
    // Fail closed if nested tag-splitting did not converge within MAX_SANITIZE_PASSES.
    String::new()
}

/// Minifies and sanitizes an SVG document without changing how safe shapes render.
///
/// Removes XML comments, `<metadata>` blocks, and Inkscape/Sodipodi editor elements and
/// attributes *before* running [`sanitize_svg`] so editor-element tag splitting cannot
/// reconstruct active script or event-handler markup, then collapses whitespace between tags.
/// Whitespace inside `<text>` is collapsed to a single space rather than removed, because it
/// separates `<tspan>` runs.
#[must_use]
pub fn minify_svg(svg: &str) -> String {
    let uncommented = strip_comments(svg);
    let without_editor_elements = remove_elements(&uncommented, is_editor_element);
    let without_editor_attrs = strip_attributes(&without_editor_elements, |name, _| {
        is_editor_attribute(name)
    });
    let sanitized = sanitize_svg(&without_editor_attrs);
    collapse_inter_tag_whitespace(&sanitized)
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
    let base_mime = mime.split(';').next().unwrap_or("").trim();
    let from_mime = match base_mime.to_ascii_lowercase().as_str() {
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

fn local_tag_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn is_dangerous_svg_element(name: &str) -> bool {
    let local = local_tag_name(name);
    local.eq_ignore_ascii_case("script")
        || local.eq_ignore_ascii_case("foreignobject")
        || local.eq_ignore_ascii_case("iframe")
        || local.eq_ignore_ascii_case("object")
        || local.eq_ignore_ascii_case("embed")
        || local.eq_ignore_ascii_case("set")
        || local.eq_ignore_ascii_case("animate")
        || local.eq_ignore_ascii_case("animatemotion")
        || local.eq_ignore_ascii_case("animatetransform")
        || local.eq_ignore_ascii_case("handler")
        || local.eq_ignore_ascii_case("listener")
}

fn is_dangerous_svg_attribute(name: &str, raw_value: Option<&str>) -> bool {
    let local = local_tag_name(name);
    if local
        .as_bytes()
        .get(..2)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"on"))
    {
        return true;
    }
    if local.eq_ignore_ascii_case("href")
        && let Some(val) = raw_value
    {
        return is_dangerous_svg_url(val);
    }
    false
}

fn is_dangerous_svg_url(raw_value: &str) -> bool {
    let decoded = decode_xml_entities(raw_value);
    let normalized: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.starts_with("javascript:") || normalized.starts_with("vbscript:") {
        return true;
    }
    if normalized.starts_with("data:") {
        return !is_safe_raster_data_uri(&normalized);
    }
    false
}

fn is_safe_raster_data_uri(normalized_lower: &str) -> bool {
    const SAFE_RASTER_PREFIXES: &[&str] = &[
        "data:image/png",
        "data:image/jpeg",
        "data:image/gif",
        "data:image/webp",
    ];
    SAFE_RASTER_PREFIXES.iter().any(|prefix| {
        normalized_lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(';') || rest.starts_with(','))
    })
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let bytes = after.as_bytes();
        // Scan ASCII entity characters (`#` / alphanumerics) until `;` without an
        // arbitrary byte cap so arbitrarily zero-padded numeric entities still decode.
        // Because `&` terminates the inner scan, each byte between `&`s is visited once (O(N)).
        let mut semi_pos = None;
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b';' {
                semi_pos = Some(idx);
                break;
            }
            if b != b'#' && !b.is_ascii_alphanumeric() {
                break;
            }
        }
        if let Some(semi) = semi_pos
            && let Some(ch) = decode_xml_entity(&after[..semi])
        {
            out.push(ch);
            rest = &after[semi + 1..];
            continue;
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_xml_entity(name: &str) -> Option<char> {
    if name.eq_ignore_ascii_case("amp") {
        return Some('&');
    }
    if name.eq_ignore_ascii_case("lt") {
        return Some('<');
    }
    if name.eq_ignore_ascii_case("gt") {
        return Some('>');
    }
    if name.eq_ignore_ascii_case("quot") {
        return Some('"');
    }
    if name.eq_ignore_ascii_case("apos") {
        return Some('\'');
    }
    if name.eq_ignore_ascii_case("colon") {
        return Some(':');
    }
    if name.eq_ignore_ascii_case("tab") {
        return Some('\t');
    }
    if name.eq_ignore_ascii_case("newline") {
        return Some('\n');
    }
    let num = name.strip_prefix('#')?;
    let (radix, digits) = match num.strip_prefix(['x', 'X']) {
        Some(hex) => (16, hex),
        None => (10, num),
    };
    if digits.is_empty() {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    let code = if trimmed.is_empty() {
        0
    } else {
        u32::from_str_radix(trimmed, radix).ok()?
    };
    char::from_u32(code)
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

        // Skip XML comments intact so tags inside comments do not affect element matching.
        if input[lt..].starts_with("<!--") {
            let end = input[lt + 4..]
                .find("-->")
                .map_or(input.len(), |pos| lt + 4 + pos + 3);
            out.push_str(&input[lt..end]);
            i = end;
            continue;
        }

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
    let is_script = local_tag_name(name).eq_ignore_ascii_case("script");
    let name_bytes = name.as_bytes();
    let mut depth = 1usize;
    let mut i = from;
    while let Some(rel) = input[i..].find('<') {
        let lt = i + rel;
        let is_close = input[lt..].strip_prefix("</").is_some_and(|rest| {
            let rest_bytes = rest.as_bytes();
            rest_bytes
                .get(..name_bytes.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(name_bytes))
                && rest_bytes
                    .get(name_bytes.len())
                    .is_some_and(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace())
        });
        let is_open =
            !is_script && !is_close && start_tag_name(input, lt).eq_ignore_ascii_case(name);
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

fn strip_attributes(input: &str, should_strip: fn(&str, Option<&str>) -> bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(rel) = input[i..].find('<') {
        let lt = i + rel;
        out.push_str(&input[i..lt]);
        if input[lt..].starts_with("<!--") {
            let end = input[lt + 4..]
                .find("-->")
                .map_or(input.len(), |pos| lt + 4 + pos + 3);
            out.push_str(&input[lt..end]);
            i = end;
            continue;
        }
        let name = start_tag_name(input, lt);
        match tag_end(input, lt) {
            Some(end) if !name.is_empty() => {
                out.push_str(&strip_tag_attributes(&input[lt..=end], should_strip));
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

/// Removes matching attributes from a single start tag, leaving every other byte intact.
fn strip_tag_attributes(tag: &str, should_strip: fn(&str, Option<&str>) -> bool) -> String {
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
        let mut attr_value: Option<&str> = None;
        if q < end && bytes[q] == b'=' {
            q += 1;
            while q < end && is_ws(bytes[q]) {
                q += 1;
            }
            if q < end && (bytes[q] == b'"' || bytes[q] == b'\'') {
                let quote = bytes[q];
                let val_start = q + 1;
                q = val_start;
                while q < end && bytes[q] != quote {
                    q += 1;
                }
                attr_value = Some(&tag[val_start..q]);
                q = (q + 1).min(end);
            } else {
                let val_start = q;
                while q < end && !is_ws(bytes[q]) && !(q + 1 == end && bytes[q] == b'/') {
                    q += 1;
                }
                attr_value = Some(&tag[val_start..q]);
            }
            p = q;
        }

        if should_strip(attr_name, attr_value) {
            out.push_str(tag[copied..attr_start].trim_end());
            if p < end && !is_ws(bytes[p]) && bytes[p] != b'/' {
                out.push(' ');
            }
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

    #[test]
    fn sanitize_svg_strips_scripts_foreign_objects_embeds_events_and_unsafe_hrefs() {
        let hostile = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" onload="alert(1)">
            <script>var s = "<script>"; alert(1);</script>
            <SCRIPT type="text/javascript">evil()</SCRIPT>
            <foreignObject width="100" height="100"><body xmlns="http://www.w3.org/1999/xhtml"><script>x()</script></body></foreignObject>
            <iframe src="https://evil.example">fallback</iframe>
            <object data="evil.swf">bad</object>
            <embed src="evil.swf"/>
            <a href="javascript:alert(1)" ONCLICK="steal()"><rect width="10" height="10" onmouseover=evil()/></a>
            <a xlink:href="  java&#x09;script:alert(2)"><circle r="5"/></a>
            <a href="&#106;avascript:alert(3)"><line x1="0" y1="0" x2="1" y2="1"/></a>
            <a href="vbscript:msgbox(1)"><path d="M0 0"/></a>
            <a href="data:text/html,&lt;script&gt;alert(1)&lt;/script&gt;"><text>bad</text></a>
            <image xlink:href="data:image/svg+xml;base64,PHN2Zz4=" width="10" height="10"/>
            <use xlink:href="#safe-icon" href="#also-safe" id="ok"/>
        </svg>"##;

        let sanitized = sanitize_svg(hostile);
        assert!(
            !sanitized.to_ascii_lowercase().contains("<script"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("foreignobject"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("<iframe"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("<object"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("<embed"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("onload"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("onclick"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("onmouseover"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("javascript:"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("vbscript:"),
            "{sanitized}"
        );
        assert!(
            !sanitized.to_ascii_lowercase().contains("data:text/html"),
            "{sanitized}"
        );
        assert!(
            !sanitized
                .to_ascii_lowercase()
                .contains("data:image/svg+xml"),
            "{sanitized}"
        );
        assert!(
            sanitized.contains("xlink:href=\"#safe-icon\""),
            "{sanitized}"
        );
        assert!(sanitized.contains("href=\"#also-safe\""), "{sanitized}");
        assert!(
            sanitized.contains("<rect width=\"10\" height=\"10\"/>"),
            "{sanitized}"
        );
        assert!(sanitized.contains("<circle r=\"5\"/>"), "{sanitized}");

        // minify_svg also enforces sanitization (including comment-splitting attempts).
        let minified =
            minify_svg("<svg onload='x()'><sc<!-- -->ript>bad()</script><circle r='3'/></svg>");
        assert_eq!(minified, "<svg><circle r='3'/></svg>");
    }

    #[test]
    fn sanitize_and_minify_svg_defeat_tag_splitting_padded_entities_animations_and_utf8() {
        // Nested tag-splitting (<scr<script/>ipt>) and editor-element splitting (<scr<metadata/>ipt>).
        let split_script = sanitize_svg("<svg><scr<script/>ipt>alert(1)</script><rect/></svg>");
        assert_eq!(split_script, "<svg><rect/></svg>");

        let split_meta = minify_svg(
            "<svg on<metadata/>load=\"evil()\"><scr<metadata/>ipt>x()</script><circle r=\"2\"/></svg>",
        );
        assert_eq!(split_meta, "<svg><circle r=\"2\"/></svg>");

        // Zero-padded numeric entities and HTML5 named entities (&Tab;, &NewLine;, &Colon;).
        let padded = sanitize_svg(concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">"#,
            r#"<a href="java&#00000000009;script:alert(1)"><rect/></a>"#,
            r#"<a xlink:href="java&Tab;script&Colon;alert(2)"><circle/></a>"#,
            r#"<a href="java&NewLine;script:alert(3)"><line/></a>"#,
            r#"<a href="data:application/xhtml+xml,<html/>"><path/></a>"#,
            r#"<a href="data:text/xml,<svg/>"><ellipse/></a>"#,
            r#"<image href="data:image/png;base64,iVBORw0KGgo="/>"#,
            r#"<set attributeName="href" to="javascript:alert(4)"/>"#,
            r#"<animate attributeName="href" values="javascript:alert(5)">inner</animate>"#,
            r#"<animateMotion path="M0 0"/>"#,
            r#"<animateTransform type="rotate"/>"#,
            r#"<handler>evil()</handler>"#,
            r##"<listener event="load" handler="#x"/>"##,
            r#"</svg>"#,
        ));
        assert!(!padded.contains("javascript:"), "{padded}");
        assert!(!padded.contains("application/xhtml+xml"), "{padded}");
        assert!(!padded.contains("text/xml"), "{padded}");
        assert!(!padded.contains("<set"), "{padded}");
        assert!(!padded.contains("<animate"), "{padded}");
        assert!(!padded.contains("<handler"), "{padded}");
        assert!(!padded.contains("<listener"), "{padded}");
        assert!(
            padded.contains(r#"<image href="data:image/png;base64,iVBORw0KGgo="/>"#),
            "{padded}"
        );

        // Non-ASCII UTF-8 char-boundary safety (must never panic).
        let utf8_attr = sanitize_svg("<svg><rect Ḁ=\"1\" width=\"5\"/></svg>");
        assert!(utf8_attr.contains("width=\"5\""), "{utf8_attr}");

        let utf8_script =
            sanitize_svg("<svg><script>var s=\"</a漢字>\";</script><circle r=\"1\"/></svg>");
        assert_eq!(utf8_script, "<svg><circle r=\"1\"/></svg>");

        // 9-deep nested tag-splitting exceeds MAX_SANITIZE_PASSES and must fail closed.
        let deep_split = format!(
            "<svg><scr{}<script/>{}ipt>alert(1)</script></svg>",
            "<scr".repeat(7),
            "ipt/>".repeat(7),
        );
        let deep_sanitized = sanitize_svg(&deep_split);
        assert!(deep_sanitized.is_empty(), "{deep_sanitized}");

        // 80-zero-padded numeric entity (> 64 bytes) must still decode and be stripped.
        let long_padded = format!(
            r#"<svg><a href="java&#{}9;script:alert(1)"><rect/></a></svg>"#,
            "0".repeat(80),
        );
        let long_sanitized = sanitize_svg(&long_padded);
        assert!(!long_sanitized.contains("href="), "{long_sanitized}");
    }
}
