//! Dedicated Technical Reference / Source / Man-Page / RFC / GNU Texinfo formatter.
//!
//! Bootstrap & systems packs (e.g. `bootstrap-os-compilers`: Collapse OS, Dusk OS,
//! TinyCC, Linux man-pages, GNU/POSIX Texinfo manuals, and IETF RFCs) contain four
//! distinct non-encyclopedia formats that look noisy or unnavigable in Wiki Article View:
//!
//! - **Unix Man Pages** (`<pre><code>...`): extracts standard uppercase section headings
//!   (`NAME`, `SYNOPSIS`, `DESCRIPTION`, `RETURN VALUE`, `ERRORS`, `EXAMPLES`, `SEE ALSO`)
//!   into anchored sections with a sidebar Table of Contents.
//! - **Source Code** (`<pre><code>...`): renders in a clean full-width monospace viewer
//!   with language/file badge and line count.
//! - **GNU Texinfo** (`@option{...}`, `@file{...}`, `@var{...}`, `@section ...`): converts
//!   raw Texinfo markup into semantic `<code>`, `<var>`, `<em>`, `<strong>`, and anchored
//!   `<h2>`/`<h3>` section headings with sidebar TOC.
//! - **IETF RFCs**: promotes `Abstract`, `Status of This Memo`, and numbered sections
//!   (`1. Introduction`, `2.1. ...`) into anchored `<h2>`/`<h3>` headings with sidebar TOC.

use std::collections::HashSet;

/// A single heading entry for the Technical Reference sidebar Contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TechTocEntry {
    pub level: u8,
    pub id: String,
    pub title: String,
}

/// Output of [`format_tech_doc_html`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedTechDoc {
    pub kind_label: String,
    pub kind_class: String,
    pub line_count: usize,
    pub body_html: String,
    pub toc: Vec<TechTocEntry>,
}

/// Returns `true` when a document should use the dedicated Technical Reference View.
#[must_use]
pub fn is_technical_doc(pack_id: &str, slug: &str, body_html: &str) -> bool {
    if pack_id.starts_with("bootstrap-")
        || slug.starts_with("ietf-rfcs-")
        || slug.starts_with("man-pages-")
    {
        return true;
    }
    let trimmed = body_html.trim();
    trimmed.starts_with("<pre><code>") && trimmed.ends_with("</code></pre>")
}

/// Formats a technical document (Man Page, Source Code, GNU Texinfo, or IETF RFC).
#[must_use]
pub fn format_tech_doc_html(slug: &str, raw_html: &str) -> FormattedTechDoc {
    let trimmed = raw_html.trim();

    // 1. Standalone <pre><code>...</code></pre> -> Man Page or Source Code.
    if let Some(inner) = strip_single_pre_code(trimmed) {
        let line_count = inner.lines().count();
        if is_man_page(slug, inner) {
            let (body_html, toc) = format_man_page(inner);
            return FormattedTechDoc {
                kind_label: "Man Page".to_owned(),
                kind_class: "tech-kind-man".to_owned(),
                line_count,
                body_html,
                toc,
            };
        }
        let lang = infer_source_language(slug);
        let kind_label = if lang.is_empty() {
            "Source Code".to_owned()
        } else {
            format!("Source · {lang}")
        };
        let body_html = format!(
            "<div class=\"tech-code-frame\"><pre class=\"tech-pre tech-code-pre\"><code>{inner}</code></pre></div>"
        );
        return FormattedTechDoc {
            kind_label,
            kind_class: "tech-kind-code".to_owned(),
            line_count,
            body_html,
            toc: Vec::new(),
        };
    }

    // 2. GNU Texinfo manual (contains @option{, @file{, @samp{, @var{, @section).
    if is_texinfo(slug, trimmed) {
        let (body_html, toc) = format_texinfo_html(trimmed);
        return FormattedTechDoc {
            kind_label: "GNU Texinfo".to_owned(),
            kind_class: "tech-kind-texi".to_owned(),
            line_count: 0,
            body_html,
            toc,
        };
    }

    // 3. IETF RFC.
    if is_rfc(slug, trimmed) {
        let (body_html, toc) = format_rfc_html(trimmed);
        return FormattedTechDoc {
            kind_label: "IETF RFC".to_owned(),
            kind_class: "tech-kind-rfc".to_owned(),
            line_count: 0,
            body_html,
            toc,
        };
    }

    // 4. General technical documentation.
    FormattedTechDoc {
        kind_label: "Technical Doc".to_owned(),
        kind_class: "tech-kind-doc".to_owned(),
        line_count: 0,
        body_html: trimmed.to_owned(),
        toc: Vec::new(),
    }
}

