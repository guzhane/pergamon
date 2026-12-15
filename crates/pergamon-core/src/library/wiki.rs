//! Revisioned local wiki and field notes with append-only history, line-based LCS diffs,
//! sanitized Markdown rendering, and FTS5 indexing (`fts_local`).

use std::io::{Error as IoError, ErrorKind};

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, html};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{
    LibraryDb, decode_taxonomy_json, encode_taxonomy_json, utc_now_iso8601, uuidv7, write_tx,
};
use crate::pack::reader::sanitize_fts_query;

/// Default author attribution for anonymous post-collapse contributors.
pub const DEFAULT_WIKI_AUTHOR: &str = "Community Contributor";

/// Maximum ASCII slug length produced by [`slugify_wiki_title`].
pub const MAX_WIKI_SLUG_LEN: usize = 80;

/// Maximum Markdown body size accepted for a wiki article revision (256 KiB).
pub const MAX_WIKI_BODY_BYTES: usize = 256 * 1024;

/// Maximum title length in Unicode scalar values.
const MAX_WIKI_TITLE_CHARS: usize = 200;

/// Maximum summary length in Unicode scalar values.
const MAX_SUMMARY_CHARS: usize = 220;

/// Maximum DP cell budget for LCS diff before falling back to whole-hunk replace (Pi-safe).
const MAX_LCS_DP_CELLS: usize = 2_000_000;

/// Metadata record for a local wiki / field-note article stored in `wiki_articles`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiArticle {
    pub article_id: String,
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub taxonomy: Vec<String>,
    pub current_rev_id: Option<String>,
    pub has_conflict: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// An immutable append-only revision stored in `wiki_revisions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiRevision {
    pub rev_id: String,
    pub article_id: String,
    pub parent_rev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_parent_rev_id: Option<String>,
    pub author_name: String,
    pub body_md: String,
    pub change_note: String,
    pub is_conflict: bool,
    pub created_at: String,
}

/// A wiki article paired with its current revision and sanitized HTML body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiArticleWithBody {
    pub article: WikiArticle,
    pub revision: WikiRevision,
    pub body_html: String,
}

/// A single line in a line-based revision diff produced by [`diff_lines`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WikiDiffLine {
    Context(String),
    Added(String),
    Removed(String),
}

/// A ranked FTS5 search hit from `fts_local` (local wiki articles or user uploads).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalSearchHit {
    pub kind: String,
    pub item_id: String,
    pub slug: String,
    pub title: String,
    pub author: String,
    pub summary: String,
    pub score: f64,
}

/// Converts an arbitrary title or slug candidate into ASCII lowercase kebab-case,
/// bounded to at most 80 characters with no leading, trailing, or consecutive hyphens.
#[must_use]
pub fn slugify_wiki_title(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_WIKI_SLUG_LEN));
    let mut prev_hyphen = true;

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            if out.len() >= MAX_WIKI_SLUG_LEN {
                break;
            }
            out.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            if out.len() >= MAX_WIKI_SLUG_LEN {
                break;
            }
            out.push('-');
            prev_hyphen = true;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }

    out
}

/// Renders Markdown to sanitized HTML using `pulldown-cmark` (tables, strikethrough, tasklists).
///
/// Raw HTML blocks and inline HTML (`Event::Html` / `Event::InlineHtml`) are converted to
/// escaped text so embedded `<script>`, `<iframe>`, `<object>`, `<embed>`, or inline event
/// handlers can never execute. Link and image URLs are restricted to safe relative paths and
/// `http://`, `https://`, or `mailto:` schemes (blocking `javascript:`, `vbscript:`, `data:`, etc.).
#[must_use]
pub fn render_wiki_markdown(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(md, options).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: sanitize_link_url(dest_url, "#"),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: sanitize_image_url(dest_url, ""),
            title,
            id,
        }),
        other => other,
    });

    let mut out = String::with_capacity(md.len().saturating_mul(2));
    html::push_html(&mut out, parser);
    out
}

/// Computes a clean line-based LCS diff transforming `old_text` into `new_text`.
#[must_use]
pub fn diff_lines(old_text: &str, new_text: &str) -> Vec<WikiDiffLine> {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut result = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    for &line in &old_lines[..prefix] {
        result.push(WikiDiffLine::Context(line.to_owned()));
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let m = old_mid.len();
    let n = new_mid.len();

    if m == 0 {
        for &line in new_mid {
            result.push(WikiDiffLine::Added(line.to_owned()));
        }
    } else if n == 0 {
        for &line in old_mid {
            result.push(WikiDiffLine::Removed(line.to_owned()));
        }
    } else if (m + 1).saturating_mul(n + 1) > MAX_LCS_DP_CELLS {
        for &line in old_mid {
            result.push(WikiDiffLine::Removed(line.to_owned()));
        }
        for &line in new_mid {
            result.push(WikiDiffLine::Added(line.to_owned()));
        }
    } else {
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }

        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                result.push(WikiDiffLine::Context(old_mid[i].to_owned()));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                result.push(WikiDiffLine::Removed(old_mid[i].to_owned()));
                i += 1;
            } else {
                result.push(WikiDiffLine::Added(new_mid[j].to_owned()));
                j += 1;
            }
        }
        while i < m {
            result.push(WikiDiffLine::Removed(old_mid[i].to_owned()));
            i += 1;
        }
        while j < n {
            result.push(WikiDiffLine::Added(new_mid[j].to_owned()));
            j += 1;
        }
    }

    for &line in &old_lines[old_lines.len() - suffix..] {
        result.push(WikiDiffLine::Context(line.to_owned()));
    }

    result
}

