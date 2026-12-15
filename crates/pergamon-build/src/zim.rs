//! OpenZIM v5/v6 streaming pack builder (`pergamon build zim`).
//!
//! Reads Kiwix `.zim` archives (Wikipedia `_maxi_`, WikiMed, MDWiki, Appropedia,
//! Energypedia, iFixit, Wikibooks, Wikivoyage, etc.) directly in cluster order
//! without extracting millions of temporary files to disk.
//!
//! Every referenced image passes through Pergamon's Stage 2 Media Discipline
//! ([`classify_asset`] + [`decide_media_for_asset`]) *before* reading image blob
//! bytes from ZIM clusters, so dropped decorative photos incur zero cluster I/O.
//! Large archives (such as the 119 GiB `wikipedia_en_all_maxi`) can be streamed
//! directly into bounded `.perg` shards via [`ZimBuildOptions::shard_docs`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use pergamon_core::error::{PergamonError, Result};
use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput};
use pergamon_core::pack::verify::verify_pack;
use pergamon_core::pack::writer::PackWriter;
use pergamon_core::taxonomy::classify_taxonomy;

use crate::builder::{
    BuildOptions, BuildStats, ingest_asset, inject_heading_ids_and_extract_toc, slugify,
    summarize_html_body, unique_slug,
};
use crate::distill::distill_html_with_data_images;
use crate::media::{MediaDecision, classify_asset, decide_media_for_asset};

const ZIM_MAGIC: u32 = 0x044D_495A;
const ZIM_HEADER_LEN: usize = 80;

const MIME_REDIRECT: u16 = 0xFFFF;
const MIME_LINKTARGET: u16 = 0xFFFE;
const MIME_DELETED: u16 = 0xFFFD;

const COMP_DEFAULT: u8 = 0;
const COMP_NONE: u8 = 1;
const COMP_LZMA2: u8 = 4;
const COMP_ZSTD: u8 = 5;

const MAX_CACHED_CLUSTERS: usize = 64;
const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_SINGLE_ASSET_BYTES: usize = 16 * 1024 * 1024;
const MAX_ZIM_CLUSTER_BYTES: usize = 64 * 1024 * 1024;

/// Additional options controlling OpenZIM sharding and resumable builds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ZimBuildOptions {
    /// Maximum HTML documents per `.perg` shard volume. `None` writes a single pack.
    pub shard_docs: Option<usize>,
    /// When `true` and sharded, skips shards whose `.perg` file already exists and passes `verify_pack`.
    pub resume: bool,
}

/// Aggregated statistics for a single or sharded ZIM build.
#[derive(Clone, Debug)]
pub struct ZimBuildReport {
    pub packs: Vec<(PathBuf, BuildStats)>,
    pub shards_skipped: usize,
}

#[derive(Clone, Debug)]
struct ZimHeader {
    major_version: u16,
    article_count: u32,
    cluster_count: u32,
    url_ptr_pos: u64,
}

#[derive(Clone, Debug)]
struct ZimHtmlEntry {
    cluster: u32,
    blob: u32,
    url: String,
    title: String,
}

#[derive(Copy, Clone, Debug)]
struct ZimImageEntry {
    cluster: u32,
    blob: u32,
    mime_idx: u16,
}

struct CachedCluster {
    extended: bool,
    payload: Vec<u8>,
}

struct ClusterCache {
    order: VecDeque<u32>,
    entries: HashMap<u32, CachedCluster>,
    total_bytes: usize,
}

impl ClusterCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn get(&self, cluster_idx: u32) -> Option<&CachedCluster> {
        self.entries.get(&cluster_idx)
    }

    fn insert(&mut self, cluster_idx: u32, cluster: CachedCluster) {
        let sz = cluster.payload.len();
        if sz > MAX_CACHE_BYTES / 2 {
            return;
        }
        while (self.entries.len() >= MAX_CACHED_CLUSTERS
            || self.total_bytes.saturating_add(sz) > MAX_CACHE_BYTES)
            && let Some(evict_id) = self.order.pop_front()
        {
            if let Some(removed) = self.entries.remove(&evict_id) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.payload.len());
            }
        }
        if let Some(old) = self.entries.insert(cluster_idx, cluster) {
            self.total_bytes = self.total_bytes.saturating_sub(old.payload.len());
        } else {
            self.order.push_back(cluster_idx);
        }
        self.total_bytes = self.total_bytes.saturating_add(sz);
    }
}

struct ZimReader {
    file: File,
    file_len: u64,
    header: ZimHeader,
    mimes: Vec<String>,
    cluster_offsets: Vec<u64>,
    cluster_ends: Vec<u64>,
    cache: ClusterCache,
}

impl ZimReader {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < ZIM_HEADER_LEN as u64 {
            return Err(PergamonError::InvalidPack(format!(
                "ZIM file '{}' is smaller than 80-byte header ({file_len} B)",
                path.display()
            )));
        }

        let mut hdr = [0u8; ZIM_HEADER_LEN];
        file.read_exact(&mut hdr)?;
        let magic = read_u32_le(&hdr, 0);
        if magic != ZIM_MAGIC {
            return Err(PergamonError::InvalidPack(format!(
                "invalid ZIM magic 0x{magic:08x} in '{}'",
                path.display()
            )));
        }
        let major_version = read_u16_le(&hdr, 4);
        if major_version != 5 && major_version != 6 {
            return Err(PergamonError::UnsupportedVersion(format!(
                "unsupported OpenZIM major version {major_version} (expected 5 or 6)"
            )));
        }
        let article_count = read_u32_le(&hdr, 24);
        let cluster_count = read_u32_le(&hdr, 28);
        let url_ptr_pos = read_u64_le(&hdr, 32);
        let cluster_ptr_pos = read_u64_le(&hdr, 48);
        let mime_list_pos = read_u64_le(&hdr, 56);

        let header = ZimHeader {
            major_version,
            article_count,
            cluster_count,
            url_ptr_pos,
        };

        let mimes = read_mime_list(&mut file, mime_list_pos)?;
        let (cluster_offsets, cluster_ends) =
            read_cluster_table(&mut file, cluster_ptr_pos, cluster_count, file_len)?;