fn strip_single_pre_code(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix("<pre><code>")?;
    let inner = rest.strip_suffix("</code></pre>")?;
    // Ensure there isn't a second </pre> earlier (meaning multiple blocks).
    if inner.contains("</pre>") {
        return None;
    }
    Some(inner)
}

fn is_man_page(slug: &str, inner: &str) -> bool {
    if slug.contains("-man-man") || slug.starts_with("man-pages-") {
        return true;
    }
    let mut hits = 0usize;
    for line in inner.lines().take(80) {
        if matches!(
            line.trim_end(),
            "NAME" | "SYNOPSIS" | "DESCRIPTION" | "OPTIONS" | "RETURN VALUE" | "SEE ALSO"
        ) {
            hits += 1;
        }
    }
    hits >= 2
}

fn is_man_section_heading(line: &str) -> bool {
    if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let t = line.trim_end();
    if t.len() < 3 || t.len() > 48 {
        return false;
    }
    let has_upper = t.bytes().any(|b| b.is_ascii_uppercase());
    has_upper
        && t.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-' || b == b'/')
}

fn format_man_page(inner: &str) -> (String, Vec<TechTocEntry>) {
    let mut out = String::with_capacity(inner.len() + 512);
    let mut toc = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut buf = String::new();
    let mut in_section = false;

    let flush_buf = |out: &mut String, buf: &mut String, is_header: bool| {
        if buf.trim().is_empty() {
            buf.clear();
            return;
        }
        let cls = if is_header {
            "tech-pre tech-man-banner"
        } else {
            "tech-pre tech-man-pre"
        };
        out.push_str(&format!("<pre class=\"{cls}\"><code>{}</code></pre>", buf.trim_end()));
        buf.clear();
    };

    for line in inner.lines() {
        if is_man_section_heading(line) {
            flush_buf(&mut out, &mut buf, !in_section);
            if in_section {
                out.push_str("</section>\n");
            }
            let title = line.trim();
            let id = make_unique_id(title, &mut used_ids);
            toc.push(TechTocEntry {
                level: 2,
                id: id.clone(),
                title: title.to_owned(),
            });
            out.push_str(&format!(
                "<section class=\"tech-man-section\" id=\"{id}\"><h2 class=\"tech-man-heading\">{title}</h2>\n"
            ));
            in_section = true;
        } else {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(line);
        }
    }

    flush_buf(&mut out, &mut buf, !in_section);
    if in_section {
        out.push_str("</section>");
    }

    (out, toc)
}

fn infer_source_language(slug: &str) -> &'static str {
    if slug.ends_with("-c") || slug.ends_with("-h") {
        "C"
    } else if slug.ends_with("-cpp") || slug.ends_with("-cc") || slug.ends_with("-hpp") {
        "C++"
    } else if slug.ends_with("-rs") {
        "Rust"
    } else if slug.ends_with("-py") {
        "Python"
    } else if slug.ends_with("-sh") {
        "Shell"
    } else if slug.ends_with("-s") || slug.ends_with("-asm") {
        "Assembly"
    } else if slug.ends_with("-fth") || slug.ends_with("-fs") {
        "Forth"
    } else if slug.ends_with("-mk") || slug.ends_with("-makefile") {
        "Make"
    } else {
        ""
    }
}

