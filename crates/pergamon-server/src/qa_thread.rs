//! Dedicated Q&A Thread HTML formatter, metadata parser, and answer-jump TOC extractor.
//!
//! Stack Exchange `.perg` packs store [`DocType::Qa`](pergamon_core::DocType::Qa) documents
//! with structured `<section class="qa-question">`, `<section class="qa-answer [is-accepted]">`,
//! and `<ul class="qa-comments">` markup plus JSON metadata (`post_id`, `score`, `answer_count`,
//! `accepted_answer_id`, `tags`).
//!
//! At render time this module transforms that raw markup into a dedicated Q&A Thread View:
//! - Parses `metadata_json` for vote score, answer count, accepted status, and tags.
//! - Detects synthetic Stack Exchange author IDs (`user-12345`) so UI cards and headers can
//!   suppress noisy numeric placeholders.
//! - Splits the question and each answer into two-column cards with a dedicated vote/accepted
//!   gutter and clean prose column, removing redundant raw `<h2>Accepted Answer (Score: N)</h2>`
//!   headings.
//! - Formats Stack Exchange comment mini-Markdown (`` `code` ``, `[text](url)`, `**bold**`,
//!   `*italic*`) and displays positive comment vote counts.
//! - Wraps wide `<table>` elements for horizontal overflow scrolling and tags external links.
//! - Builds a sidebar navigation TOC (`Question`, `Accepted Answer`, `Answer #2`, ...).

use serde::Deserialize;

/// Parsed Stack Exchange metadata from `DocumentRecord::metadata_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QaMeta {
    pub post_id: Option<i64>,
    pub score: i64,
    pub answer_count: usize,
    pub has_accepted_answer: bool,
    pub tags: Vec<String>,
}

#[derive(Deserialize)]
struct RawQaMeta {
    #[serde(default)]
    post_id: Option<i64>,
    #[serde(default)]
    score: i64,
    #[serde(default)]
    answer_count: usize,
    #[serde(default)]
    accepted_answer_id: Option<i64>,
    #[serde(default)]
    tags: Vec<String>,
}

/// Parses Stack Exchange Q&A metadata JSON if present and valid.
#[must_use]
pub fn parse_qa_metadata(metadata_json: Option<&str>) -> Option<QaMeta> {
    let raw = metadata_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: RawQaMeta = serde_json::from_str(raw).ok()?;
    let mut tags = Vec::new();
    for raw_tag in parsed.tags {
        for part in raw_tag.split(['|', '<', '>']) {
            let clean = part.trim();
            if !clean.is_empty() && !tags.iter().any(|t: &String| t == clean) {
                tags.push(clean.to_owned());
            }
        }
    }
    Some(QaMeta {
        post_id: parsed.post_id,
        score: parsed.score,
        answer_count: parsed.answer_count,
        has_accepted_answer: parsed.accepted_answer_id.is_some(),
        tags,
    })
}

/// Returns `true` for synthetic Stack Exchange numeric user placeholders like `user-91919`.
#[must_use]
pub fn is_synthetic_se_author(author: &str) -> bool {
    let trimmed = author.trim();
    if let Some(rest) = trimmed.strip_prefix("user-") {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    } else {
        false
    }
}

/// A single entry in the Q&A sidebar jump navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaTocEntry {
    pub id: String,
    pub title: String,
    pub is_accepted: bool,
}

/// Output of [`format_qa_thread_html`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedQaThread {
    pub body_html: String,
    pub toc: Vec<QaTocEntry>,
    pub question_score: i64,
    pub rendered_answer_count: usize,
    pub has_accepted_answer: bool,
}

struct ParsedSection<'a> {
    is_question: bool,
    is_accepted: bool,
    score: i64,
    inner_html: &'a str,
}