        Ok(Self {
            file,
            file_len,
            header,
            mimes,
            cluster_offsets,
            cluster_ends,
            cache: ClusterCache::new(),
        })
    }

    fn scan_directory(
        &self,
        path: &Path,
        max_html: Option<usize>,
        include_images: bool,
    ) -> Result<(Vec<ZimHtmlEntry>, HashMap<String, ZimImageEntry>)> {
        let mut ptr_reader = BufReader::new(File::open(path)?);
        ptr_reader.seek(SeekFrom::Start(self.header.url_ptr_pos))?;

        let mut entry_reader = BufReader::new(File::open(path)?);

        let total = self.header.article_count as usize;
        let mut html_entries = Vec::new();
        let mut image_index: HashMap<String, ZimImageEntry> = HashMap::new();

        const PTR_BATCH: usize = 65_536;
        let mut ptr_buf = vec![0u8; PTR_BATCH * 8];
        let mut remaining = total;
        let mut entry_header = [0u8; 16];

        while remaining > 0 {
            let batch_count = remaining.min(PTR_BATCH);
            let byte_len = batch_count * 8;
            ptr_reader.read_exact(&mut ptr_buf[..byte_len])?;
            remaining -= batch_count;

            for i in 0..batch_count {
                let offset = read_u64_le(&ptr_buf, i * 8);
                if offset >= self.file_len {
                    continue;
                }
                entry_reader.seek(SeekFrom::Start(offset))?;
                if entry_reader.read_exact(&mut entry_header[..2]).is_err() {
                    continue;
                }
                let mime_idx = read_u16_le(&entry_header, 0);
                if mime_idx == MIME_REDIRECT
                    || mime_idx == MIME_LINKTARGET
                    || mime_idx == MIME_DELETED
                {
                    continue;
                }
                let Some(mime_raw) = self.mimes.get(mime_idx as usize) else {
                    continue;
                };
                let mime_base = base_mime(mime_raw);
                let is_html = mime_base.eq_ignore_ascii_case("text/html");
                let is_image = include_images
                    && mime_base.to_ascii_lowercase().starts_with("image/")
                    && !mime_base.eq_ignore_ascii_case("image/vnd.microsoft.icon")
                    && !mime_base.eq_ignore_ascii_case("image/x-icon");

                if !is_html && !is_image {
                    continue;
                }

                if entry_reader.read_exact(&mut entry_header[2..16]).is_err() {
                    continue;
                }
                let namespace = entry_header[3];
                if namespace == b'X' || namespace == b'M' {
                    continue;
                }
                let cluster = read_u32_le(&entry_header, 8);
                let blob = read_u32_le(&entry_header, 12);
                if (cluster as usize) >= self.cluster_offsets.len() {
                    continue;
                }

                let url = read_c_string(&mut entry_reader)?;
                let title = read_c_string(&mut entry_reader)?;

                if is_html {
                    if !matches!(namespace, b'A' | b'C') {
                        continue;
                    }
                    if is_skipped_html_url(&url) {
                        continue;
                    }
                    let final_title = if title.trim().is_empty() {
                        humanize_zim_url(&url)
                    } else {
                        title
                    };
                    html_entries.push(ZimHtmlEntry {
                        cluster,
                        blob,
                        url,
                        title: final_title,
                    });
                } else if is_image {
                    let norm_url =
                        normalize_zim_image_key(namespace, &url, self.header.major_version);
                    if is_ui_chrome_image(&norm_url) {
                        continue;
                    }
                    let img_entry = ZimImageEntry {
                        cluster,
                        blob,
                        mime_idx,
                    };
                    image_index
                        .entry(norm_url.to_ascii_lowercase())
                        .or_insert(img_entry);
                }
            }
        }

        // Sort HTML entries by `(cluster, blob)` so HTML cluster reads are strictly sequential.
        html_entries.sort_unstable_by_key(|e| (e.cluster, e.blob));
        if let Some(limit) = max_html {
            html_entries.truncate(limit);
        }

        Ok((html_entries, image_index))
    }

    fn read_blob(&mut self, cluster_idx: u32, blob_idx: u32) -> Result<Vec<u8>> {
        let idx = cluster_idx as usize;
        if idx >= self.cluster_offsets.len() {
            return Err(PergamonError::InvalidPack(format!(
                "ZIM cluster index {cluster_idx} out of bounds"
            )));
        }

        if let Some(cached) = self.cache.get(cluster_idx) {
            return slice_blob_from_cluster(&cached.payload, cached.extended, blob_idx);
        }

        let start = self.cluster_offsets[idx];
        let end = self.cluster_ends[idx];
        if end <= start + 1 {
            return Err(PergamonError::InvalidPack(format!(
                "empty ZIM cluster {cluster_idx}"
            )));
        }

        self.file.seek(SeekFrom::Start(start))?;
        let mut info = [0u8; 1];
        self.file.read_exact(&mut info)?;
        let compression = info[0] & 0x0F;
        let extended = (info[0] & 0x10) != 0;

        // Fast zero-copy-seek path for uncompressed clusters (often large media clusters).
        if compression == COMP_DEFAULT || compression == COMP_NONE {
            return read_uncompressed_blob(&mut self.file, start + 1, end, extended, blob_idx);
        }

        let raw_comp_len = end - (start + 1);
        let comp_len = usize::try_from(raw_comp_len).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "ZIM cluster {cluster_idx} compressed size {raw_comp_len} overflows usize"
            ))
        })?;
        if comp_len > MAX_ZIM_CLUSTER_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "ZIM cluster {cluster_idx} compressed size {comp_len} B exceeds max {MAX_ZIM_CLUSTER_BYTES} B"
            )));
        }
        let mut comp_buf = vec![0u8; comp_len];
        self.file.read_exact(&mut comp_buf)?;

        let payload = match compression {
            COMP_ZSTD => decompress_zstd_capped(&comp_buf, cluster_idx, MAX_ZIM_CLUSTER_BYTES)?,
            COMP_LZMA2 => decompress_lzma2_via_xz(&comp_buf, cluster_idx)?,
            other => {
                return Err(PergamonError::UnsupportedVersion(format!(
                    "unsupported ZIM cluster compression {other} in cluster {cluster_idx}"
                )));
            }
        };

        let result = slice_blob_from_cluster(&payload, extended, blob_idx)?;
        self.cache
            .insert(cluster_idx, CachedCluster { extended, payload });
        Ok(result)
    }
}

/// Builds a single `.perg` pack from an OpenZIM `.zim` archive.
pub fn build_zim_pack(
    zim_path: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    let report = build_zim_packs_sharded(
        zim_path,
        output_path,
        meta,
        options,
        ZimBuildOptions::default(),
    )?;
    report
        .packs
        .into_iter()
        .next()
        .map(|(_, stats)| stats)
        .ok_or_else(|| PergamonError::InvalidPack("no .perg pack was produced from ZIM".to_owned()))
}

