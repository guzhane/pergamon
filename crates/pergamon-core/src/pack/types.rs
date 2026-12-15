//! Core `.perg` pack metadata, document, search, and verification types.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};

/// Maximum uncompressed payload size permitted for a single `solid_blocks` row (16 MiB).
pub const MAX_SOLID_BLOCK_RAW_BYTES: usize = 16 * 1024 * 1024;

/// Maximum uncompressed payload size permitted for a single `blobs` row (32 MiB).
pub const MAX_BLOB_RAW_BYTES: usize = 32 * 1024 * 1024;

/// Maximum stored byte length permitted for a `blobs.data` cell before materializing
/// it from SQLite (`MAX_BLOB_RAW_BYTES` + 64 KiB Zstd framing headroom).
pub const MAX_STORED_BLOB_BYTES: usize = MAX_BLOB_RAW_BYTES + 64 * 1024;

/// Maximum permitted byte length for a single `zstd_dicts.dict` row (1 MiB).
pub const MAX_ZSTD_DICT_BYTES: usize = 1024 * 1024;

/// Maximum cumulative byte length permitted across all `zstd_dicts` rows (4 MiB).
pub const MAX_ZSTD_DICTS_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// Loads all `zstd_dicts` rows from `conn` while enforcing per-dictionary and cumulative byte caps
/// in SQLite before materializing blobs into memory.
pub fn load_zstd_dicts_bounded(conn: &Connection) -> Result<HashMap<i64, Vec<u8>>> {
    let max_dict_i64 = i64::try_from(MAX_ZSTD_DICT_BYTES).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT dict_id, LENGTH(dict),
                CASE WHEN LENGTH(dict) <= ?1 THEN dict ELSE NULL END
         FROM zstd_dicts
         ORDER BY dict_id",
    )?;
    let mut rows = stmt.query(params![max_dict_i64])?;
    let mut dicts = HashMap::new();
    let mut total_bytes: usize = 0;
    while let Some(row) = rows.next()? {
        let dict_id: i64 = row.get(0)?;
        let dict_len_i64: i64 = row.get(1)?;
        let dict_opt: Option<Vec<u8>> = row.get(2)?;
        let Some(dict) = dict_opt else {
            return Err(PergamonError::InvalidPack(format!(
                "zstd dictionary {dict_id} length {dict_len_i64} exceeds maximum allowed {MAX_ZSTD_DICT_BYTES} bytes"
            )));
        };
        total_bytes = total_bytes.checked_add(dict.len()).ok_or_else(|| {
            PergamonError::InvalidPack(format!(
                "total zstd dictionary bytes exceeds maximum allowed {MAX_ZSTD_DICTS_TOTAL_BYTES} bytes"
            ))
        })?;
        if total_bytes > MAX_ZSTD_DICTS_TOTAL_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "total zstd dictionary bytes ({total_bytes}) exceeds maximum allowed {MAX_ZSTD_DICTS_TOTAL_BYTES} bytes"
            )));
        }
        dicts.insert(dict_id, dict);
    }
    Ok(dicts)
}

/// Media fidelity tier bundled inside a `.perg` pack.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaTier {
    Text,
    Diagrams,
    Standard,
    Full,
}

impl fmt::Display for MediaTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Text => "text",
            Self::Diagrams => "diagrams",
            Self::Standard => "standard",
            Self::Full => "full",
        };
        f.write_str(s)
    }
}

impl FromStr for MediaTier {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "diagrams" => Ok(Self::Diagrams),
            "standard" => Ok(Self::Standard),
            "full" => Ok(Self::Full),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown media_tier '{s}'"
            ))),
        }
    }
}

/// Semantic kind of a canonical document stored in a `.perg` pack.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DocType {
    Article,
    Book,
    Chapter,
    Qa,
    Manual,
    Video,
    Place,
}

impl fmt::Display for DocType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Article => "article",
            Self::Book => "book",
            Self::Chapter => "chapter",
            Self::Qa => "qa",
            Self::Manual => "manual",
            Self::Video => "video",
            Self::Place => "place",
        };
        f.write_str(s)
    }
}

impl FromStr for DocType {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "article" => Ok(Self::Article),
            "book" => Ok(Self::Book),
            "chapter" => Ok(Self::Chapter),
            "qa" => Ok(Self::Qa),
            "manual" => Ok(Self::Manual),
            "video" => Ok(Self::Video),
            "place" => Ok(Self::Place),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown doc_type '{s}'"
            ))),
        }
    }
}

/// Representation format of a document's stored body.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentFormat {
    Html,
    Markdown,
    PdfRef,
    VideoRef,
}