fn is_texinfo(slug: &str, html: &str) -> bool {
    if slug.ends_with("-texi") || slug.ends_with("-texinfo") {
        return true;
    }
    html.contains("@option{") || html.contains("@file{") || html.contains("@samp{")
}

fn format_texinfo_html(html: &str) -> (String, Vec<TechTocEntry>) {
    let mut out = String::with_capacity(html.len() + 256);
    let mut toc = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();

    // First transform inline Texinfo commands globally.
    let expanded = expand_texinfo_inline(html);

    // Promote <p>@node ... @section Title ...</p> or <p>@subsection Title</p> into headings.
    let mut cursor = 0usize;
    while let Some(rel_p) = expanded[cursor..].find("<p>") {
        let p_start = cursor + rel_p;
        out.push_str(&expanded[cursor..p_start]);
        let content_start = p_start + 3;
        let Some(rel_end) = expanded[content_start..].find("</p>") else {
            out.push_str(&expanded[p_start..]);
            return (out, toc);
        };
        let content_end = content_start + rel_end;
        let inner = expanded[content_start..content_end].trim();

        if let Some((level, heading_title, remainder)) = extract_texinfo_heading(inner) {
            if !heading_title.is_empty() {
                let id = make_unique_id(&heading_title, &mut used_ids);
                if toc.len() < 120 {
                    toc.push(TechTocEntry {
                        level,
                        id: id.clone(),
                        title: heading_title.clone(),
                    });
                }
                let tag = if level <= 2 { "h2" } else { "h3" };
                out.push_str(&format!("<{tag} id=\"{id}\">{heading_title}</{tag}>"));
            }
            if !remainder.is_empty() {
                out.push_str("<p>");
                out.push_str(&remainder);
                out.push_str("</p>");
            }
        } else if is_texinfo_directive_only(inner) {
            // Skip bare @end table / @end smallexample / @cindex-only lines.
        } else {
            let cleaned = strip_texinfo_line_directives(inner);
            if !cleaned.is_empty() {
                out.push_str("<p>");
                out.push_str(&cleaned);
                out.push_str("</p>");
            }
        }
        cursor = content_end + 4;
    }
    out.push_str(&expanded[cursor..]);
    (out, toc)
}