/// Streams an OpenZIM `.zim` archive into one or more bounded `.perg` pack shards.
pub fn build_zim_packs_sharded(
    zim_path: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
    zim_opts: ZimBuildOptions,
) -> Result<ZimBuildReport> {
    let mut reader = ZimReader::open(zim_path)?;
    tracing::info!(
        path = %zim_path.display(),
        version = reader.header.major_version,
        entries = reader.header.article_count,
        clusters = reader.header.cluster_count,
        "scanning OpenZIM directory"
    );

    let include_images = options.media_tier != MediaTier::Text;
    let (html_entries, image_index) =
        reader.scan_directory(zim_path, options.max_documents, include_images)?;
    tracing::info!(
        html_docs = html_entries.len(),
        image_keys = image_index.len(),
        "OpenZIM directory indexed"
    );

    let total_docs = html_entries.len();
    let shard_size = zim_opts.shard_docs.filter(|&n| n > 0 && total_docs > n);

    let shard_ranges: Vec<(usize, usize)> = match shard_size {
        Some(n) => {
            let mut ranges = Vec::new();
            let mut start = 0usize;
            while start < total_docs {
                let end = (start + n).min(total_docs);
                ranges.push((start, end));
                start = end;
            }
            ranges
        }
        None => vec![(0, total_docs)],
    };

    let num_shards = shard_ranges.len();
    let mut built_packs = Vec::new();
    let mut shards_skipped = 0usize;

    for (idx, (start, end)) in shard_ranges.into_iter().enumerate() {
        let vol = idx + 1;
        let (shard_out, shard_meta) = if num_shards == 1 {
            (output_path.to_path_buf(), meta.clone())
        } else {
            let shard_out = numbered_shard_path(output_path, vol);
            let mut sm = meta.clone();
            sm.pack_id = format!("{}-{vol:02}", meta.pack_id);
            sm.title = format!("{} (Vol. {vol:02}/{num_shards:02})", meta.title);
            (shard_out, sm)
        };

        if zim_opts.resume
            && shard_out.is_file()
            && verify_pack(&shard_out).is_ok_and(|r| r.is_ok())
        {
            tracing::info!(
                shard = vol,
                total = num_shards,
                path = %shard_out.display(),
                "skipping already-verified ZIM shard"
            );
            shards_skipped += 1;
            continue;
        }

        if let Some(parent) = shard_out.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let stats = build_one_zim_shard(
            &mut reader,
            &html_entries[start..end],
            &image_index,
            &shard_out,
            shard_meta,
            &options,
        )?;
        built_packs.push((shard_out, stats));
    }

    Ok(ZimBuildReport {
        packs: built_packs,
        shards_skipped,
    })
}

fn build_one_zim_shard(
    reader: &mut ZimReader,
    entries: &[ZimHtmlEntry],
    image_index: &HashMap<String, ZimImageEntry>,
    output_path: &Path,
    mut meta: PackMetaInput,
    options: &BuildOptions,
) -> Result<BuildStats> {
    meta.media_tier = options.media_tier;
    let pack_id = meta.pack_id.clone();
    let language = meta.language.clone();
    let mut writer = PackWriter::create(output_path, meta, options.solid_block.clone())?;

    let mut seen_slugs: HashSet<String> = HashSet::with_capacity(entries.len());
    let mut ingested_assets: HashMap<String, bool> = HashMap::new();
    let mut blobs_stored = 0usize;
    let mut blobs_dropped = 0usize;
    let mut skipped_files = 0usize;

    for entry in entries {
        let Ok(raw_bytes) = reader.read_blob(entry.cluster, entry.blob) else {
            skipped_files += 1;
            continue;
        };
        let raw_html = String::from_utf8_lossy(&raw_bytes);
        let distilled = distill_html_with_data_images(&raw_html, options.media_tier != MediaTier::Text);
        if distilled.plain_text.trim().is_empty() {
            skipped_files += 1;
            continue;
        }

        let doc_dir = parent_dir_slash(&entry.url);
        let (rewritten_html, stored_delta, dropped_delta) = rewrite_zim_html_images(
            &distilled.html,
            &doc_dir,
            &pack_id,
            options.media_tier,
            reader,
            image_index,
            &mut writer,
            &mut ingested_assets,
        )?;
        blobs_stored += stored_delta;
        blobs_dropped += dropped_delta;

        let base_slug = slugify(&entry.url);
        let slug = unique_slug(&base_slug, &mut seen_slugs);
        let metadata_json = serde_json::json!({
            "source_format": "zim",
            "zim_url": entry.url,
        })
        .to_string();

        let (html, toc) = inject_heading_ids_and_extract_toc(&rewritten_html);
        let toc_json = if toc.is_empty() {
            None
        } else {
            serde_json::to_string(&toc).ok()
        };
        let summary = summarize_html_body(&html, &entry.title, 240);

        let mut taxonomy = Vec::new();
        for taxon in &options.default_taxonomy {
            if !taxonomy.contains(taxon) {
                taxonomy.push(taxon.clone());
            }
        }
        for taxon in classify_taxonomy(
            &entry.title,
            &[entry.title.as_str()],
            &distilled.plain_text,
        ) {
            if !taxonomy.contains(&taxon) {
                taxonomy.push(taxon);
            }
        }

        let doc = DocumentInput {
            slug,
            parent_slug: None,
            doc_type: DocType::Article,
            title: entry.title.clone(),
            subtitle: None,
            author: None,
            published_year: None,
            language: language.clone(),
            summary,
            content_format: ContentFormat::Html,
            body: html.into_bytes(),
            plain_text: distilled.plain_text,
            toc_json,
            metadata_json: Some(metadata_json),
            word_count: distilled.word_count,
            taxonomy,
        };
        writer.add_document(doc);
    }

    let final_meta = writer.finish()?;
    Ok(BuildStats {
        meta: final_meta,
        blobs_stored,
        blobs_dropped,
        skipped_files,
    })
}