impl fmt::Display for ContentFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Html => "html",
            Self::Markdown => "markdown",
            Self::PdfRef => "pdf_ref",
            Self::VideoRef => "video_ref",
        };
        f.write_str(s)
    }
}

impl FromStr for ContentFormat {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "html" => Ok(Self::Html),
            "markdown" => Ok(Self::Markdown),
            "pdf_ref" => Ok(Self::PdfRef),
            "video_ref" => Ok(Self::VideoRef),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown content_format '{s}'"
            ))),
        }
    }
}

/// Storage encoding used for a media blob row.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlobEncoding {
    Zstd,
    Raw,
}

impl fmt::Display for BlobEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Zstd => "zstd",
            Self::Raw => "raw",
        };
        f.write_str(s)
    }
}

impl FromStr for BlobEncoding {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zstd" => Ok(Self::Zstd),
            "raw" => Ok(Self::Raw),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown blob encoding '{s}'"
            ))),
        }
    }
}

/// Solid-block compression codec stored in `solid_blocks.codec`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockCodec {
    Zstd,
    Lzma2,
}

impl fmt::Display for BlockCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Zstd => "zstd",
            Self::Lzma2 => "lzma2",
        };
        f.write_str(s)
    }
}

impl FromStr for BlockCodec {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zstd" => Ok(Self::Zstd),
            "lzma2" => Ok(Self::Lzma2),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown block codec '{s}'"
            ))),
        }
    }
}

/// SQLite FTS5 `detail` storage mode for `fts_documents`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FtsDetail {
    Full,
    Column,
    None,
}

impl fmt::Display for FtsDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Full => "full",
            Self::Column => "column",
            Self::None => "none",
        };
        f.write_str(s)
    }
}

impl FromStr for FtsDetail {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "column" => Ok(Self::Column),
            "none" => Ok(Self::None),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown fts_detail '{s}'"
            ))),
        }
    }
}

/// Hybrid FTS5 indexing mode controlling how much of each document body is indexed in `fts_documents`.
///
/// Full document bodies are always stored unmodified in `solid_blocks`; only the `fts_documents.body_text`
/// text is reduced when using [`IndexMode::Keywords`] or [`IndexMode::Metadata`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IndexMode {
    #[default]
    Full,
    Keywords,
    Metadata,
}

impl fmt::Display for IndexMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Full => "full",
            Self::Keywords => "keywords",
            Self::Metadata => "metadata",
        };
        f.write_str(s)
    }
}

impl FromStr for IndexMode {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "keywords" => Ok(Self::Keywords),
            "metadata" => Ok(Self::Metadata),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown index_mode '{s}'"
            ))),
        }
    }
}

/// Preset compression profile balancing build speed, read latency, and `.perg` size.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompressionProfile {
    Fast,
    Compact,
    Archive,
}

impl fmt::Display for CompressionProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Fast => "fast",
            Self::Compact => "compact",
            Self::Archive => "archive",
        };
        f.write_str(s)
    }
}

impl FromStr for CompressionProfile {
    type Err = PergamonError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(Self::Fast),
            "compact" => Ok(Self::Compact),
            "archive" => Ok(Self::Archive),
            _ => Err(PergamonError::InvalidPack(format!(
                "unknown compression profile '{s}'"
            ))),
        }
    }
}

/// Strips `.perg.zdb` or `.perg` suffix (case-insensitive) to obtain the pack stem path
/// used for companion `.media/` directories and `.perg-vec` sidecars.
///
/// Falls back to [`Path::with_extension`] with `""` when neither suffix matches.
#[must_use]
pub fn pack_stem_path(pack_path: &Path) -> PathBuf {
    if let Some(name) = pack_path.file_name().and_then(|n| n.to_str()) {
        let lower = name.to_ascii_lowercase();
        for suffix in [".perg.zdb", ".perg"] {
            if lower.ends_with(suffix) && name.len() > suffix.len() {
                let stem = &name[..name.len() - suffix.len()];
                return pack_path.with_file_name(stem);
            }
        }
    }
    pack_path.with_extension("")
}

/// Pack-level metadata stored in the `pack_meta` key-value table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackMeta {
    pub pack_id: String,
    pub title: String,
    pub description: String,
    pub source_url: String,
    pub license: String,
    pub language: String,
    pub media_tier: MediaTier,
    pub created_at: String,
    pub document_count: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub root_hash: String,
}

/// Author-supplied metadata provided at pack build time before computed totals are known.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackMetaInput {
    pub pack_id: String,
    pub title: String,
    pub description: String,
    pub source_url: String,
    pub license: String,
    pub language: String,
    pub media_tier: MediaTier,
    pub created_at: String,
}