fn expand_texinfo_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 128);
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'@' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'{' => {
                    out.push('{');
                    i += 2;
                    continue;
                }
                b'}' => {
                    out.push('}');
                    i += 2;
                    continue;
                }
                b'@' => {
                    out.push('@');
                    i += 2;
                    continue;
                }
                _ => {}
            }
            if let Some((consumed, rendered)) = try_expand_texi_cmd(&input[i..]) {
                out.push_str(&rendered);
                i += consumed;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn try_expand_texi_cmd(slice: &str) -> Option<(usize, String)> {
    let rest = slice.strip_prefix('@')?;
    let brace_pos = rest.find('{')?;
    let cmd = &rest[..brace_pos];
    if cmd.is_empty() || !cmd.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }

    // Find matching closing '}' with simple nesting support.
    let arg_start = brace_pos + 1;
    let mut depth = 1usize;
    let mut end = None;
    for (idx, ch) in rest[arg_start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(arg_start + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let arg_end = end?;
    let inner = expand_texinfo_inline(&rest[arg_start..arg_end]);
    let consumed = 1 + arg_end + 1;

    let rendered = match cmd {
        "option" | "code" | "samp" | "file" | "env" | "command" | "kbd" | "key" | "t" => {
            format!("<code>{inner}</code>")
        }
        "var" => format!("<var>{inner}</var>"),
        "emph" | "i" | "cite" | "dfn" => format!("<em>{inner}</em>"),
        "strong" | "b" => format!("<strong>{inner}</strong>"),
        "xref" | "pxref" | "ref" => format!("<em>See {inner}</em>"),
        "w" | "asis" | "r" => inner,
        _ => return None,
    };
    Some((consumed, rendered))
}

fn extract_texinfo_heading(inner: &str) -> Option<(u8, String, String)> {
    for (marker, level) in [
        ("@chapter ", 2u8),
        ("@section ", 2u8),
        ("@unnumbered ", 2u8),
        ("@appendix ", 2u8),
        ("@subsection ", 3u8),
        ("@subsubsection ", 3u8),
    ] {
        if let Some(pos) = inner.find(marker) {
            let after = &inner[pos + marker.len()..];
            // Heading ends at next '@' directive (e.g. `@cindex`) or end of paragraph.
            let title_end = after.find(" @").unwrap_or(after.len());
            let title = after[..title_end].trim().to_owned();
            return Some((level, title, String::new()));
        }
    }
    None
}

fn is_texinfo_directive_only(inner: &str) -> bool {
    matches!(
        inner,
        "@end table"
            | "@end smallexample"
            | "@end example"
            | "@end itemize"
            | "@end enumerate"
            | "@end deftypefn"
            | "@end group"
            | "@group"
            | "@smallexample"
            | "@example"
    )
}

fn strip_texinfo_line_directives(inner: &str) -> String {
    let mut text = inner.to_owned();
    for prefix in [
        "@table @gcctabopt ",
        "@table @code ",
        "@table @samp ",
        "@table @option ",
        "@smallexample ",
        "@end smallexample",
        "@end table",
    ] {
        if text.contains(prefix) {
            text = text.replace(prefix, "");
        }
    }
    // Strip leading `@opindex foo @item bar` -> `<strong>bar</strong>`
    if let Some(item_pos) = text.find("@item ") {
        let after_item = text[item_pos + 6..].trim();
        let before = text[..item_pos].trim();
        if before.is_empty()
            || before.starts_with("@opindex ")
            || before.starts_with("@cindex ")
            || before.starts_with("@findex ")
        {
            return format!("<strong>•</strong> {after_item}");
        }
    }
    text.trim().to_owned()
}

fn is_rfc(slug: &str, html: &str) -> bool {
    slug.starts_with("ietf-rfcs-") || html.contains("Request for Comments:")
}

fn format_rfc_html(html: &str) -> (String, Vec<TechTocEntry>) {
    let mut out = String::with_capacity(html.len() + 256);
    let mut toc = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut cursor = 0usize;

    while let Some(rel_p) = html[cursor..].find("<p>") {
        let p_start = cursor + rel_p;
        out.push_str(&html[cursor..p_start]);
        let content_start = p_start + 3;
        let Some(rel_end) = html[content_start..].find("</p>") else {
            out.push_str(&html[p_start..]);
            return (out, toc);
        };
        let content_end = content_start + rel_end;
        let inner = html[content_start..content_end].trim();

        // Strip empty UTF-8 BOM paragraphs (`<p>\u{feff}</p>`).
        if inner.trim_matches('\u{feff}').is_empty() {
            cursor = content_end + 4;
            continue;
        }

        if let Some(level) = detect_rfc_heading_level(inner) {
            let id = make_unique_id(inner, &mut used_ids);
            if toc.len() < 120 {
                toc.push(TechTocEntry {
                    level,
                    id: id.clone(),
                    title: inner.to_owned(),
                });
            }
            let tag = if level <= 2 { "h2" } else { "h3" };
            out.push_str(&format!("<{tag} id=\"{id}\">{inner}</{tag}>"));
        } else {
            out.push_str(&html[p_start..content_end + 4]);
        }
        cursor = content_end + 4;
    }
    out.push_str(&html[cursor..]);
    (out, toc)
}

fn detect_rfc_heading_level(text: &str) -> Option<u8> {
    if text.len() > 96 || text.contains('<') || text.ends_with('.') {
        return None;
    }
    if matches!(
        text,
        "Abstract"
            | "Status of This Memo"
            | "Copyright Notice"
            | "Table of Contents"
            | "Security Considerations"
            | "IANA Considerations"
            | "References"
            | "Normative References"
            | "Informative References"
            | "Acknowledgements"
            | "Authors' Addresses"
    ) {
        return Some(2);
    }

    // Match numbered RFC section headings like `1. Introduction` or `2.3. Client IDs`
    let first_space = text.find(' ')?;
    let num_part = &text[..first_space];
    let title_part = text[first_space + 1..].trim();
    if title_part.len() < 3 || !title_part.chars().next()?.is_ascii_uppercase() {
        return None;
    }
    // Reject table-of-contents lines with multiple dotted numbers (`1.1. ... 1.2. ...`)
    if title_part.contains(" 1.") || title_part.contains(" 2.") || title_part.contains("....") {
        return None;
    }
    let clean_num = num_part.trim_end_matches('.');
    if clean_num.is_empty()
        || !clean_num
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.')
        || !clean_num.bytes().next()?.is_ascii_digit()
    {
        return None;
    }
    let dots = clean_num.bytes().filter(|&b| b == b'.').count();
    if dots == 0 {
        Some(2)
    } else if dots == 1 {
        Some(3)
    } else {
        None
    }
}

fn make_unique_id(title: &str, used: &mut HashSet<String>) -> String {
    let mut base = String::with_capacity(title.len());
    let mut last_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !base.is_empty() {
            base.push('-');
            last_dash = true;
        }
    }
    let base = base.trim_end_matches('-');
    let base = if base.is_empty() { "section" } else { base };
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    for n in 2..=1000 {
        let cand = format!("{base}-{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
    }
    format!("{base}-x")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_man_page_with_section_toc() {
        let raw = "<pre><code>openat2(2) System Calls Manual openat2(2)\n\nNAME\n     openat2 - open a file\n\nSYNOPSIS\n     #include &lt;fcntl.h&gt;\n\nDESCRIPTION\n     Opens a file.\n</code></pre>";
        let res = format_tech_doc_html("man-pages-6-man-man2-openat2-2", raw);
        assert_eq!(res.kind_label, "Man Page");
        assert_eq!(res.toc.len(), 3);
        assert_eq!(res.toc[0].title, "NAME");
        assert_eq!(res.toc[1].title, "SYNOPSIS");
        assert_eq!(res.toc[2].title, "DESCRIPTION");
        assert!(res.body_html.contains("id=\"name\""));
    }

    #[test]
    fn formats_texinfo_inline_commands_and_headings() {
        let raw = "<p>@node Code Gen @section Code Generation Options @cindex code gen</p><p>Pass @option{-B} with @file{/usr/lib} and @var{dir} using @{braces@}.</p>";
        let res = format_tech_doc_html("gcc-14-gcc-doc-invoke-texi", raw);
        assert_eq!(res.kind_label, "GNU Texinfo");
        assert_eq!(res.toc.len(), 1);
        assert_eq!(res.toc[0].title, "Code Generation Options");
        assert!(res.body_html.contains("<code>-B</code>"));
        assert!(res.body_html.contains("<code>/usr/lib</code>"));
        assert!(res.body_html.contains("<var>dir</var>"));
        assert!(res.body_html.contains("{braces}"));
    }

    #[test]
    fn formats_rfc_sections_and_strips_bom() {
        let raw = "<p>\u{feff}</p><p>Abstract</p><p>This memo defines NFSv4.1.</p><p>1. Introduction</p><p>1.1. Scope</p>";
        let res = format_tech_doc_html("ietf-rfcs-rfc8881", raw);
        assert_eq!(res.kind_label, "IETF RFC");
        assert_eq!(res.toc.len(), 3);
        assert_eq!(res.toc[0].title, "Abstract");
        assert_eq!(res.toc[1].title, "1. Introduction");
        assert_eq!(res.toc[2].level, 3);
        assert!(!res.body_html.contains('\u{feff}'));
    }

    #[test]
    fn formats_source_code_with_language_and_line_count() {
        let raw = "<pre><code>int main(void) {\n    return 0;\n}</code></pre>";
        let res = format_tech_doc_html("tcc-0-arm-asm-c", raw);
        assert_eq!(res.kind_label, "Source · C");
        assert_eq!(res.line_count, 3);
        assert!(res.body_html.contains("tech-code-frame"));
    }
}