#[allow(clippy::too_many_arguments)]
fn rewrite_zim_html_images(
    html: &str,
    doc_dir: &str,
    pack_id: &str,
    media_tier: MediaTier,
    reader: &mut ZimReader,
    image_index: &HashMap<String, ZimImageEntry>,
    writer: &mut PackWriter,
    ingested_assets: &mut HashMap<String, bool>,
) -> Result<(String, usize, usize)> {
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    let mut blobs_stored = 0usize;
    let mut blobs_dropped = 0usize;

    while let Some(rel_lt) = html[pos..].find('<') {
        let tag_start = pos + rel_lt;
        out.push_str(&html[pos..tag_start]);

        let Some(rel_gt) = html[tag_start..].find('>') else {
            out.push_str(&html[tag_start..]);
            return Ok((out, blobs_stored, blobs_dropped));
        };
        let tag_end = tag_start + rel_gt + 1;
        let tag = &html[tag_start..tag_end];

        if !is_img_start_tag(tag) {
            out.push_str(tag);
            pos = tag_end;
            continue;
        }

        let src = extract_tag_attr(tag, "src").unwrap_or_default();
        let alt = extract_tag_attr(tag, "alt").unwrap_or_default();

        if let Some((asset_key, img_entry)) = resolve_zim_image(doc_dir, &src, image_index) {
            let mime = reader
                .mimes
                .get(img_entry.mime_idx as usize)
                .map(|m| base_mime(m).to_owned())
                .unwrap_or_else(|| "application/octet-stream".to_owned());

            // Check media policy BEFORE reading image blob bytes from the ZIM cluster!
            let class = classify_asset(&asset_key, &mime, &alt);
            let decision = decide_media_for_asset(class, media_tier, &asset_key, &mime);

            if matches!(decision, MediaDecision::DropToAltText) {
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    ingested_assets.entry(asset_key)
                {
                    slot.insert(false);
                    blobs_dropped += 1;
                }
                emit_alt_fallback(&mut out, &alt);
            } else {
                let kept = if let Some(&prev) = ingested_assets.get(&asset_key) {
                    prev
                } else {
                    match reader.read_blob(img_entry.cluster, img_entry.blob) {
                        Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_SINGLE_ASSET_BYTES => {
                            let stored =
                                ingest_asset(writer, &asset_key, &mime, &alt, &bytes, media_tier)?;
                            if stored {
                                blobs_stored += 1;
                            } else {
                                blobs_dropped += 1;
                            }
                            ingested_assets.insert(asset_key.clone(), stored);
                            stored
                        }
                        _ => {
                            ingested_assets.insert(asset_key.clone(), false);
                            blobs_dropped += 1;
                            false
                        }
                    }
                };

                if kept {
                    out.push_str("<img src=\"/asset/");
                    out.push_str(&escape_html_attr(pack_id));
                    out.push('/');
                    out.push_str(&escape_html_attr(&asset_key));
                    out.push('"');
                    if !alt.is_empty() {
                        out.push_str(" alt=\"");
                        out.push_str(&escape_html_attr(&alt));
                        out.push('"');
                    }
                    out.push('>');
                } else {
                    emit_alt_fallback(&mut out, &alt);
                }
            }
        } else {
            // Unresolved external or dropped chrome image -> clean alt fallback
            emit_alt_fallback(&mut out, &alt);
        }

        pos = tag_end;
    }

    out.push_str(&html[pos..]);
    Ok((out, blobs_stored, blobs_dropped))
}

fn emit_alt_fallback(out: &mut String, alt: &str) {
    let trimmed = alt.trim();
    if !trimmed.is_empty() {
        out.push_str("<span class=\"img-alt\">[");
        out.push_str(&escape_html_text(trimmed));
        out.push_str("]</span>");
    }
}