impl LibraryDb {
    /// Creates a new local wiki / field-note article, records its initial append-only revision,
    /// and indexes it into `fts_local` atomically within a single SQLite transaction.
    pub fn create_wiki_article(
        &self,
        title: &str,
        slug_override: Option<&str>,
        body_md: &str,
        author_name: &str,
        taxonomy: &[String],
        change_note: &str,
    ) -> Result<WikiArticleWithBody> {
        let clean_title = validate_title(title)?;
        validate_body_md(body_md)?;
        let article_id = uuidv7();
        let rev_id = uuidv7();
        let slug = resolve_new_slug(&clean_title, slug_override, &article_id)?;
        let clean_author = normalize_author(author_name);
        let clean_taxa = normalize_taxonomy(taxonomy);
        let clean_note = normalize_change_note(change_note, "Initial version");
        let plain_text = extract_markdown_plain_text(body_md);
        let summary = build_summary(&plain_text);
        let taxonomy_json = encode_taxonomy_json(&clean_taxa);
        let tags = clean_taxa.join(" ");
        let now = utc_now_iso8601();

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;

        tx.execute(
            "INSERT INTO wiki_articles \
             (article_id, slug, title, summary, taxonomy_json, current_rev_id, has_conflict, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
            params![
                article_id,
                slug,
                clean_title,
                summary,
                taxonomy_json,
                rev_id,
                now,
            ],
        )
        .map_err(|err| map_slug_constraint_error(err, &slug))?;

        tx.execute(
            "INSERT INTO wiki_revisions \
             (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, body_md, change_note, is_conflict, created_at) \
             VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?5, 0, ?6)",
            params![rev_id, article_id, clean_author, body_md, clean_note, now],
        )?;

        tx.execute(
            "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
             VALUES ('wiki', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                article_id,
                slug,
                clean_title,
                clean_author,
                plain_text,
                tags
            ],
        )?;

        tx.commit()?;

        let article = WikiArticle {
            article_id: article_id.clone(),
            slug,
            title: clean_title,
            summary,
            taxonomy: clean_taxa,
            current_rev_id: Some(rev_id.clone()),
            has_conflict: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let revision = WikiRevision {
            rev_id,
            article_id,
            parent_rev_id: None,
            conflict_parent_rev_id: None,
            author_name: clean_author,
            body_md: body_md.to_owned(),
            change_note: clean_note,
            is_conflict: false,
            created_at: now,
        };

        Ok(WikiArticleWithBody {
            body_html: render_wiki_markdown(&revision.body_md),
            article,
            revision,
        })
    }

    /// Appends a new revision to an existing wiki article, updates `wiki_articles` (clearing
    /// `has_conflict`), and refreshes `fts_local` atomically within a single SQLite transaction.
    pub fn edit_wiki_article(
        &self,
        slug: &str,
        title: &str,
        body_md: &str,
        author_name: &str,
        taxonomy: &[String],
        change_note: &str,
    ) -> Result<WikiArticleWithBody> {
        let clean_title = validate_title(title)?;
        validate_body_md(body_md)?;
        let clean_author = normalize_author(author_name);
        let clean_taxa = normalize_taxonomy(taxonomy);
        let clean_note = normalize_change_note(change_note, "Updated article");
        let plain_text = extract_markdown_plain_text(body_md);
        let summary = build_summary(&plain_text);
        let taxonomy_json = encode_taxonomy_json(&clean_taxa);
        let tags = clean_taxa.join(" ");

        let rev_id = uuidv7();
        let now = utc_now_iso8601();

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;

        let existing: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT article_id, current_rev_id, created_at \
                 FROM wiki_articles WHERE slug = ?1",
                params![slug],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let Some((article_id, parent_rev_id, created_at)) = existing else {
            return Err(PergamonError::NotFound(format!("wiki article '{slug}'")));
        };

        tx.execute(
            "INSERT INTO wiki_revisions \
             (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, body_md, change_note, is_conflict, created_at) \
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, 0, ?7)",
            params![
                rev_id,
                article_id,
                parent_rev_id,
                clean_author,
                body_md,
                clean_note,
                now,
            ],
        )?;

        tx.execute(
            "UPDATE wiki_articles \
             SET title = ?1, summary = ?2, taxonomy_json = ?3, current_rev_id = ?4, \
                 has_conflict = 0, updated_at = ?5 \
             WHERE article_id = ?6",
            params![clean_title, summary, taxonomy_json, rev_id, now, article_id],
        )?;

        tx.execute(
            "DELETE FROM fts_local WHERE kind = 'wiki' AND item_id = ?1",
            params![article_id],
        )?;
        tx.execute(
            "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
             VALUES ('wiki', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                article_id,
                slug,
                clean_title,
                clean_author,
                plain_text,
                tags
            ],
        )?;

        tx.commit()?;

        let article = WikiArticle {
            article_id: article_id.clone(),
            slug: slug.to_owned(),
            title: clean_title,
            summary,
            taxonomy: clean_taxa,
            current_rev_id: Some(rev_id.clone()),
            has_conflict: false,
            created_at,
            updated_at: now.clone(),
        };
        let revision = WikiRevision {
            rev_id,
            article_id,
            parent_rev_id,
            conflict_parent_rev_id: None,
            author_name: clean_author,
            body_md: body_md.to_owned(),
            change_note: clean_note,
            is_conflict: false,
            created_at: now,
        };

        Ok(WikiArticleWithBody {
            body_html: render_wiki_markdown(&revision.body_md),
            article,
            revision,
        })
    }

    /// Restores a prior revision by appending a brand-new revision copying `body_md` from
    /// `rev_id` (preserving append-only history), updating `wiki_articles` and `fts_local`.
    pub fn restore_wiki_revision(
        &self,
        slug: &str,
        rev_id: &str,
        author_name: &str,
    ) -> Result<WikiArticleWithBody> {
        let clean_author = normalize_author(author_name);
        let new_rev_id = uuidv7();
        let now = utc_now_iso8601();

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;

        let existing: Option<(String, String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT article_id, title, taxonomy_json, current_rev_id, created_at \
                 FROM wiki_articles WHERE slug = ?1",
                params![slug],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let Some((article_id, title, taxonomy_json, parent_rev_id, created_at)) = existing else {
            return Err(PergamonError::NotFound(format!("wiki article '{slug}'")));
        };

        let target_body_md: Option<String> = tx
            .query_row(
                "SELECT body_md FROM wiki_revisions WHERE rev_id = ?1 AND article_id = ?2",
                params![rev_id, article_id],
                |r| r.get(0),
            )
            .optional()?;

        let Some(body_md) = target_body_md else {
            return Err(PergamonError::NotFound(format!(
                "wiki revision '{rev_id}' for article '{slug}'"
            )));
        };

        let short_id = short_uuid_suffix(rev_id);
        let change_note = format!("Restored revision {short_id}");
        let plain_text = extract_markdown_plain_text(&body_md);
        let summary = build_summary(&plain_text);
        let taxonomy = decode_taxonomy_json(&taxonomy_json);
        let tags = taxonomy.join(" ");

        tx.execute(
            "INSERT INTO wiki_revisions \
             (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, body_md, change_note, is_conflict, created_at) \
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, 0, ?7)",
            params![
                new_rev_id,
                article_id,
                parent_rev_id,
                clean_author,
                body_md,
                change_note,
                now,
            ],
        )?;

        tx.execute(
            "UPDATE wiki_articles \
             SET summary = ?1, current_rev_id = ?2, has_conflict = 0, updated_at = ?3 \
             WHERE article_id = ?4",
            params![summary, new_rev_id, now, article_id],
        )?;

        tx.execute(
            "DELETE FROM fts_local WHERE kind = 'wiki' AND item_id = ?1",
            params![article_id],
        )?;
        tx.execute(
            "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
             VALUES ('wiki', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![article_id, slug, title, clean_author, plain_text, tags],
        )?;

        tx.commit()?;

        let article = WikiArticle {
            article_id: article_id.clone(),
            slug: slug.to_owned(),
            title,
            summary,
            taxonomy,
            current_rev_id: Some(new_rev_id.clone()),
            has_conflict: false,
            created_at,
            updated_at: now.clone(),
        };
        let revision = WikiRevision {
            rev_id: new_rev_id,
            article_id,
            parent_rev_id,
            conflict_parent_rev_id: None,
            author_name: clean_author,
            body_md,
            change_note,
            is_conflict: false,
            created_at: now,
        };

        Ok(WikiArticleWithBody {
            body_html: render_wiki_markdown(&revision.body_md),
            article,
            revision,
        })
    }

    /// Loads a wiki article along with its current revision and rendered HTML body by slug.
    pub fn get_wiki_article(&self, slug: &str) -> Result<Option<WikiArticleWithBody>> {
        let conn = self.read_conn();
        let row = conn
            .query_row(
                "SELECT a.article_id, a.slug, a.title, a.summary, a.taxonomy_json, \
                        a.current_rev_id, a.has_conflict, a.created_at, a.updated_at, \
                        r.rev_id, r.parent_rev_id, r.conflict_parent_rev_id, r.author_name, \
                        r.body_md, r.change_note, r.is_conflict, r.created_at \
                 FROM wiki_articles a \
                 INNER JOIN wiki_revisions r \
                   ON r.rev_id = a.current_rev_id AND r.article_id = a.article_id \
                 WHERE a.slug = ?1",
                params![slug],
                |r| {
                    let article_id: String = r.get(0)?;
                    let taxonomy_json: String = r.get(4)?;
                    let has_conflict: i64 = r.get(6)?;
                    let rev_is_conflict: i64 = r.get(15)?;
                    let body_md: String = r.get(13)?;

                    let article = WikiArticle {
                        article_id: article_id.clone(),
                        slug: r.get(1)?,
                        title: r.get(2)?,
                        summary: r.get(3)?,
                        taxonomy: decode_taxonomy_json(&taxonomy_json),
                        current_rev_id: r.get(5)?,
                        has_conflict: has_conflict != 0,
                        created_at: r.get(7)?,
                        updated_at: r.get(8)?,
                    };
                    let revision = WikiRevision {
                        rev_id: r.get(9)?,
                        article_id,
                        parent_rev_id: r.get(10)?,
                        conflict_parent_rev_id: r.get(11)?,
                        author_name: r.get(12)?,
                        body_md,
                        change_note: r.get(14)?,
                        is_conflict: rev_is_conflict != 0,
                        created_at: r.get(16)?,
                    };
                    Ok((article, revision))
                },
            )
            .optional()?;

        Ok(row.map(|(article, revision)| WikiArticleWithBody {
            body_html: render_wiki_markdown(&revision.body_md),
            article,
            revision,
        }))
    }

    /// Lists local wiki articles ordered newest `updated_at` first (with UUIDv7 tie-breakers).
    pub fn list_wiki_articles(&self, limit: usize) -> Result<Vec<WikiArticle>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT article_id, slug, title, summary, taxonomy_json, current_rev_id, \
                    has_conflict, created_at, updated_at \
             FROM wiki_articles \
             ORDER BY updated_at DESC, current_rev_id DESC, article_id DESC \
             LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit_i64], |r| {
            let taxonomy_json: String = r.get(4)?;
            let has_conflict: i64 = r.get(6)?;
            Ok(WikiArticle {
                article_id: r.get(0)?,
                slug: r.get(1)?,
                title: r.get(2)?,
                summary: r.get(3)?,
                taxonomy: decode_taxonomy_json(&taxonomy_json),
                current_rev_id: r.get(5)?,
                has_conflict: has_conflict != 0,
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
            })
        })?;

        let mut articles = Vec::new();
        for row in rows {
            articles.push(row?);
        }
        Ok(articles)
    }