/// Formats a `DocType::Qa` document body for Pergamon's dedicated Q&A Thread View.
#[must_use]
pub fn format_qa_thread_html(raw_html: &str, meta: Option<&QaMeta>) -> FormattedQaThread {
    let sections = extract_qa_sections(raw_html);
    if sections.is_empty() {
        let fallback = tag_external_links(&wrap_tables(raw_html));
        return FormattedQaThread {
            body_html: fallback,
            toc: Vec::new(),
            question_score: meta.map_or(0, |m| m.score),
            rendered_answer_count: meta.map_or(0, |m| m.answer_count),
            has_accepted_answer: meta.is_some_and(|m| m.has_accepted_answer),
        };
    }

    let mut out = String::with_capacity(raw_html.len() + 1024);
    let mut toc = Vec::new();
    let mut question_score = meta.map_or(0, |m| m.score);
    let mut answer_sections: Vec<ParsedSection<'_>> = Vec::new();
    let mut has_accepted = meta.is_some_and(|m| m.has_accepted_answer);

    for sec in sections {
        if sec.is_question {
            question_score = sec.score;
            let (body_part, comments_html) = split_and_format_comments(sec.inner_html);
            let clean_body = tag_external_links(&wrap_tables(&body_part));
            toc.push(QaTocEntry {
                id: "question".to_owned(),
                title: format!("Question ({})", format_signed_score(sec.score)),
                is_accepted: false,
            });

            out.push_str(&format!(
                "<section class=\"qa-post qa-question\" id=\"question\" data-score=\"{score}\">\
                 <div class=\"qa-vote-col\" aria-label=\"Question score {score}\">\
                   <span class=\"qa-vote-score\">{score}</span>\
                   <span class=\"qa-vote-label\">votes</span>\
                 </div>\
                 <div class=\"qa-post-body\">\
                   <div class=\"prose qa-prose\">{clean_body}</div>\
                   {comments_html}\
                 </div>\
                 </section>",
                score = sec.score,
            ));
        } else {
            if sec.is_accepted {
                has_accepted = true;
            }
            answer_sections.push(sec);
        }
    }

    let rendered_answer_count = answer_sections.len();
    let display_answer_count = meta
        .map(|m| m.answer_count.max(rendered_answer_count))
        .unwrap_or(rendered_answer_count);

    if !answer_sections.is_empty() {
        let label = if display_answer_count == 1 {
            "1 Answer".to_owned()
        } else if display_answer_count > rendered_answer_count {
            format!("{rendered_answer_count} of {display_answer_count} Answers")
        } else {
            format!("{display_answer_count} Answers")
        };
        out.push_str(&format!(
            "\n<div class=\"qa-answers-bar\" id=\"answers\">\
             <h2 class=\"qa-answers-heading\">{label}</h2>\
             <span class=\"qa-answers-hint\">Sorted by accepted &amp; highest votes</span>\
             </div>"
        ));

        for (idx, ans) in answer_sections.into_iter().enumerate() {
            let num = idx + 1;
            let anchor_id = format!("answer-{num}");
            let stripped_inner = strip_leading_answer_heading(ans.inner_html);
            let (body_part, comments_html) = split_and_format_comments(stripped_inner);
            let clean_body = tag_external_links(&wrap_tables(&body_part));

            let toc_title = if ans.is_accepted {
                format!("Accepted Answer ({})", format_signed_score(ans.score))
            } else {
                format!("Answer #{num} ({})", format_signed_score(ans.score))
            };
            toc.push(QaTocEntry {
                id: anchor_id.clone(),
                title: toc_title,
                is_accepted: ans.is_accepted,
            });

            let accepted_class = if ans.is_accepted { " is-accepted" } else { "" };
            let accepted_mark = if ans.is_accepted {
                "<span class=\"qa-accepted-mark\" title=\"Accepted answer\" aria-label=\"Accepted answer\">&#10003;</span>"
            } else {
                ""
            };
            let header_badge = if ans.is_accepted {
                format!(
                    "<div class=\"qa-answer-head\">\
                     <span class=\"qa-accepted-badge\">&#10003; Accepted Answer</span>\
                     <span class=\"qa-mobile-score\">{} votes</span>\
                     </div>",
                    ans.score
                )
            } else {
                format!(
                    "<div class=\"qa-answer-head\">\
                     <span class=\"qa-answer-num\">Answer #{num}</span>\
                     <span class=\"qa-mobile-score\">{} votes</span>\
                     </div>",
                    ans.score
                )
            };

            out.push_str(&format!(
                "\n<section class=\"qa-post qa-answer{accepted_class}\" id=\"{anchor_id}\" data-score=\"{score}\">\
                 <div class=\"qa-vote-col\" aria-label=\"Answer score {score}\">\
                   <span class=\"qa-vote-score\">{score}</span>\
                   <span class=\"qa-vote-label\">votes</span>\
                   {accepted_mark}\
                 </div>\
                 <div class=\"qa-post-body\">\
                   {header_badge}\
                   <div class=\"prose qa-prose\">{clean_body}</div>\
                   {comments_html}\
                 </div>\
                 </section>",
                score = ans.score,
            ));
        }
    }

    FormattedQaThread {
        body_html: out,
        toc,
        question_score,
        rendered_answer_count,
        has_accepted_answer: has_accepted,
    }
}