impl PackMetaInput {
    /// Promotes build-time metadata into a complete [`PackMeta`] once totals and hashes are computed.
    #[must_use]
    pub fn into_meta(
        self,
        document_count: u64,
        raw_bytes: u64,
        compressed_bytes: u64,
        root_hash: String,
    ) -> PackMeta {
        PackMeta {
            pack_id: self.pack_id,
            title: self.title,
            description: self.description,
            source_url: self.source_url,
            license: self.license,
            language: self.language,
            media_tier: self.media_tier,
            created_at: self.created_at,
            document_count,
            raw_bytes,
            compressed_bytes,
            root_hash,
        }
    }
}

impl PackMeta {
    /// Reads all pack metadata fields from an open `.perg` SQLite connection.
    pub fn read_from_conn(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare("SELECT key, value FROM pack_meta")?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            map.insert(key, value);
        }

        let get_str = |key: &str| -> Result<String> {
            map.get(key)
                .cloned()
                .ok_or_else(|| PergamonError::InvalidPack(format!("missing pack_meta key '{key}'")))
        };
        let get_u64 = |key: &str| -> Result<u64> {
            let raw = get_str(key)?;
            raw.parse::<u64>().map_err(|err| {
                PergamonError::InvalidPack(format!("invalid integer for pack_meta '{key}': {err}"))
            })
        };

        Ok(Self {
            pack_id: get_str("pack_id")?,
            title: get_str("title")?,
            description: get_str("description")?,
            source_url: get_str("source_url")?,
            license: get_str("license")?,
            language: get_str("language")?,
            media_tier: MediaTier::from_str(&get_str("media_tier")?)?,
            created_at: get_str("created_at")?,
            document_count: get_u64("document_count")?,
            raw_bytes: get_u64("raw_bytes")?,
            compressed_bytes: get_u64("compressed_bytes")?,
            root_hash: get_str("root_hash")?,
        })
    }

    /// Writes all pack metadata fields into the `pack_meta` table on `conn`.
    pub fn write_to_conn(&self, conn: &Connection) -> Result<()> {
        let media_tier = self.media_tier.to_string();
        let document_count = self.document_count.to_string();
        let raw_bytes = self.raw_bytes.to_string();
        let compressed_bytes = self.compressed_bytes.to_string();

        let entries = [
            ("pack_id", self.pack_id.as_str()),
            ("title", self.title.as_str()),
            ("description", self.description.as_str()),
            ("source_url", self.source_url.as_str()),
            ("license", self.license.as_str()),
            ("language", self.language.as_str()),
            ("media_tier", media_tier.as_str()),
            ("created_at", self.created_at.as_str()),
            ("document_count", document_count.as_str()),
            ("raw_bytes", raw_bytes.as_str()),
            ("compressed_bytes", compressed_bytes.as_str()),
            ("root_hash", self.root_hash.as_str()),
        ];

        let mut stmt =
            conn.prepare("INSERT OR REPLACE INTO pack_meta (key, value) VALUES (?1, ?2)")?;
        for (key, value) in entries {
            stmt.execute(params![key, value])?;
        }
        Ok(())
    }
}

/// Document payload submitted to the pack writer during `.perg` construction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentInput {
    pub slug: String,
    pub parent_slug: Option<String>,
    pub doc_type: DocType,
    pub title: String,
    pub subtitle: Option<String>,
    pub author: Option<String>,
    pub published_year: Option<i64>,
    pub language: String,
    pub summary: Option<String>,
    pub content_format: ContentFormat,
    pub body: Vec<u8>,
    pub plain_text: String,
    pub toc_json: Option<String>,
    pub metadata_json: Option<String>,
    pub word_count: u64,
    pub taxonomy: Vec<String>,
}

/// Stored document row returned by the `.perg` pack reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentRecord {
    pub doc_id: i64,
    pub slug: String,
    pub parent_doc_id: Option<i64>,
    pub doc_type: DocType,
    pub title: String,
    pub subtitle: Option<String>,
    pub author: Option<String>,
    pub published_year: Option<i64>,
    pub language: String,
    pub summary: Option<String>,
    pub content_format: ContentFormat,
    pub block_id: Option<i64>,
    pub block_offset: Option<u64>,
    pub block_length: Option<u64>,
    pub toc_json: Option<String>,
    pub metadata_json: Option<String>,
    pub word_count: u64,
}

/// Full-text search hit returned from `fts_documents`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub doc_id: i64,
    pub slug: String,
    pub title: String,
    pub author: Option<String>,
    pub doc_type: DocType,
    pub summary: Option<String>,
    pub score: f64,
}