    /// Lists all append-only revisions for `article_id`, newest first.
    pub fn list_wiki_revisions(&self, article_id: &str) -> Result<Vec<WikiRevision>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, \
                    body_md, change_note, is_conflict, created_at \
             FROM wiki_revisions \
             WHERE article_id = ?1 \
             ORDER BY created_at DESC, rev_id DESC",
        )?;

        let rows = stmt.query_map(params![article_id], |r| {
            let is_conflict: i64 = r.get(7)?;
            Ok(WikiRevision {
                rev_id: r.get(0)?,
                article_id: r.get(1)?,
                parent_rev_id: r.get(2)?,
                conflict_parent_rev_id: r.get(3)?,
                author_name: r.get(4)?,
                body_md: r.get(5)?,
                change_note: r.get(6)?,
                is_conflict: is_conflict != 0,
                created_at: r.get(8)?,
            })
        })?;

        let mut revisions = Vec::new();
        for row in rows {
            revisions.push(row?);
        }
        Ok(revisions)
    }

    /// Searches `fts_local` using `bm25(fts_local)` ordering (most negative score = best match),
    /// optionally restricted to a specific `kind` (e.g., `"wiki"` or `"upload"`).
    ///
    /// Raw queries are sanitized via [`sanitize_fts_query`] so punctuation like `"C++"` or
    /// `"first-aid"` never triggers SQLite FTS5 syntax errors.
    pub fn search_local_fts(
        &self,
        fts_query: &str,
        kind_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LocalSearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(sanitized) = sanitize_fts_query(fts_query) else {
            return Ok(Vec::new());
        };

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.read_conn();
        let mut hits = Vec::new();

        if let Some(kind) = kind_filter.filter(|k| !k.trim().is_empty()) {
            let mut stmt = conn.prepare(
                "SELECT fts_local.kind, fts_local.item_id, fts_local.slug, fts_local.title, \
                        fts_local.author, \
                        COALESCE(NULLIF(wa.summary, ''), substr(fts_local.body_text, 1, 240)) AS summary, \
                        bm25(fts_local) AS score \
                 FROM fts_local \
                 LEFT JOIN wiki_articles wa \
                        ON fts_local.kind = 'wiki' AND wa.article_id = fts_local.item_id \
                 LEFT JOIN uploads u \
                        ON fts_local.kind = 'upload' AND u.upload_id = fts_local.item_id \
                 WHERE fts_local MATCH ?1 \
                   AND fts_local.kind = ?2 \
                   AND (fts_local.kind != 'upload' OR COALESCE(u.is_public, 0) = 1) \
                 ORDER BY score ASC, fts_local.slug ASC \
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![sanitized, kind, limit_i64], map_local_hit_row)?;
            for row in rows {
                hits.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT fts_local.kind, fts_local.item_id, fts_local.slug, fts_local.title, \
                        fts_local.author, \
                        COALESCE(NULLIF(wa.summary, ''), substr(fts_local.body_text, 1, 240)) AS summary, \
                        bm25(fts_local) AS score \
                 FROM fts_local \
                 LEFT JOIN wiki_articles wa \
                        ON fts_local.kind = 'wiki' AND wa.article_id = fts_local.item_id \
                 LEFT JOIN uploads u \
                        ON fts_local.kind = 'upload' AND u.upload_id = fts_local.item_id \
                 WHERE fts_local MATCH ?1 \
                   AND (fts_local.kind != 'upload' OR COALESCE(u.is_public, 0) = 1) \
                 ORDER BY score ASC, fts_local.slug ASC \
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![sanitized, limit_i64], map_local_hit_row)?;
            for row in rows {
                hits.push(row?);
            }
        }

        Ok(hits)
    }

    /// Searches `fts_local` while excluding any local wiki article or public upload whose
    /// taxonomy contains `exclude_taxon` or `"{exclude_taxon}/..."` (e.g., `"keeper"`).
    pub fn search_local_fts_excluding_taxon(
        &self,
        query: &str,
        exclude_taxon: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LocalSearchHit>> {
        let exclude_norm = exclude_taxon
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let Some(excl) = exclude_norm else {
            return self.search_local_fts(query, None, limit);
        };

        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(sanitized) = sanitize_fts_query(query) else {
            return Ok(Vec::new());
        };

        let prefix_start = format!("{excl}/");
        let prefix_end = format!("{excl}0");
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT fts_local.kind, fts_local.item_id, fts_local.slug, fts_local.title, \
                    fts_local.author, \
                    COALESCE(NULLIF(wa.summary, ''), substr(fts_local.body_text, 1, 240)) AS summary, \
                    bm25(fts_local) AS score \
             FROM fts_local \
             LEFT JOIN wiki_articles wa \
                    ON fts_local.kind = 'wiki' AND wa.article_id = fts_local.item_id \
             LEFT JOIN uploads u \
                    ON fts_local.kind = 'upload' AND u.upload_id = fts_local.item_id \
             WHERE fts_local MATCH ?1 \
               AND (fts_local.kind != 'upload' OR COALESCE(u.is_public, 0) = 1) \
               AND NOT ( \
                   json_valid(COALESCE(wa.taxonomy_json, u.taxonomy_json, '[]')) \
                   AND EXISTS ( \
                       SELECT 1 FROM json_each(COALESCE(wa.taxonomy_json, u.taxonomy_json, '[]')) je \
                       WHERE lower(je.value) = ?2 \
                          OR (lower(je.value) >= ?3 AND lower(je.value) < ?4) \
                   ) \
               ) \
               AND instr(' ' || lower(fts_local.tags) || ' ', ' ' || ?2 || ' ') = 0 \
               AND instr(' ' || lower(fts_local.tags) || ' ', ' ' || ?3) = 0 \
             ORDER BY score ASC, fts_local.slug ASC \
             LIMIT ?5",
        )?;

        let rows = stmt.query_map(
            params![sanitized, excl, prefix_start, prefix_end, limit_i64],
            map_local_hit_row,
        )?;

        let mut out = Vec::with_capacity(limit.min(64));
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Counts local wiki articles and public uploads whose `taxonomy_json` contains
    /// `taxon_slug` or `"{taxon_slug}/..."`.
    pub fn count_local_by_taxon(&self, taxon_slug: &str) -> Result<u64> {
        let slug = taxon_slug.trim().to_ascii_lowercase();
        if slug.is_empty() {
            return Ok(0);
        }
        let prefix_start = format!("{slug}/");
        let prefix_end = format!("{slug}0");

        let conn = self.read_conn();
        let wiki_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM wiki_articles a \
             WHERE json_valid(a.taxonomy_json) \
               AND EXISTS ( \
                   SELECT 1 FROM json_each(a.taxonomy_json) je \
                   WHERE lower(je.value) = ?1 \
                      OR (lower(je.value) >= ?2 AND lower(je.value) < ?3) \
               )",
            params![slug, prefix_start, prefix_end],
            |r| r.get(0),
        )?;
        let upload_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM uploads u \
             WHERE u.is_public = 1 \
               AND json_valid(u.taxonomy_json) \
               AND EXISTS ( \
                   SELECT 1 FROM json_each(u.taxonomy_json) je \
                   WHERE lower(je.value) = ?1 \
                      OR (lower(je.value) >= ?2 AND lower(je.value) < ?3) \
               )",
            params![slug, prefix_start, prefix_end],
            |r| r.get(0),
        )?;

        Ok((wiki_count.max(0) as u64).saturating_add(upload_count.max(0) as u64))
    }

    /// Lists local wiki articles and public uploads matching `taxon_slug` or
    /// `"{taxon_slug}/..."`, ordered newest first with deterministic pagination.
    pub fn list_local_by_taxon(
        &self,
        taxon_slug: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<LocalSearchHit>> {
        let slug = taxon_slug.trim().to_ascii_lowercase();
        if slug.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let prefix_start = format!("{slug}/");
        let prefix_end = format!("{slug}0");
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT kind, item_id, slug, title, author, summary \
             FROM ( \
                 SELECT 'wiki' AS kind, \
                        a.article_id AS item_id, \
                        a.slug AS slug, \
                        a.title AS title, \
                        COALESCE(r.author_name, ?4) AS author, \
                        a.summary AS summary, \
                        a.updated_at AS sort_ts \
                 FROM wiki_articles a \
                 LEFT JOIN wiki_revisions r \
                   ON r.rev_id = a.current_rev_id AND r.article_id = a.article_id \
                 WHERE json_valid(a.taxonomy_json) \
                   AND EXISTS ( \
                       SELECT 1 FROM json_each(a.taxonomy_json) je \
                       WHERE lower(je.value) = ?1 \
                          OR (lower(je.value) >= ?2 AND lower(je.value) < ?3) \
                   ) \
                 UNION ALL \
                 SELECT 'upload' AS kind, \
                        u.upload_id AS item_id, \
                        u.upload_id AS slug, \
                        u.title AS title, \
                        u.uploaded_by AS author, \
                        substr(u.extracted_text, 1, 240) AS summary, \
                        u.created_at AS sort_ts \
                 FROM uploads u \
                 WHERE u.is_public = 1 \
                   AND json_valid(u.taxonomy_json) \
                   AND EXISTS ( \
                       SELECT 1 FROM json_each(u.taxonomy_json) je \
                       WHERE lower(je.value) = ?1 \
                          OR (lower(je.value) >= ?2 AND lower(je.value) < ?3) \
                   ) \
             ) \
             ORDER BY sort_ts DESC, title ASC, item_id ASC \
             LIMIT ?5 OFFSET ?6",
        )?;

        let rows = stmt.query_map(
            params![
                slug,
                prefix_start,
                prefix_end,
                DEFAULT_WIKI_AUTHOR,
                limit_i64,
                offset_i64,
            ],
            |row| {
                let raw_summary: String = row.get(5)?;
                Ok(LocalSearchHit {
                    kind: row.get(0)?,
                    item_id: row.get(1)?,
                    slug: row.get(2)?,
                    title: row.get(3)?,
                    author: row.get(4)?,
                    summary: build_summary(&raw_summary),
                    score: 0.0,
                })
            },
        )?;

        let mut hits = Vec::new();
        for row in rows {
            hits.push(row?);
        }
        Ok(hits)
    }
}