fn format_signed_score(score: i64) -> String {
    if score > 0 {
        format!("+{score}")
    } else {
        score.to_string()
    }
}

/// Extracts top-level `<section class="qa-question|qa-answer ...">...</section>` blocks.
fn extract_qa_sections(html: &str) -> Vec<ParsedSection<'_>> {
    let mut sections = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_start) = html[cursor..].find("<section") {
        let start = cursor + rel_start;
        let Some(rel_tag_end) = html[start..].find('>') else {
            break;
        };
        let tag_end = start + rel_tag_end;
        let open_tag = &html[start..=tag_end];

        let is_question = open_tag.contains("qa-question");
        let is_answer = open_tag.contains("qa-answer");
        if !is_question && !is_answer {
            cursor = tag_end + 1;
            continue;
        }

        let is_accepted = open_tag.contains("is-accepted");
        let score = extract_data_score(open_tag).unwrap_or(0);

        // Find matching </section> accounting for any nested <section> tags.
        let inner_start = tag_end + 1;
        let mut depth = 1usize;
        let mut scan = inner_start;
        let mut close_start = None;
        while scan < html.len() {
            let next_open = html[scan..].find("<section");
            let next_close = html[scan..].find("</section>");
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    scan += o + 8;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        close_start = Some(scan + c);
                        break;
                    }
                    scan += c + 10;
                }
                _ => break,
            }
        }

        let Some(inner_end) = close_start else {
            break;
        };

        sections.push(ParsedSection {
            is_question,
            is_accepted,
            score,
            inner_html: &html[inner_start..inner_end],
        });
        cursor = inner_end + "</section>".len();
    }

    sections
}

fn extract_data_score(tag: &str) -> Option<i64> {
    let marker = "data-score=\"";
    let start = tag.find(marker)? + marker.len();
    let end = tag[start..].find('"')?;
    tag[start..start + end].trim().parse::<i64>().ok()
}

/// Strips the synthetic `<h2 ...>Accepted Answer (Score: N)</h2>` or
/// `<h2 ...>Answer (Score: N)</h2>` heading emitted at the start of an answer section.
fn strip_leading_answer_heading(inner: &str) -> &str {
    let trimmed = inner.trim_start();
    if !trimmed.starts_with("<h2") {
        return inner;
    }
    let Some(open_end) = trimmed.find('>') else {
        return inner;
    };
    let Some(close_rel) = trimmed[open_end + 1..].find("</h2>") else {
        return inner;
    };
    let heading_text = trimmed[open_end + 1..open_end + 1 + close_rel].trim();
    if heading_text.starts_with("Accepted Answer (Score:")
        || heading_text.starts_with("Answer (Score:")
    {
        &trimmed[open_end + 1 + close_rel + "</h2>".len()..]
    } else {
        inner
    }
}