/// Integrity verification summary produced by checking a `.perg` pack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub path: PathBuf,
    pub pack_id: String,
    pub blocks_checked: usize,
    pub blobs_checked: usize,
    pub media_files_checked: usize,
    pub root_hash: String,
    pub errors: Vec<String>,
}

impl VerifyReport {
    /// Returns `true` when no integrity or format errors were detected.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_codec_display_from_str_and_serde_roundtrip() {
        for (codec, text) in [(BlockCodec::Zstd, "zstd"), (BlockCodec::Lzma2, "lzma2")] {
            assert_eq!(codec.to_string(), text);
            assert_eq!(BlockCodec::from_str(text).expect("parse"), codec);
            assert_eq!(
                BlockCodec::from_str(&format!("  {}  ", text.to_uppercase()))
                    .expect("parse case-insensitive"),
                codec
            );
            let json = serde_json::to_string(&codec).expect("serialize");
            assert_eq!(json, format!("\"{text}\""));
            let back: BlockCodec = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, codec);
        }
        assert!(matches!(
            BlockCodec::from_str("brotli"),
            Err(PergamonError::InvalidPack(_))
        ));
    }

    #[test]
    fn fts_detail_display_from_str_and_serde_roundtrip() {
        for (detail, text) in [
            (FtsDetail::Full, "full"),
            (FtsDetail::Column, "column"),
            (FtsDetail::None, "none"),
        ] {
            assert_eq!(detail.to_string(), text);
            assert_eq!(FtsDetail::from_str(text).expect("parse"), detail);
            assert_eq!(
                FtsDetail::from_str(&text.to_uppercase()).expect("parse upper"),
                detail
            );
            let json = serde_json::to_string(&detail).expect("serialize");
            assert_eq!(json, format!("\"{text}\""));
            let back: FtsDetail = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, detail);
        }
        assert!(matches!(
            FtsDetail::from_str("partial"),
            Err(PergamonError::InvalidPack(_))
        ));
    }

    #[test]
    fn index_mode_default_display_from_str_and_serde_roundtrip() {
        assert_eq!(IndexMode::default(), IndexMode::Full);
        for (mode, text) in [
            (IndexMode::Full, "full"),
            (IndexMode::Keywords, "keywords"),
            (IndexMode::Metadata, "metadata"),
        ] {
            assert_eq!(mode.to_string(), text);
            assert_eq!(IndexMode::from_str(text).expect("parse"), mode);
            assert_eq!(
                IndexMode::from_str(&format!("  {}  ", text.to_uppercase()))
                    .expect("parse case-insensitive"),
                mode
            );
            let json = serde_json::to_string(&mode).expect("serialize");
            assert_eq!(json, format!("\"{text}\""));
            let back: IndexMode = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, mode);
        }
        assert!(matches!(
            IndexMode::from_str("semantic"),
            Err(PergamonError::InvalidPack(_))
        ));
    }

    #[test]
    fn compression_profile_display_from_str_and_serde_roundtrip() {
        for (profile, text) in [
            (CompressionProfile::Fast, "fast"),
            (CompressionProfile::Compact, "compact"),
            (CompressionProfile::Archive, "archive"),
        ] {
            assert_eq!(profile.to_string(), text);
            assert_eq!(CompressionProfile::from_str(text).expect("parse"), profile);
            assert_eq!(
                CompressionProfile::from_str(&text.to_uppercase()).expect("parse upper"),
                profile
            );
            let json = serde_json::to_string(&profile).expect("serialize");
            assert_eq!(json, format!("\"{text}\""));
            let back: CompressionProfile = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, profile);
        }
        assert!(matches!(
            CompressionProfile::from_str("ultra"),
            Err(PergamonError::InvalidPack(_))
        ));
    }

    #[test]
    fn pack_stem_path_strips_perg_and_perg_zdb_case_insensitively() {
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/wiki.perg")),
            PathBuf::from("/data/packs/wiki")
        );
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/wiki.perg.zdb")),
            PathBuf::from("/data/packs/wiki")
        );
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/wiki.PERG.ZDB")),
            PathBuf::from("/data/packs/wiki")
        );
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/wiki.PERG")),
            PathBuf::from("/data/packs/wiki")
        );
        assert_eq!(
            pack_stem_path(Path::new("field.manual.v1.perg.zdb")),
            PathBuf::from("field.manual.v1")
        );
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/custom.sqlite")),
            PathBuf::from("/data/packs/custom")
        );
        assert_eq!(
            pack_stem_path(Path::new("/data/packs/noext")),
            PathBuf::from("/data/packs/noext")
        );
    }
}