fn resolve_zim_image(
    doc_dir: &str,
    raw_src: &str,
    image_index: &HashMap<String, ZimImageEntry>,
) -> Option<(String, ZimImageEntry)> {
    let clean = raw_src
        .split(['#', '?'])
        .next()
        .unwrap_or("")
        .trim()
        .replace('\\', "/");
    if clean.is_empty()
        || clean.starts_with("http://")
        || clean.starts_with("https://")
        || clean.starts_with("data:")
    {
        return None;
    }

    let decoded = if clean.contains('%') {
        percent_decode(&clean)
    } else {
        clean.clone()
    };

    let mut candidates = Vec::with_capacity(6);
    if let Some(norm) = normalize_rel_path(doc_dir, &clean) {
        candidates.push(norm);
    }
    if decoded != clean
        && let Some(norm) = normalize_rel_path(doc_dir, &decoded)
    {
        candidates.push(norm);
    }
    let stripped = decoded.trim_start_matches('/').trim_start_matches("../");
    if !stripped.is_empty() {
        candidates.push(stripped.to_owned());
        if !stripped.starts_with("I/") {
            candidates.push(format!("I/{stripped}"));
        }
    }

    for cand in candidates {
        let lookup = if cand.bytes().any(|b| b.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(cand.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(cand.as_str())
        };
        if let Some(&entry) = image_index.get(lookup.as_ref()) {
            return Some((cand, entry));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// OpenZIM low-level binary helpers
// ---------------------------------------------------------------------------

fn read_mime_list(file: &mut File, pos: u64) -> Result<Vec<String>> {
    file.seek(SeekFrom::Start(pos))?;
    let mut reader = BufReader::new(file);
    let mut mimes = Vec::new();
    loop {
        let s = read_c_string(&mut reader)?;
        if s.is_empty() {
            break;
        }
        mimes.push(s);
        if mimes.len() > 65_530 {
            break;
        }
    }
    Ok(mimes)
}

fn read_cluster_table(
    file: &mut File,
    cluster_ptr_pos: u64,
    cluster_count: u32,
    file_len: u64,
) -> Result<(Vec<u64>, Vec<u64>)> {
    let byte_len_u64 = u64::from(cluster_count)
        .checked_mul(8)
        .ok_or_else(|| PergamonError::InvalidPack("ZIM cluster table size overflow".to_owned()))?;
    let table_end = cluster_ptr_pos
        .checked_add(byte_len_u64)
        .ok_or_else(|| PergamonError::InvalidPack("ZIM cluster table offset overflow".to_owned()))?;
    if table_end > file_len {
        return Err(PergamonError::InvalidPack(format!(
            "ZIM cluster table ({cluster_count} entries at {cluster_ptr_pos}) exceeds file length {file_len}"
        )));
    }
    let byte_len = usize::try_from(byte_len_u64).map_err(|_| {
        PergamonError::InvalidPack("ZIM cluster table size exceeds addressable memory".to_owned())
    })?;
    let count = cluster_count as usize;
    file.seek(SeekFrom::Start(cluster_ptr_pos))?;
    let mut raw = vec![0u8; byte_len];
    file.read_exact(&mut raw)?;

    let mut offsets = Vec::with_capacity(count);
    let mut sorted = Vec::with_capacity(count);
    for i in 0..count {
        let off = read_u64_le(&raw, i * 8);
        offsets.push(off);
        sorted.push((off, i));
    }
    sorted.sort_unstable_by_key(|&(off, _)| off);

    let mut ends = vec![file_len; count];
    for pos in 0..sorted.len() {
        let (cur_off, orig_idx) = sorted[pos];
        let mut next_end = file_len;
        for &(cand_off, _) in &sorted[pos + 1..] {
            if cand_off > cur_off {
                next_end = cand_off;
                break;
            }
        }
        ends[orig_idx] = next_end;
    }

    Ok((offsets, ends))
}

fn read_uncompressed_blob(
    file: &mut File,
    data_start: u64,
    cluster_end: u64,
    extended: bool,
    blob_idx: u32,
) -> Result<Vec<u8>> {
    let off_size: u64 = if extended { 8 } else { 4 };
    let table_pos = data_start + u64::from(blob_idx) * off_size;
    if table_pos + off_size * 2 > cluster_end {
        return Err(PergamonError::InvalidPack(format!(
            "uncompressed ZIM blob {blob_idx} offset out of bounds"
        )));
    }
    file.seek(SeekFrom::Start(table_pos))?;
    let (blob_start, blob_end) = if extended {
        let mut b = [0u8; 16];
        file.read_exact(&mut b)?;
        (read_u64_le(&b, 0), read_u64_le(&b, 8))
    } else {
        let mut b = [0u8; 8];
        file.read_exact(&mut b)?;
        (u64::from(read_u32_le(&b, 0)), u64::from(read_u32_le(&b, 4)))
    };

    if blob_end < blob_start || data_start + blob_end > cluster_end {
        return Err(PergamonError::InvalidPack(format!(
            "invalid uncompressed ZIM blob range {blob_start}..{blob_end}"
        )));
    }
    let len = (blob_end - blob_start) as usize;
    let mut out = vec![0u8; len];
    file.seek(SeekFrom::Start(data_start + blob_start))?;
    file.read_exact(&mut out)?;
    Ok(out)
}

fn slice_blob_from_cluster(payload: &[u8], extended: bool, blob_idx: u32) -> Result<Vec<u8>> {
    let off_size = if extended { 8usize } else { 4usize };
    let idx = blob_idx as usize;
    let off_pos = idx
        .checked_mul(off_size)
        .ok_or_else(|| PergamonError::InvalidPack("ZIM blob index overflow".to_owned()))?;
    if off_pos + off_size * 2 > payload.len() {
        return Err(PergamonError::InvalidPack(format!(
            "ZIM blob {blob_idx} offset table out of bounds"
        )));
    }
    let (start, end) = if extended {
        (
            read_u64_le(payload, off_pos) as usize,
            read_u64_le(payload, off_pos + 8) as usize,
        )
    } else {
        (
            read_u32_le(payload, off_pos) as usize,
            read_u32_le(payload, off_pos + 4) as usize,
        )
    };
    if end < start || end > payload.len() {
        return Err(PergamonError::InvalidPack(format!(
            "ZIM blob {blob_idx} slice {start}..{end} out of bounds (len={})",
            payload.len()
        )));
    }
    Ok(payload[start..end].to_vec())
}

fn decompress_zstd_capped(comp_buf: &[u8], cluster_idx: u32, max_bytes: usize) -> Result<Vec<u8>> {
    let decoder = zstd::stream::Decoder::new(comp_buf).map_err(|err| {
        PergamonError::Compression(format!("ZIM Zstd cluster {cluster_idx}: {err}"))
    })?;
    let limit = (max_bytes as u64).saturating_add(1);
    let mut out = Vec::new();
    decoder.take(limit).read_to_end(&mut out).map_err(|err| {
        PergamonError::Compression(format!("ZIM Zstd cluster {cluster_idx}: {err}"))
    })?;
    if out.len() > max_bytes {
        return Err(PergamonError::Compression(format!(
            "ZIM Zstd cluster {cluster_idx} exceeded max decompressed size ({max_bytes} B)"
        )));
    }
    Ok(out)
}

fn decompress_lzma2_via_xz(comp_buf: &[u8], cluster_idx: u32) -> Result<Vec<u8>> {
    decompress_lzma2_via_xz_capped(comp_buf, cluster_idx, MAX_ZIM_CLUSTER_BYTES)
}

fn decompress_lzma2_via_xz_capped(
    comp_buf: &[u8],
    cluster_idx: u32,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut child = Command::new("xz")
        .args(["-dc"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            PergamonError::Compression(format!(
                "ZIM LZMA2 cluster {cluster_idx} requires `xz` on PATH: {err}"
            ))
        })?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or_else(|| {
        PergamonError::Compression(format!("xz missing stdout for ZIM cluster {cluster_idx}"))
    })?;
    let stderr = child.stderr.take();

    std::thread::scope(|s| {
        let write_handle = s.spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(comp_buf);
            }
        });
        let stderr_handle = s.spawn(move || -> Vec<u8> {
            let mut err_buf = Vec::new();
            if let Some(stderr) = stderr {
                let _ = stderr.take(8192).read_to_end(&mut err_buf);
            }
            err_buf
        });

        let mut out = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        let read_res = stdout.take(limit).read_to_end(&mut out);

        if out.len() > max_bytes {
            let _ = child.kill();
            let _ = child.wait();
            let _ = write_handle.join();
            let _ = stderr_handle.join();
            return Err(PergamonError::Compression(format!(
                "ZIM LZMA2 cluster {cluster_idx} exceeded max decompressed size ({max_bytes} B)"
            )));
        }

        if let Err(err) = read_res {
            let _ = child.kill();
            let _ = child.wait();
            let _ = write_handle.join();
            let _ = stderr_handle.join();
            return Err(err.into());
        }

        let status = child.wait()?;
        let _ = write_handle.join();
        let err_bytes = stderr_handle.join().unwrap_or_default();

        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&err_bytes);
            return Err(PergamonError::Compression(format!(
                "xz -dc failed for ZIM cluster {cluster_idx}: {stderr_text}"
            )));
        }
        Ok(out)
    })
}