/// Splits out the trailing `<ul class="qa-comments">...</ul>` (if present) and renders
/// it with vote badges and inline Stack Exchange comment mini-Markdown.
fn split_and_format_comments(inner: &str) -> (String, String) {
    let marker = "<ul class=\"qa-comments\">";
    let Some(start) = inner.find(marker) else {
        return (inner.to_owned(), String::new());
    };
    let list_inner_start = start + marker.len();
    let Some(rel_end) = inner[list_inner_start..].find("</ul>") else {
        return (inner.to_owned(), String::new());
    };
    let list_inner_end = list_inner_start + rel_end;
    let list_inner = &inner[list_inner_start..list_inner_end];

    let mut body = String::with_capacity(inner.len());
    body.push_str(&inner[..start]);
    body.push_str(&inner[list_inner_end + "</ul>".len()..]);

    let mut items_html = String::new();
    let mut count = 0usize;
    let mut cursor = 0usize;
    while let Some(rel_li) = list_inner[cursor..].find("<li") {
        let li_start = cursor + rel_li;
        let Some(rel_gt) = list_inner[li_start..].find('>') else {
            break;
        };
        let open_tag = &list_inner[li_start..=li_start + rel_gt];
        let content_start = li_start + rel_gt + 1;
        let Some(rel_close) = list_inner[content_start..].find("</li>") else {
            break;
        };
        let content_end = content_start + rel_close;
        let raw_comment = &list_inner[content_start..content_end];
        let score = extract_data_score(open_tag).unwrap_or(0);

        let formatted_comment = format_comment_mini_markdown(raw_comment);
        let score_html = if score > 0 {
            format!("<span class=\"qa-comment-score\" title=\"{score} votes\">{score}</span>")
        } else {
            "<span class=\"qa-comment-score is-empty\" aria-hidden=\"true\"></span>".to_owned()
        };

        items_html.push_str(&format!(
            "<li class=\"qa-comment-item\">{score_html}<span class=\"qa-comment-text\">{formatted_comment}</span></li>"
        ));
        count += 1;
        cursor = content_end + "</li>".len();
    }

    if count == 0 {
        return (body, String::new());
    }

    let heading = if count == 1 {
        "1 comment".to_owned()
    } else {
        format!("{count} comments")
    };
    let comments_wrap = format!(
        "<div class=\"qa-comments-wrap\">\
         <div class=\"qa-comments-label\">{heading}</div>\
         <ul class=\"qa-comments\">{items_html}</ul>\
         </div>"
    );
    (body, comments_wrap)
}