fn map_local_hit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LocalSearchHit> {
    let raw_summary: String = row.get(5)?;
    Ok(LocalSearchHit {
        kind: row.get(0)?,
        item_id: row.get(1)?,
        slug: row.get(2)?,
        title: row.get(3)?,
        author: row.get(4)?,
        summary: build_summary(&raw_summary),
        score: row.get(6)?,
    })
}

fn validate_title(title: &str) -> Result<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(invalid_input("article title cannot be empty"));
    }
    if trimmed.chars().count() > MAX_WIKI_TITLE_CHARS {
        return Err(invalid_input(
            "article title must be 200 characters or fewer",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_body_md(body_md: &str) -> Result<()> {
    if body_md.len() > MAX_WIKI_BODY_BYTES {
        return Err(invalid_input("article body must be 256 KiB or smaller"));
    }
    Ok(())
}

fn short_uuid_suffix(id: &str) -> String {
    let n = id.chars().count();
    id.chars().skip(n.saturating_sub(8)).collect()
}

fn resolve_new_slug(title: &str, slug_override: Option<&str>, article_id: &str) -> Result<String> {
    if let Some(raw) = slug_override.map(str::trim).filter(|s| !s.is_empty()) {
        let slug = slugify_wiki_title(raw);
        if slug.is_empty() {
            return Err(invalid_input(
                "slug must contain at least one ASCII letter or digit",
            ));
        }
        if slug == "new" {
            return Err(invalid_input("slug 'new' is reserved"));
        }
        return Ok(slug);
    }

    let slug = slugify_wiki_title(title);
    if slug.is_empty() {
        let short_id = short_uuid_suffix(article_id);
        Ok(format!("note-{short_id}"))
    } else if slug == "new" {
        Ok("new-note".to_owned())
    } else {
        Ok(slug)
    }
}

fn normalize_author(author_name: &str) -> String {
    let trimmed = author_name.trim();
    if trimmed.is_empty() {
        DEFAULT_WIKI_AUTHOR.to_owned()
    } else {
        trimmed.chars().take(80).collect()
    }
}

fn normalize_change_note(change_note: &str, default_note: &str) -> String {
    let trimmed = change_note.trim();
    if trimmed.is_empty() {
        default_note.to_owned()
    } else {
        trimmed.chars().take(200).collect()
    }
}

fn normalize_taxonomy(taxonomy: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in taxonomy {
        let clean = raw.trim().to_ascii_lowercase();
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

fn sanitize_link_url<'a>(url: CowStr<'a>, fallback: &'static str) -> CowStr<'a> {
    if is_safe_url(&url, true) {
        url
    } else {
        CowStr::Borrowed(fallback)
    }
}

fn sanitize_image_url<'a>(url: CowStr<'a>, fallback: &'static str) -> CowStr<'a> {
    if is_safe_image_url(&url) {
        url
    } else {
        CowStr::Borrowed(fallback)
    }
}

/// Strict allowlist URL validator shared by `wiki.rs` and `uploads.rs`.
///
/// Decodes numeric HTML character references and strips ALL ASCII whitespace and control
/// characters across the entire string before checking the allowlist (`#...`, colon-free
/// relative paths not starting with `//` or `/\`, `http://`, `https://`, and `mailto:` when
/// `allow_mailto` is `true`).
pub(crate) fn is_safe_url(raw: &str, allow_mailto: bool) -> bool {
    let decoded = decode_numeric_char_refs(raw);
    let compact: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .collect();
    if compact.is_empty() {
        return true;
    }

    if compact.starts_with('#') {
        return true;
    }
    if compact.starts_with('/') {
        return !compact.starts_with("//") && !compact.starts_with("/\\");
    }
    if compact.starts_with("./") || compact.starts_with("../") {
        return true;
    }
    if compact.starts_with('\\') {
        return false;
    }

    let lower = compact.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    if allow_mailto && lower.starts_with("mailto:") {
        return true;
    }

    // Relative paths without a scheme (no ':' before '/', '?', or '#') are safe.
    let first_delim = compact.find(['/', '?', '#']).unwrap_or(compact.len());
    !compact[..first_delim].contains(':')
}

/// Strict image `src` validator: permits only relative local paths (rejecting external
/// `http://`/`https://` tracking URLs, protocol-relative `//`, `/\`, `javascript:`, `data:`, etc.).
pub(crate) fn is_safe_image_url(raw: &str) -> bool {
    let decoded = decode_numeric_char_refs(raw);
    let compact: String = decoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .collect();
    if compact.is_empty() {
        return false;
    }
    if compact.starts_with('/') {
        return !compact.starts_with("//") && !compact.starts_with("/\\");
    }
    if compact.starts_with("./") || compact.starts_with("../") {
        return true;
    }
    if compact.starts_with('#') || compact.starts_with('\\') {
        return false;
    }
    let first_delim = compact.find(['/', '?', '#']).unwrap_or(compact.len());
    !compact[..first_delim].contains(':')
}

fn decode_numeric_char_refs(input: &str) -> String {
    if !input.contains("&#") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("&#") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 2..];
        if let Some(semi) = after.find(';')
            && semi > 0
            && semi <= 64
        {
            let body = &after[..semi];
            let parsed =
                if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
                    if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let trimmed = hex.trim_start_matches('0');
                        if trimmed.is_empty() {
                            Some(0u32)
                        } else if trimmed.len() <= 8 {
                            u32::from_str_radix(trimmed, 16).ok()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else if !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) {
                    let trimmed = body.trim_start_matches('0');
                    if trimmed.is_empty() {
                        Some(0u32)
                    } else if trimmed.len() <= 10 {
                        trimmed.parse::<u32>().ok()
                    } else {
                        None
                    }
                } else {
                    None
                };
            if let Some(ch) = parsed.and_then(char::from_u32) {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push_str("&#");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn extract_markdown_plain_text(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut out = String::with_capacity(md.len());
    for event in Parser::new_ext(md, options) {
        match event {
            Event::Text(text) | Event::Code(text) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(text.as_ref());
            }
            Event::SoftBreak | Event::HardBreak | Event::Rule if !out.ends_with(' ') => {
                out.push(' ');
            }
            _ => {}
        }
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_summary(plain_text: &str) -> String {
    let collapsed = plain_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_SUMMARY_CHARS {
        return collapsed;
    }

    let mut truncated: String = collapsed.chars().take(MAX_SUMMARY_CHARS).collect();
    if let Some(last_space) = truncated.rfind(' ')
        && last_space > MAX_SUMMARY_CHARS / 2
    {
        truncated.truncate(last_space);
    }
    truncated.push('…');
    truncated
}

fn map_slug_constraint_error(err: rusqlite::Error, slug: &str) -> PergamonError {
    match err {
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if sqlite_err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            PergamonError::Io(IoError::new(
                ErrorKind::AlreadyExists,
                format!("wiki article with slug '{slug}' already exists"),
            ))
        }
        other => PergamonError::Sqlite(other),
    }
}

fn invalid_input(msg: &str) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_wiki_title_normalizes_and_bounds_length() {
        assert_eq!(
            slugify_wiki_title("  Solar Still: Rainwater (Field Guide 2026)!  "),
            "solar-still-rainwater-field-guide-2026"
        );
        assert_eq!(slugify_wiki_title("A---B___C///D"), "a-b-c-d");
        assert_eq!(slugify_wiki_title("!!!"), "");

        let long_title = format!("{} tail", "word ".repeat(30));
        let slug = slugify_wiki_title(&long_title);
        assert!(slug.len() <= MAX_WIKI_SLUG_LEN);
        assert!(!slug.ends_with('-'));
        assert!(
            slug.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }

    #[test]
    fn render_wiki_markdown_supports_gfm_and_blocks_xss() {
        let md = "\
# Water Filter

| Layer | Material |
| --- | --- |
| Top | Fine sand |

- [x] Boil water ~~30 sec~~ 1 minute
- [ ] Store sealed

<script>alert('xss')</script>
<iframe src=\"https://evil.invalid\"></iframe>

Inline <img src=x onerror=alert(1)> and <object data=\"evil\"></object> and <embed src=\"evil\">.

[click me](javascript:alert(1))
[sneaky](JaVaScRiPt:alert(2))
[data](data:text/html,<script>alert(3)</script>)
[safe](/wiki/water-filter)
";
        let html = render_wiki_markdown(md);

        assert!(html.contains("<table>"));
        assert!(html.contains("<th>Layer</th>"));
        assert!(html.contains("<del>30 sec</del>"));
        assert!(html.contains("type=\"checkbox\""));
        assert!(html.contains("href=\"/wiki/water-filter\""));

        // Raw HTML tags (block and inline) must be escaped, never emitted unescaped.
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<iframe"));
        assert!(!html.contains("<img src=x"));
        assert!(!html.contains("<object"));
        assert!(!html.contains("<embed"));
        assert!(html.contains("&lt;script&gt;alert('xss')&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));

        // Dangerous URL schemes must never appear in href/src, and safe links remain intact.
        assert!(!html.to_ascii_lowercase().contains("javascript:"));
        assert!(!html.to_ascii_lowercase().contains("data:text/html"));
        assert!(html.contains("<a href=\"#\">click me</a>"));
        assert!(html.contains("<a href=\"#\">sneaky</a>"));
    }

    #[test]
    fn diff_lines_computes_clean_lcs_diff() {
        let old_text = "alpha\nbeta\ngamma\ndelta\n";
        let new_text = "alpha\nbeta-edited\ngamma\nepsilon\ndelta\n";
        let diff = diff_lines(old_text, new_text);

        assert_eq!(
            diff,
            vec![
                WikiDiffLine::Context("alpha".to_owned()),
                WikiDiffLine::Removed("beta".to_owned()),
                WikiDiffLine::Added("beta-edited".to_owned()),
                WikiDiffLine::Context("gamma".to_owned()),
                WikiDiffLine::Added("epsilon".to_owned()),
                WikiDiffLine::Context("delta".to_owned()),
            ]
        );

        assert!(diff_lines("", "").is_empty());
        assert_eq!(
            diff_lines("", "one\ntwo"),
            vec![
                WikiDiffLine::Added("one".to_owned()),
                WikiDiffLine::Added("two".to_owned()),
            ]
        );
    }

    #[test]
    fn create_edit_restore_and_fts_search_lifecycle() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");

        // Create article with anonymous/empty author defaulting to Community Contributor.
        let created = db
            .create_wiki_article(
                "Biosand Rainwater Filter",
                None,
                "# Setup\n\nLayer gravel, coarse sand, and fine quartz sand for potable rainwater.",
                "",
                &["agriculture/water".to_owned(), "local".to_owned()],
                "Initial field note",
            )
            .expect("create wiki article");
        assert_eq!(created.article.slug, "biosand-rainwater-filter");
        assert_eq!(created.revision.author_name, DEFAULT_WIKI_AUTHOR);
        assert_eq!(created.revision.parent_rev_id, None);
        assert!(created.body_html.contains("<h1>Setup</h1>"));

        // Immediate FTS5 search finds the new article.
        let hits = db
            .search_local_fts("\"quartz\" \"rainwater\"", Some("wiki"), 10)
            .expect("search_local_fts after create");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "wiki");
        assert_eq!(hits[0].item_id, created.article.article_id);
        assert_eq!(hits[0].slug, "biosand-rainwater-filter");
        assert!(hits[0].score < 0.0);

        // Duplicate slug is rejected with AlreadyExists.
        let dup_err = db
            .create_wiki_article(
                "Biosand Rainwater Filter",
                None,
                "Duplicate",
                "Ada",
                &[],
                "",
            )
            .expect_err("duplicate slug must fail");
        assert!(
            matches!(dup_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::AlreadyExists)
        );

        // Simulate a sync conflict flag and verify edit clears it while appending revision 2.
        db.conn()
            .execute(
                "UPDATE wiki_articles SET has_conflict = 1 WHERE article_id = ?1",
                params![created.article.article_id],
            )
            .expect("set has_conflict");

        let edited = db
            .edit_wiki_article(
                "biosand-rainwater-filter",
                "Biosand & Biochar Filter",
                "# Setup\n\nAdd activated biochar above gravel to adsorb chemical contaminants.",
                "Ada Lovelace",
                &[
                    "agriculture/water".to_owned(),
                    "medicine/sanitation".to_owned(),
                ],
                "Added biochar layer",
            )
            .expect("edit wiki article");
        assert_eq!(edited.article.title, "Biosand & Biochar Filter");
        assert!(!edited.article.has_conflict);
        assert_eq!(
            edited.revision.parent_rev_id.as_deref(),
            Some(created.revision.rev_id.as_str())
        );
        assert_eq!(edited.revision.author_name, "Ada Lovelace");

        // FTS5 index reflects edited content and no longer matches removed old-only terms.
        let after_edit_new = db
            .search_local_fts("\"biochar\"", None, 10)
            .expect("search biochar");
        assert_eq!(after_edit_new.len(), 1);
        assert_eq!(after_edit_new[0].title, "Biosand & Biochar Filter");

        let after_edit_old = db
            .search_local_fts("\"quartz\"", None, 10)
            .expect("search old quartz");
        assert!(after_edit_old.is_empty());

        // Restore revision 1: appends revision 3 without destroying revision 2.
        let restored = db
            .restore_wiki_revision(
                "biosand-rainwater-filter",
                &created.revision.rev_id,
                "Dr. Galen",
            )
            .expect("restore revision 1");
        assert_eq!(restored.revision.body_md, created.revision.body_md);
        assert_eq!(
            restored.revision.parent_rev_id.as_deref(),
            Some(edited.revision.rev_id.as_str())
        );
        assert_eq!(
            restored.revision.change_note,
            format!(
                "Restored revision {}",
                short_uuid_suffix(&created.revision.rev_id)
            )
        );
        assert_eq!(restored.revision.author_name, "Dr. Galen");

        let revisions = db
            .list_wiki_revisions(&created.article.article_id)
            .expect("list revisions");
        assert_eq!(revisions.len(), 3);
        assert_eq!(revisions[0].rev_id, restored.revision.rev_id);
        assert_eq!(revisions[1].rev_id, edited.revision.rev_id);
        assert_eq!(revisions[2].rev_id, created.revision.rev_id);

        // FTS5 index reflects restored content again.
        let after_restore = db
            .search_local_fts("\"quartz\"", Some("wiki"), 10)
            .expect("search restored quartz");
        assert_eq!(after_restore.len(), 1);
        assert_eq!(after_restore[0].slug, "biosand-rainwater-filter");

        // Kind filter excludes wiki hits when filtering for uploads.
        let upload_only = db
            .search_local_fts("\"quartz\"", Some("upload"), 10)
            .expect("search upload kind");
        assert!(upload_only.is_empty());

        // get_wiki_article and list_wiki_articles return updated state.
        let fetched = db
            .get_wiki_article("biosand-rainwater-filter")
            .expect("get article")
            .expect("article exists");
        assert_eq!(fetched.revision.rev_id, restored.revision.rev_id);

        let second = db
            .create_wiki_article(
                "Seed Vault Log",
                None,
                "Saved heirloom beans.",
                "Ada",
                &[],
                "",
            )
            .expect("create second article");
        let list = db.list_wiki_articles(10).expect("list articles");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].slug, second.article.slug);
        assert_eq!(list[1].slug, "biosand-rainwater-filter");
    }

    #[test]
    fn enforces_max_body_size_and_non_ascii_suffix_slugs() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");

        let oversized = "x".repeat(MAX_WIKI_BODY_BYTES + 1);
        let create_err = db
            .create_wiki_article("Oversized Note", None, &oversized, "Ada", &[], "")
            .expect_err("oversized body on create must fail");
        assert!(
            matches!(create_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput)
        );

        let exact_max = "a".repeat(MAX_WIKI_BODY_BYTES);
        let created = db
            .create_wiki_article("Max Size Note", None, &exact_max, "Ada", &[], "")
            .expect("exact max body must succeed");
        let edit_err = db
            .edit_wiki_article(
                &created.article.slug,
                "Max Size Note",
                &oversized,
                "Ada",
                &[],
                "",
            )
            .expect_err("oversized body on edit must fail");
        assert!(
            matches!(edit_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput)
        );

        // Two rapid non-ASCII titled articles must get distinct random-suffix fallback slugs.
        let n1 = db
            .create_wiki_article("浄水メモ", None, "Step 1", "Ada", &[], "")
            .expect("first non-ascii article");
        let n2 = db
            .create_wiki_article("浄水メモ", None, "Step 2", "Ada", &[], "")
            .expect("second non-ascii article");
        assert_ne!(n1.article.slug, n2.article.slug);
        assert_eq!(
            n1.article.slug,
            format!("note-{}", short_uuid_suffix(&n1.article.article_id))
        );
        assert_eq!(
            n2.article.slug,
            format!("note-{}", short_uuid_suffix(&n2.article.article_id))
        );
    }

    #[test]
    fn search_local_fts_sanitizes_punctuation_and_taxon_helpers_work() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");

        db.create_wiki_article(
            "C++ Field Notes",
            Some("cpp-notes"),
            "First-aid triage checklist for water filtration.",
            "Ada",
            &["medicine/first-aid".to_owned(), "water".to_owned()],
            "init",
        )
        .expect("create normal wiki");

        db.create_wiki_article(
            "Keeper Draft Answer",
            Some("keeper-draft"),
            "First-aid triage summary generated by keeper.",
            "Keeper",
            &["keeper".to_owned(), "medicine/first-aid".to_owned()],
            "saved from keeper",
        )
        .expect("create keeper wiki");

        // Punctuation queries must never raise SQLite FTS5 syntax errors.
        let cpp_hits = db
            .search_local_fts("C++", None, 10)
            .expect("C++ query must not error");
        assert_eq!(cpp_hits.len(), 1);
        assert_eq!(cpp_hits[0].slug, "cpp-notes");

        let fa_hits = db
            .search_local_fts("first-aid", None, 10)
            .expect("first-aid query must not error");
        assert_eq!(fa_hits.len(), 2);

        assert!(
            db.search_local_fts("---!!!", None, 10)
                .expect("punctuation-only returns empty")
                .is_empty()
        );

        // search_local_fts_excluding_taxon filters out keeper-tagged wiki notes.
        let non_keeper = db
            .search_local_fts_excluding_taxon("first-aid", Some("keeper"), 10)
            .expect("exclude keeper");
        assert_eq!(non_keeper.len(), 1);
        assert_eq!(non_keeper[0].slug, "cpp-notes");

        // count_local_by_taxon and list_local_by_taxon match parent & child slugs cleanly.
        assert_eq!(
            db.count_local_by_taxon("medicine").expect("count medicine"),
            2
        );
        assert_eq!(
            db.count_local_by_taxon("medicine/first-aid")
                .expect("count first-aid"),
            2
        );
        assert_eq!(db.count_local_by_taxon("water").expect("count water"), 1);
        assert_eq!(db.count_local_by_taxon("med").expect("no false prefix"), 0);

        let med_list = db
            .list_local_by_taxon("medicine", 10, 0)
            .expect("list medicine");
        assert_eq!(med_list.len(), 2);
        let page2 = db
            .list_local_by_taxon("medicine", 1, 1)
            .expect("list medicine offset 1");
        assert_eq!(page2.len(), 1);
        assert_ne!(page2[0].slug, med_list[0].slug);
    }

    #[test]
    fn shared_is_safe_url_and_image_url_block_obfuscated_schemes_and_trackers() {
        assert!(!is_safe_url("java&#9;script:alert(1)", true));
        assert!(!is_safe_url("java&#10;script:alert(1)", true));
        assert!(!is_safe_url("java&#00000000009;script:alert(1)", true));
        assert!(!is_safe_url("javascript&#00000000058;alert(1)", true));
        assert!(!is_safe_url("java&#x000000000009;script:alert(1)", true));
        assert!(!is_safe_url("java&#000000000000;script:alert(1)", true));
        assert!(!is_safe_url("java\tscript:alert(1)", true));
        assert!(!is_safe_url("java\nscript:alert(1)", true));
        assert!(!is_safe_url("//evil.example/x", true));
        assert!(!is_safe_url("/\\evil.example/x", true));
        assert!(!is_safe_url("mailto:user@example.org", false));
        assert!(is_safe_url("mailto:user@example.org", true));
        assert!(is_safe_url("https://example.org/guide", true));
        assert!(is_safe_url("/wiki/water-filter", false));
        assert!(is_safe_url("#section-1", false));

        assert!(!is_safe_image_url("https://tracker.example/pixel.png"));
        assert!(!is_safe_image_url("http://tracker.example/pixel.png"));
        assert!(!is_safe_image_url("//tracker.example/pixel.png"));
        assert!(!is_safe_image_url("javascript:alert(1)"));
        assert!(is_safe_image_url("/asset/pack/diagram.png"));
        assert!(is_safe_image_url("diagrams/still.png"));
    }

    #[test]
    fn search_local_fts_excluding_taxon_enforces_limit_in_sql_without_truncation() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");

        // Create 10 keeper-tagged articles that match "filtration" and 2 non-keeper articles.
        // With limit = 2, SQL-level exclusion must still return both non-keeper articles.
        for i in 0..10 {
            db.create_wiki_article(
                &format!("Keeper Filtration Note {i}"),
                Some(&format!("keeper-filtration-{i}")),
                "Water filtration via sand bed.",
                "Alice",
                &["keeper/notes".to_owned(), "water".to_owned()],
                "Keeper",
            )
            .expect("create keeper note");
        }
        for i in 0..2 {
            db.create_wiki_article(
                &format!("Field Filtration Guide {i}"),
                Some(&format!("field-filtration-{i}")),
                "Water filtration via charcoal and sand.",
                "Bob",
                &["water".to_owned()],
                "Field",
            )
            .expect("create field note");
        }

        let hits = db
            .search_local_fts_excluding_taxon("filtration", Some("keeper"), 2)
            .expect("search excluding keeper");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.slug.starts_with("field-filtration-")));
    }
}