fn read_c_string<R: Read>(reader: &mut R) -> Result<String> {
    let mut bytes = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if reader.read(&mut b)? == 0 || b[0] == 0 {
            break;
        }
        bytes.push(b[0]);
        if bytes.len() > 65_536 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

// ---------------------------------------------------------------------------
// Path, HTML & UI-Chrome Filter Helpers
// ---------------------------------------------------------------------------

fn base_mime(raw: &str) -> &str {
    raw.split(';').next().unwrap_or(raw).trim()
}

fn normalize_zim_image_key(namespace: u8, url: &str, major_version: u16) -> String {
    let trimmed = url.trim_start_matches('/');
    if major_version == 5 && namespace != b'C' {
        format!("{}/{trimmed}", namespace as char)
    } else {
        trimmed.to_owned()
    }
}

fn is_skipped_html_url(url: &str) -> bool {
    let trimmed = url.trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.starts_with("_assets_/")
        || trimmed.starts_with("-/")
        || trimmed.starts_with("_res/")
        || trimmed.starts_with("_mw_/")
    {
        return true;
    }
    let check = trimmed.strip_prefix("A/").unwrap_or(trimmed);
    const SKIP_PREFIXES: &[&str] = &[
        "Special:",
        "User:",
        "User_talk:",
        "Talk:",
        "Wikipedia:",
        "Wikipedia_talk:",
        "Help:",
        "Help_talk:",
        "Template:",
        "Template_talk:",
        "Category:",
        "Category_talk:",
        "File:",
        "File_talk:",
        "Portal:",
        "Portal_talk:",
        "Module:",
        "Draft:",
        "MediaWiki:",
        "Book:",
    ];
    SKIP_PREFIXES.iter().any(|p| check.starts_with(p))
}

fn is_ui_chrome_image(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    const CHROME_PATTERNS: &[&str] = &[
        "ambox_",
        "oojs_ui_icon",
        "commons-logo",
        "wikimedia-logo",
        "wikipedia-logo",
        "wiktionary-logo",
        "wikibooks-logo",
        "wikivoyage-logo",
        "wikisource-logo",
        "wiki_letter",
        "question_book",
        "nuvola_",
        "crystal_clear",
        "edit-clear",
        "padlock",
        "speaker_icon",
        "loudspeaker",
        "portal-puzzle",
        "symbol_support",
        "symbol_question",
        "cscr-featured",
        "flag_of_",
        "coat_of_arms",
        "favicon",
    ];
    CHROME_PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn humanize_zim_url(url: &str) -> String {
    let stripped = url
        .trim_start_matches('/')
        .strip_prefix("A/")
        .unwrap_or(url.trim_start_matches('/'));
    let base = stripped
        .strip_suffix(".html")
        .or_else(|| stripped.strip_suffix(".htm"))
        .unwrap_or(stripped);
    percent_decode(base).replace('_', " ")
}

fn numbered_shard_path(base_output: &Path, vol: usize) -> PathBuf {
    let stem = base_output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("pack");
    let ext = base_output
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("perg");
    base_output.with_file_name(format!("{stem}-{vol:02}.{ext}"))
}

fn parent_dir_slash(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    }
}

fn normalize_rel_path(base_dir: &str, rel: &str) -> Option<String> {
    let mut stack: Vec<&str> = Vec::new();
    if !rel.starts_with('/') && !base_dir.is_empty() {
        for part in base_dir.split('/') {
            if !part.is_empty() && part != "." {
                stack.push(part);
            }
        }
    }
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            seg => stack.push(seg),
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_img_start_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    bytes.len() >= 5
        && bytes[0] == b'<'
        && bytes[1].eq_ignore_ascii_case(&b'i')
        && bytes[2].eq_ignore_ascii_case(&b'm')
        && bytes[3].eq_ignore_ascii_case(&b'g')
        && matches!(bytes[4], b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')
}

fn extract_tag_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let mut search_from = 4usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let idx = search_from + rel;
        let prev = lower.as_bytes().get(idx.saturating_sub(1)).copied();
        if !matches!(prev, Some(b' ' | b'\t' | b'\n' | b'\r')) {
            search_from = idx + needle.len();
            continue;
        }
        let rest = tag[idx + needle.len()..].trim_start();
        if let Some(after) = rest.strip_prefix('"') {
            let end = after.find('"')?;
            return Some(decode_html_entities(&after[..end]));
        }
        if let Some(after) = rest.strip_prefix('\'') {
            let end = after.find('\'')?;
            return Some(decode_html_entities(&after[..end]));
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        return Some(decode_html_entities(&rest[..end]));
    }
    None
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn escape_html_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergamon_core::pack::reader::PackReader;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pergamon-zim-test-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// Writes a spec-valid OpenZIM v6 Zstd-compressed `.zim` fixture for testing.
    fn write_synthetic_zim(
        path: &Path,
        mimes: &[&str],
        entries: &[(u16, u8, &str, &str, Vec<u8>)],
    ) {
        // Put all blobs into a single Zstd-compressed cluster (cluster 0).
        let num_blobs = entries.len();
        let table_bytes = (num_blobs + 1) * 4;
        let mut cluster_raw = Vec::new();
        let mut cur_off = table_bytes as u32;
        cluster_raw.extend_from_slice(&cur_off.to_le_bytes());
        for (_, _, _, _, data) in entries {
            cur_off += data.len() as u32;
            cluster_raw.extend_from_slice(&cur_off.to_le_bytes());
        }
        for (_, _, _, _, data) in entries {
            cluster_raw.extend_from_slice(data);
        }
        let cluster_zstd = zstd::bulk::compress(&cluster_raw, 3).expect("compress cluster");
        let mut cluster_bytes = Vec::with_capacity(1 + cluster_zstd.len());
        cluster_bytes.push(COMP_ZSTD);
        cluster_bytes.extend_from_slice(&cluster_zstd);

        // MIME list starts at byte 80.
        let mime_list_pos = ZIM_HEADER_LEN as u64;
        let mut mime_bytes = Vec::new();
        for m in mimes {
            mime_bytes.extend_from_slice(m.as_bytes());
            mime_bytes.push(0);
        }
        mime_bytes.push(0);

        let url_ptr_pos = mime_list_pos + mime_bytes.len() as u64;
        let dir_entries_start = url_ptr_pos + (entries.len() as u64) * 8;

        let mut dir_bytes = Vec::new();
        let mut ptrs = Vec::new();
        for (blob_idx, (mime_idx, ns, url, title, _)) in entries.iter().enumerate() {
            ptrs.push(dir_entries_start + dir_bytes.len() as u64);
            dir_bytes.extend_from_slice(&mime_idx.to_le_bytes());
            dir_bytes.push(0); // param_len
            dir_bytes.push(*ns);
            dir_bytes.extend_from_slice(&0u32.to_le_bytes()); // revision
            dir_bytes.extend_from_slice(&0u32.to_le_bytes()); // cluster 0
            dir_bytes.extend_from_slice(&(blob_idx as u32).to_le_bytes());
            dir_bytes.extend_from_slice(url.as_bytes());
            dir_bytes.push(0);
            dir_bytes.extend_from_slice(title.as_bytes());
            dir_bytes.push(0);
        }

        let cluster_ptr_pos = dir_entries_start + dir_bytes.len() as u64;
        let cluster_data_pos = cluster_ptr_pos + 8;

        let mut hdr = [0u8; ZIM_HEADER_LEN];
        hdr[0..4].copy_from_slice(&ZIM_MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&6u16.to_le_bytes());
        hdr[6..8].copy_from_slice(&3u16.to_le_bytes());
        hdr[24..28].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        hdr[28..32].copy_from_slice(&1u32.to_le_bytes());
        hdr[32..40].copy_from_slice(&url_ptr_pos.to_le_bytes());
        hdr[40..48].copy_from_slice(&url_ptr_pos.to_le_bytes());
        hdr[48..56].copy_from_slice(&cluster_ptr_pos.to_le_bytes());
        hdr[56..64].copy_from_slice(&mime_list_pos.to_le_bytes());

        let mut out = File::create(path).expect("create zim");
        out.write_all(&hdr).expect("write hdr");
        out.write_all(&mime_bytes).expect("write mimes");
        for p in ptrs {
            out.write_all(&p.to_le_bytes()).expect("write ptr");
        }
        out.write_all(&dir_bytes).expect("write dirs");
        out.write_all(&cluster_data_pos.to_le_bytes())
            .expect("write cluster ptr");
        out.write_all(&cluster_bytes).expect("write cluster");
    }

    fn base_meta(pack_id: &str) -> PackMetaInput {
        PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: "Test ZIM Pack".to_owned(),
            description: "Synthetic ZIM test".to_owned(),
            source_url: "https://download.kiwix.org/zim/".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Standard,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn zim_builder_filters_media_tiers_and_rewrites_assets() {
        let dir = temp_dir("media");
        let zim_path = dir.join("sample.zim");

        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><circle r='5'/></svg>".to_vec();
        let webp_stub = b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec();
        let jpg_stub = b"\xFF\xD8\xFF\xE0JFIF".to_vec();

        let article_html = r#"<!doctype html><html><body>
            <h1>Human Heart &amp; Medicinal Flora</h1>
            <p>Circulation anatomy and wild plant identification.</p>
            <img src="../I/heart_diagram.svg" alt="Human heart diagram">
            <img src="../I/circuit_schematic.svg.webp" alt="Oscillator circuit">
            <img src="../I/medicinal_plant_leaf.jpg" alt="Yarrow leaf identification">
            <img src="../I/portrait_person.jpg" alt="Portrait of author">
            <img src="../I/Ambox_important.svg.png" alt="Notice">
        </body></html>"#
            .as_bytes()
            .to_vec();

        write_synthetic_zim(
            &zim_path,
            &[
                "text/html; charset=UTF-8",
                "image/svg+xml",
                "image/webp",
                "image/jpeg",
                "image/png",
            ],
            &[
                (0, b'C', "A/Heart", "Human Heart", article_html),
                (1, b'C', "I/heart_diagram.svg", "", svg),
                (2, b'C', "I/circuit_schematic.svg.webp", "", webp_stub),
                (3, b'C', "I/medicinal_plant_leaf.jpg", "", jpg_stub.clone()),
                (3, b'C', "I/portrait_person.jpg", "", jpg_stub.clone()),
                (4, b'C', "I/Ambox_important.svg.png", "", jpg_stub),
            ],
        );

        // 1. Standard tier: keeps SVG + rasterized .svg.webp diagram + medicinal plant photo;
        //    drops decorative portrait and Wikipedia UI chrome icon.
        let std_out = dir.join("std.perg");
        let std_stats = build_zim_pack(
            &zim_path,
            &std_out,
            base_meta("wiki-std"),
            BuildOptions {
                media_tier: MediaTier::Standard,
                ..BuildOptions::default()
            },
        )
        .expect("build standard");
        assert_eq!(std_stats.meta.document_count, 1);
        assert_eq!(std_stats.blobs_stored, 3);
        assert_eq!(std_stats.blobs_dropped, 1); // portrait dropped; Ambox filtered as chrome
        assert!(verify_pack(&std_out).expect("verify").is_ok());

        let reader = PackReader::open(&std_out, 1024, 2).expect("open");
        let doc = reader.get_document_by_slug("a-heart").expect("get");
        let body = String::from_utf8(reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(body.contains("/asset/wiki-std/I/heart_diagram.svg"));
        assert!(body.contains("/asset/wiki-std/I/circuit_schematic.svg.webp"));
        assert!(body.contains("/asset/wiki-std/I/medicinal_plant_leaf.jpg"));
        assert!(!body.contains("portrait_person.jpg"));
        assert!(body.contains("[Portrait of author]"));
        assert!(!body.contains("Ambox_important"));

        // 2. Diagrams tier: keeps SVG + rasterized .svg.webp schematic; drops plant photo + portrait.
        let diag_out = dir.join("diag.perg");
        let diag_stats = build_zim_pack(
            &zim_path,
            &diag_out,
            base_meta("wiki-diag"),
            BuildOptions {
                media_tier: MediaTier::Diagrams,
                ..BuildOptions::default()
            },
        )
        .expect("build diagrams");
        assert_eq!(diag_stats.blobs_stored, 2);
        assert_eq!(diag_stats.blobs_dropped, 2);
        assert!(verify_pack(&diag_out).expect("verify").is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zim_builder_shards_and_resumes_cleanly() {
        let dir = temp_dir("shard");
        let zim_path = dir.join("multi.zim");

        write_synthetic_zim(
            &zim_path,
            &["text/html"],
            &[
                (
                    0,
                    b'C',
                    "A/Alpha",
                    "Alpha",
                    b"<p>Alpha engineering content.</p>".to_vec(),
                ),
                (
                    0,
                    b'C',
                    "A/Beta",
                    "Beta",
                    b"<p>Beta medicine content.</p>".to_vec(),
                ),
                (
                    0,
                    b'C',
                    "A/Gamma",
                    "Gamma",
                    b"<p>Gamma agriculture content.</p>".to_vec(),
                ),
            ],
        );

        let base_out = dir.join("wiki.perg");
        let report = build_zim_packs_sharded(
            &zim_path,
            &base_out,
            base_meta("wiki"),
            BuildOptions::default(),
            ZimBuildOptions {
                shard_docs: Some(2),
                resume: true,
            },
        )
        .expect("sharded build");

        assert_eq!(report.packs.len(), 2);
        assert_eq!(report.shards_skipped, 0);
        assert!(dir.join("wiki-01.perg").is_file());
        assert!(dir.join("wiki-02.perg").is_file());
        assert!(verify_pack(&dir.join("wiki-01.perg")).expect("v1").is_ok());
        assert!(verify_pack(&dir.join("wiki-02.perg")).expect("v2").is_ok());

        // Re-running with resume=true skips both already-verified shards.
        let report2 = build_zim_packs_sharded(
            &zim_path,
            &base_out,
            base_meta("wiki"),
            BuildOptions::default(),
            ZimBuildOptions {
                shard_docs: Some(2),
                resume: true,
            },
        )
        .expect("resume build");
        assert_eq!(report2.packs.len(), 0);
        assert_eq!(report2.shards_skipped, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_cluster_table_rejects_overflow_and_oob() {
        let dir = temp_dir("cluster-table-bounds");
        let file_path = dir.join("dummy.zim");
        std::fs::write(&file_path, [0u8; 64]).expect("write dummy");
        let mut file = File::open(&file_path).expect("open dummy");

        // Out-of-bounds: cluster_count * 8 exceeds file_len (64)
        let oob = read_cluster_table(&mut file, 16, 10, 64);
        assert!(oob.is_err());

        // Offset + byte_len overflow u64
        let overflow = read_cluster_table(&mut file, u64::MAX - 4, 1, 64);
        assert!(overflow.is_err());

        // Huge cluster_count exceeding file_len
        let huge = read_cluster_table(&mut file, 0, u32::MAX, 64);
        assert!(huge.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn xz_available() -> bool {
        Command::new("xz")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn compress_with_xz(raw: &[u8]) -> Vec<u8> {
        let mut child = Command::new("xz")
            .args(["-c"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn xz -c");
        let mut stdin = child.stdin.take().expect("stdin");
        let raw_owned = raw.to_vec();
        let writer = std::thread::spawn(move || {
            stdin.write_all(&raw_owned).expect("write xz stdin");
        });
        let output = child.wait_with_output().expect("wait xz");
        writer.join().expect("join writer");
        assert!(output.status.success(), "xz -c failed");
        output.stdout
    }

    #[test]
    fn decompress_lzma2_via_xz_large_payload_no_deadlock() {
        if !xz_available() {
            return;
        }
        // Generate >128 KiB of incompressible pseudo-random data so BOTH compressed
        // input and decompressed output exceed the ~64 KiB OS pipe buffer.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut raw = vec![0u8; 192 * 1024];
        for chunk in raw.chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }

        let comp = compress_with_xz(&raw);
        assert!(
            comp.len() > 64 * 1024,
            "expected compressed payload > 64 KiB, got {}",
            comp.len()
        );

        let decompressed = decompress_lzma2_via_xz(&comp, 0).expect("decompress >128 KiB");
        assert_eq!(decompressed, raw);
    }

    #[test]
    fn cluster_decompression_rejects_payloads_exceeding_cap() {
        let raw = vec![b'A'; 4096];
        let zstd_comp = zstd::bulk::compress(&raw, 3).expect("zstd compress");

        assert!(decompress_zstd_capped(&zstd_comp, 0, 4096).is_ok());
        let zstd_err = decompress_zstd_capped(&zstd_comp, 0, 1024);
        assert!(zstd_err.is_err());

        if xz_available() {
            let xz_comp = compress_with_xz(&raw);
            assert!(decompress_lzma2_via_xz_capped(&xz_comp, 0, 4096).is_ok());
            let xz_err = decompress_lzma2_via_xz_capped(&xz_comp, 0, 1024);
            assert!(xz_err.is_err());
        }
    }

    #[test]
    fn media_tier_text_strips_inline_data_uris_and_skips_image_index() {
        let dir = temp_dir("text-tier");
        let zim_path = dir.join("text.zim");
        let out_path = dir.join("text.perg");

        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><circle r='5'/></svg>".to_vec();
        let html = br#"<!doctype html><html><body>
            <h1>Botany Field Guide</h1>
            <p>Leaf venation and bark patterns.</p>
            <img src="data:image/png;base64,iVBORw0KGgo=" alt="Inline leaf">
            <img src="../I/leaf_diagram.svg" alt="Leaf diagram">
        </body></html>"#
            .to_vec();

        write_synthetic_zim(
            &zim_path,
            &["text/html; charset=UTF-8", "image/svg+xml"],
            &[
                (0, b'C', "A/Botany", "Botany Field Guide", html),
                (1, b'C', "I/leaf_diagram.svg", "", svg),
            ],
        );

        // scan_directory with include_images=false must skip populating image_index
        let zim_reader = ZimReader::open(&zim_path).expect("open zim");
        let (html_entries, image_index) = zim_reader
            .scan_directory(&zim_path, None, false)
            .expect("scan without images");
        assert_eq!(html_entries.len(), 1);
        assert!(image_index.is_empty());

        let stats = build_zim_pack(
            &zim_path,
            &out_path,
            base_meta("wiki-text"),
            BuildOptions {
                media_tier: MediaTier::Text,
                ..BuildOptions::default()
            },
        )
        .expect("build text tier");

        assert_eq!(stats.meta.media_tier, MediaTier::Text);
        assert_eq!(stats.blobs_stored, 0);
        assert!(verify_pack(&out_path).expect("verify").is_ok());

        let reader = PackReader::open(&out_path, 1024, 2).expect("open pack");
        let doc = reader.get_document_by_slug("a-botany").expect("get doc");
        let body = String::from_utf8(reader.read_document_body(&doc).expect("body")).expect("utf8");
        assert!(!body.contains("data:image/"));
        assert!(!body.contains("/asset/"));
        assert!(body.contains("[Leaf diagram]"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