/// Converts Stack Exchange comment mini-Markdown inside already HTML-escaped text:
/// - `` `inline code` `` -> `<code>inline code</code>`
/// - `[label](https://...)` -> `<a href="..." class="wiki-ext-link" target="_blank" rel="noopener noreferrer">label</a>`
/// - `**bold**` -> `<strong>bold</strong>`
/// - `*italic*` -> `<em>italic</em>`
fn format_comment_mini_markdown(escaped: &str) -> String {
    let mut out = String::with_capacity(escaped.len() + 32);
    let bytes = escaped.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // 1. Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(rel_end) = escaped[i + 1..].find('`') {
                let code = &escaped[i + 1..i + 1 + rel_end];
                if !code.is_empty() {
                    out.push_str("<code>");
                    out.push_str(code);
                    out.push_str("</code>");
                    i += rel_end + 2;
                    continue;
                }
            }
        }

        // 2. Markdown link: [label](http(s)://url)
        if bytes[i] == b'[' {
            if let Some((consumed, rendered)) = parse_comment_link(&escaped[i..]) {
                out.push_str(&rendered);
                i += consumed;
                continue;
            }
        }

        // 3. Bold: **text**
        if escaped[i..].starts_with("**") {
            if let Some(rel_end) = escaped[i + 2..].find("**") {
                let inner = &escaped[i + 2..i + 2 + rel_end];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    out.push_str("<strong>");
                    out.push_str(inner);
                    out.push_str("</strong>");
                    i += rel_end + 4;
                    continue;
                }
            }
        }

        // 4. Italic: *text* (avoid matching standalone multiplication like `2 * 3`)
        if bytes[i] == b'*'
            && !escaped[i..].starts_with("**")
            && i + 1 < bytes.len()
            && !bytes[i + 1].is_ascii_whitespace()
        {
            if let Some(rel_end) = escaped[i + 1..].find('*') {
                let inner = &escaped[i + 1..i + 1 + rel_end];
                if !inner.is_empty() && !inner.ends_with(' ') && !inner.contains('\n') {
                    out.push_str("<em>");
                    out.push_str(inner);
                    out.push_str("</em>");
                    i += rel_end + 2;
                    continue;
                }
            }
        }

        let ch = escaped[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_comment_link(slice: &str) -> Option<(usize, String)> {
    let close_bracket = slice[1..].find(']')? + 1;
    if !slice[close_bracket + 1..].starts_with('(') {
        return None;
    }
    let url_start = close_bracket + 2;
    let close_paren = slice[url_start..].find(')')? + url_start;

    let label = &slice[1..close_bracket];
    let url = slice[url_start..close_paren].trim();
    if label.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
        return None;
    }
    // Reject whitespace or quote characters inside the URL for safety.
    if url.contains(char::is_whitespace) || url.contains('"') || url.contains('<') {
        return None;
    }

    let html = format!(
        "<a href=\"{url}\" class=\"wiki-ext-link\" target=\"_blank\" rel=\"noopener noreferrer\">{label}</a>"
    );
    Some((close_paren + 1, html))
}

/// Wraps top-level `<table>...</table>` blocks in `<div class="wiki-table-wrap">` for horizontal scroll.
fn wrap_tables(html: &str) -> String {
    if !html.contains("<table") {
        return html.to_owned();
    }
    let mut out = String::with_capacity(html.len() + 64);
    let mut cursor = 0usize;

    while let Some(rel_start) = html[cursor..].find("<table") {
        let start = cursor + rel_start;
        out.push_str(&html[cursor..start]);

        let mut depth = 0usize;
        let mut scan = start;
        let mut end = None;
        while scan < html.len() {
            let next_open = html[scan..].find("<table");
            let next_close = html[scan..].find("</table>");
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    scan += o + 6;
                }
                (_, Some(c)) => {
                    depth = depth.saturating_sub(1);
                    scan += c + 8;
                    if depth == 0 {
                        end = Some(scan);
                        break;
                    }
                }
                _ => break,
            }
        }

        if let Some(table_end) = end {
            out.push_str("<div class=\"wiki-table-wrap\">");
            out.push_str(&html[start..table_end]);
            out.push_str("</div>");
            cursor = table_end;
        } else {
            out.push_str(&html[start..]);
            return out;
        }
    }

    out.push_str(&html[cursor..]);
    out
}

/// Tags external `http://` / `https://` anchor tags with `.wiki-ext-link` and safe target attrs.
fn tag_external_links(html: &str) -> String {
    if !html.contains("<a ") {
        return html.to_owned();
    }
    let mut out = String::with_capacity(html.len() + 64);
    let mut cursor = 0usize;

    while let Some(rel_a) = html[cursor..].find("<a ") {
        let a_start = cursor + rel_a;
        out.push_str(&html[cursor..a_start]);
        let Some(rel_gt) = html[a_start..].find('>') else {
            out.push_str(&html[a_start..]);
            return out;
        };
        let a_end = a_start + rel_gt;
        let tag = &html[a_start..=a_end];
        let is_ext = tag.contains("href=\"http://")
            || tag.contains("href=\"https://")
            || tag.contains("href='http://")
            || tag.contains("href='https://");

        if is_ext && !tag.contains("wiki-ext-link") {
            out.push_str(&tag[..tag.len() - 1]);
            out.push_str(" class=\"wiki-ext-link\" target=\"_blank\" rel=\"noopener noreferrer\">");
        } else {
            out.push_str(tag);
        }
        cursor = a_end + 1;
    }

    out.push_str(&html[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qa_metadata_json() {
        let json = r#"{"post_id":49328,"score":476,"answer_count":12,"accepted_answer_id":49330,"tags":["serverfault","|networking|subnet|ipv4|"]}"#;
        let meta = parse_qa_metadata(Some(json)).expect("parse qa meta");
        assert_eq!(meta.post_id, Some(49328));
        assert_eq!(meta.score, 476);
        assert_eq!(meta.answer_count, 12);
        assert!(meta.has_accepted_answer);
        assert_eq!(meta.tags, vec!["serverfault", "networking", "subnet", "ipv4"]);
    }

    #[test]
    fn detects_synthetic_se_author_ids() {
        assert!(is_synthetic_se_author("user-91919"));
        assert!(is_synthetic_se_author("user-1"));
        assert!(!is_synthetic_se_author("user-alice"));
        assert!(!is_synthetic_se_author("Charles Dickens"));
        assert!(!is_synthetic_se_author("user-"));
    }

    #[test]
    fn formats_question_answers_comments_and_toc() {
        let raw = r#"<section class="qa-question" data-score="476"><p>How does subnetting work?</p><ul class="qa-comments"><li data-score="3">See [this guide](https://example.com/guide) and run `ip addr`.</li><li data-score="0">Also **very** *useful*.</li></ul></section>
<section class="qa-answer is-accepted" data-score="689"><h2 id="accepted-answer-score-689">Accepted Answer (Score: 689)</h2><p>Subnets divide IP ranges.</p></section>
<section class="qa-answer" data-score="12"><h2 id="answer-score-12">Answer (Score: 12)</h2><p>Another angle with <a href="https://en.wikipedia.org/wiki/NAT">Wikipedia</a>.</p></section>"#;

        let formatted = format_qa_thread_html(raw, None);
        assert_eq!(formatted.question_score, 476);
        assert_eq!(formatted.rendered_answer_count, 2);
        assert!(formatted.has_accepted_answer);
        assert_eq!(formatted.toc.len(), 3);
        assert_eq!(formatted.toc[0].id, "question");
        assert_eq!(formatted.toc[1].id, "answer-1");
        assert!(formatted.toc[1].is_accepted);
        assert_eq!(formatted.toc[2].id, "answer-2");

        // Raw synthetic h2 headings are stripped
        assert!(!formatted.body_html.contains("Accepted Answer (Score: 689)"));
        assert!(!formatted.body_html.contains("Answer (Score: 12)"));

        // Accepted badge & vote gutters present
        assert!(formatted.body_html.contains("qa-accepted-badge"));
        assert!(formatted.body_html.contains("qa-vote-score"));

        // Comment mini-Markdown rendered
        assert!(
            formatted
                .body_html
                .contains("<a href=\"https://example.com/guide\" class=\"wiki-ext-link\"")
        );
        assert!(formatted.body_html.contains("<code>ip addr</code>"));
        assert!(formatted.body_html.contains("<strong>very</strong>"));
        assert!(formatted.body_html.contains("<em>useful</em>"));
        assert!(formatted.body_html.contains("qa-comment-score"));

        // External links in answer body tagged
        assert!(
            formatted
                .body_html
                .contains("href=\"https://en.wikipedia.org/wiki/NAT\" class=\"wiki-ext-link\"")
        );
    }
}
