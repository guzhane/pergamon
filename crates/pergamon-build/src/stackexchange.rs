//! Stack Exchange XML dump Q&A builder (`build stackexchange`, PGM-206).
//!
//! Streams `Posts.xml` (and an optional sibling `Comments.xml`) from a Stack
//! Exchange data dump through a temporary RAII-cleaned on-disk partitioned
//! staging directory, groups each question with its highest-ranked answers and
//! top comments regardless of XML element ordering, distills the HTML bodies,
//! and streams `DocType::Qa` documents one question at a time into `PackWriter`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};

use pergamon_core::error::{PergamonError, Result};
use pergamon_core::pack::types::{ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput};
use pergamon_core::pack::writer::PackWriter;
use pergamon_core::taxonomy::classify_taxonomy;

use crate::builder::{
    BuildOptions, BuildStats, inject_heading_ids_and_extract_toc, slugify, summarize_plain_text,
    unique_slug,
};
use crate::distill::distill_html_with_data_images;

/// Maximum number of answers kept per question to keep packs compact.
const MAX_ANSWERS_PER_QUESTION: usize = 8;

/// Maximum number of highest-scored comments retained per post.
const MAX_COMMENTS_PER_POST: usize = 5;

/// Number of on-disk hash partitions used to bound memory during the question/answer/comment join.
const NUM_PARTITIONS: usize = 32;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII guard for the sibling on-disk staging directory. Always deleted on drop.
struct StagingDirGuard {
    path: PathBuf,
}

impl StagingDirGuard {
    fn create_sibling(output_path: &Path) -> Result<Self> {
        let pid = std::process::id();
        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut os = OsString::from(output_path.as_os_str());
        os.push(format!(".se-staging-{pid}-{seq}.tmp"));
        let path = PathBuf::from(os);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn file_path(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn partition_for(id: i64) -> usize {
    (id.unsigned_abs() % (NUM_PARTITIONS as u64)) as usize
}

/// Streams a Stack Exchange XML dump (`Posts.xml` + optional `Comments.xml`) into a `.perg` pack.
///
/// `input_path` may be either a directory containing `Posts.xml` (and optionally
/// `Comments.xml`) or a direct path to a `Posts.xml` file (in which case a sibling
/// `Comments.xml` in the same directory is loaded if present).
///
/// Questions, answers, and comments are staged on disk in a sibling temporary directory
/// (cleaned up via RAII on drop) so out-of-order and orphan answers never grow unbounded
/// in RAM, and finished Q&A documents are streamed into `PackWriter` one question at a time.
///
/// # Errors
///
/// Returns an error if `Posts.xml` cannot be found or opened, if `Posts.xml` or
/// `Comments.xml` contains malformed XML, or if the output pack cannot be written.
pub fn build_stackexchange_pack(
    input_path: &Path,
    output_path: &Path,
    meta: PackMetaInput,
    options: BuildOptions,
) -> Result<BuildStats> {
    let BuildOptions {
        solid_block,
        media_tier,
        default_taxonomy,
        max_documents,
    } = options;
    let allow_data_images = media_tier != MediaTier::Text;
    let language = meta.language.clone();

    let (posts_path, comments_path) = resolve_dump_paths(input_path)?;
    let staging = StagingDirGuard::create_sibling(output_path)?;

    // Phase 1: stream Posts.xml into on-disk hash partitions (1 XML row in RAM at a time).
    let skipped_rows = stage_posts_xml(&posts_path, &staging, max_documents)?;

    // Phase 2: join answers per partition on disk, discarding orphans without allocating bodies
    // and retaining only top-MAX_ANSWERS_PER_QUESTION per question.
    let track_comments = comments_path.is_some();
    let mut relevant_post_to_bucket: HashMap<i64, u8> = HashMap::new();
    for bucket in 0..NUM_PARTITIONS {
        join_partition_answers(
            &staging,
            bucket,
            track_comments.then_some(&mut relevant_post_to_bucket),
        )?;
    }

    // Phase 3: stream Comments.xml into per-question-bucket files, dropping irrelevant posts.
    if let Some(ref cpath) = comments_path
        && !relevant_post_to_bucket.is_empty()
    {
        stage_comments_xml(cpath, &staging, &relevant_post_to_bucket)?;
    }
    drop(relevant_post_to_bucket);

    // Phase 4: stream joined questions into PackWriter one question at a time.
    let mut writer = PackWriter::create(output_path, meta, solid_block)?;
    for bucket in 0..NUM_PARTITIONS {
        let joined_path = staging.file_path(&format!("joined_{bucket}.bin"));
        if !joined_path.is_file() {
            continue;
        }
        let comments_by_post = load_partition_comments(&staging, bucket)?;
        let mut reader = BufReader::new(File::open(&joined_path)?);
        while let Some(joined) = read_framed_json::<JoinedQuestion, _>(&mut reader)? {
            let doc = build_qa_document(
                &joined.question,
                &joined.answers,
                joined.total_answer_count,
                &comments_by_post,
                &language,
                &default_taxonomy,
                allow_data_images,
            );
            writer.add_document(doc);
        }
        let _ = fs::remove_file(&joined_path);
    }

    let meta = writer.finish()?;
    drop(staging);
    Ok(BuildStats {
        meta,
        blobs_stored: 0,
        blobs_dropped: 0,
        skipped_files: skipped_rows,
    })
}

fn resolve_dump_paths(input_path: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    if input_path.is_dir() {
        let posts_path =
            find_xml_file(input_path, &["Posts.xml", "posts.xml"]).ok_or_else(|| {
                PergamonError::InvalidPack(format!(
                    "Stack Exchange directory '{}' does not contain Posts.xml",
                    input_path.display()
                ))
            })?;
        let comments_path = find_xml_file(input_path, &["Comments.xml", "comments.xml"]);
        Ok((posts_path, comments_path))
    } else if input_path.is_file() {
        let comments_path = input_path
            .parent()
            .and_then(|dir| find_xml_file(dir, &["Comments.xml", "comments.xml"]));
        Ok((input_path.to_path_buf(), comments_path))
    } else {
        // Trigger a standard IO error for nonexistent paths.
        File::open(input_path)?;
        Err(PergamonError::InvalidPack(format!(
            "unsupported Stack Exchange input path '{}'",
            input_path.display()
        )))
    }
}

fn find_xml_file(dir: &Path, candidates: &[&str]) -> Option<PathBuf> {
    candidates
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

// ---------------------------------------------------------------------------
// Streaming XML parsing & on-disk partitioned staging
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct Question {
    id: i64,
    slug: String,
    title: String,
    body: String,
    tags: Vec<String>,
    score: i64,
    accepted_answer_id: Option<i64>,
    author: Option<String>,
    published_year: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    id: i64,
    body: String,
    score: i64,
}

#[derive(Serialize, Deserialize)]
struct JoinedQuestion {
    question: Question,
    total_answer_count: usize,
    answers: Vec<Answer>,
}

struct Comment {
    id: i64,
    score: i64,
    text: String,
}

struct AnswerRef {
    id: i64,
    score: i64,
    body_offset: u64,
    body_len: u32,
}

struct QuestionSlot {
    payload_offset: u64,
    payload_len: u32,
    accepted_answer_id: Option<i64>,
    total_answer_count: usize,
    top_answers: Vec<AnswerRef>,
}

fn open_partition_writer<'a>(
    writers: &'a mut [Option<BufWriter<File>>],
    staging: &StagingDirGuard,
    prefix: &str,
    bucket: usize,
) -> Result<&'a mut BufWriter<File>> {
    if writers[bucket].is_none() {
        let path = staging.file_path(&format!("{prefix}_{bucket}.bin"));
        writers[bucket] = Some(BufWriter::new(File::create(path)?));
    }
    Ok(writers[bucket].as_mut().expect("just initialized"))
}

fn write_framed_json<T: Serialize, W: Write>(writer: &mut W, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| PergamonError::InvalidPack(format!("staging serialize error: {err}")))?;
    let len = u32::try_from(bytes.len())
        .map_err(|_| PergamonError::InvalidPack("staged record exceeds 4 GiB".into()))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&bytes)?;
    Ok(())
}

fn read_framed_json<T: for<'de> Deserialize<'de>, R: Read>(reader: &mut R) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let item = serde_json::from_slice(&payload)
        .map_err(|err| PergamonError::InvalidPack(format!("staging deserialize error: {err}")))?;
    Ok(Some(item))
}

fn stage_posts_xml(
    posts_path: &Path,
    staging: &StagingDirGuard,
    max_documents: Option<usize>,
) -> Result<usize> {
    let mut xml = Reader::from_reader(BufReader::new(File::open(posts_path)?));
    let mut buf = Vec::new();
    let mut q_writers: Vec<Option<BufWriter<File>>> = (0..NUM_PARTITIONS).map(|_| None).collect();
    let mut a_writers: Vec<Option<BufWriter<File>>> = (0..NUM_PARTITIONS).map(|_| None).collect();
    let mut seen_slugs: HashSet<String> = HashSet::new();
    let mut questions_staged = 0usize;
    let mut skipped_rows = 0usize;
    let limit_is_zero = max_documents == Some(0);

    loop {
        match xml.read_event_into(&mut buf).map_err(xml_error)? {
            Event::Empty(ref start) | Event::Start(ref start)
                if start.name().as_ref() == b"row" =>
            {
                match parse_post_row(start)? {
                    ParsedRow::Question(mut q) => {
                        if max_documents.is_none_or(|limit| questions_staged < limit) {
                            let base_slug = if q.title.chars().any(|c| c.is_ascii_alphanumeric()) {
                                let s = slugify(&q.title);
                                if s.is_empty() {
                                    format!("question-{}", q.id)
                                } else {
                                    s
                                }
                            } else {
                                format!("question-{}", q.id)
                            };
                            q.slug = unique_slug(&base_slug, &mut seen_slugs);

                            let bucket = partition_for(q.id);
                            let writer =
                                open_partition_writer(&mut q_writers, staging, "q", bucket)?;
                            let payload = serde_json::to_vec(&q).map_err(|err| {
                                PergamonError::InvalidPack(format!(
                                    "staging question encode: {err}"
                                ))
                            })?;
                            let payload_len = u32::try_from(payload.len()).map_err(|_| {
                                PergamonError::InvalidPack("staged question exceeds 4 GiB".into())
                            })?;
                            // Header: [q_id: i64][has_accepted: u8][accepted_id: i64][payload_len: u32]
                            writer.write_all(&q.id.to_le_bytes())?;
                            match q.accepted_answer_id {
                                Some(aid) => {
                                    writer.write_all(&[1u8])?;
                                    writer.write_all(&aid.to_le_bytes())?;
                                }
                                None => {
                                    writer.write_all(&[0u8])?;
                                    writer.write_all(&0i64.to_le_bytes())?;
                                }
                            }
                            writer.write_all(&payload_len.to_le_bytes())?;
                            writer.write_all(&payload)?;
                            questions_staged += 1;
                        }
                    }
                    ParsedRow::Answer { parent_id, answer } => {
                        if !limit_is_zero {
                            let bucket = partition_for(parent_id);
                            let writer =
                                open_partition_writer(&mut a_writers, staging, "a", bucket)?;
                            let body_bytes = answer.body.as_bytes();
                            let body_len = u32::try_from(body_bytes.len()).map_err(|_| {
                                PergamonError::InvalidPack("staged answer exceeds 4 GiB".into())
                            })?;
                            // Header: [parent_id: i64][answer_id: i64][score: i64][body_len: u32]
                            writer.write_all(&parent_id.to_le_bytes())?;
                            writer.write_all(&answer.id.to_le_bytes())?;
                            writer.write_all(&answer.score.to_le_bytes())?;
                            writer.write_all(&body_len.to_le_bytes())?;
                            writer.write_all(body_bytes)?;
                        }
                    }
                    ParsedRow::Skipped => skipped_rows += 1,
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    for mut w in q_writers.into_iter().flatten() {
        w.flush()?;
    }
    for mut w in a_writers.into_iter().flatten() {
        w.flush()?;
    }

    Ok(skipped_rows)
}

fn join_partition_answers(
    staging: &StagingDirGuard,
    bucket: usize,
    mut relevant_post_to_bucket: Option<&mut HashMap<i64, u8>>,
) -> Result<()> {
    let q_path = staging.file_path(&format!("q_{bucket}.bin"));
    let a_path = staging.file_path(&format!("a_{bucket}.bin"));

    if !q_path.is_file() {
        let _ = fs::remove_file(&a_path);
        return Ok(());
    }

    // 1. Index kept question headers in this partition (bodies stay on disk).
    let mut q_index: HashMap<i64, QuestionSlot> = HashMap::new();
    let mut q_order: Vec<i64> = Vec::new();
    {
        let mut q_reader = BufReader::new(File::open(&q_path)?);
        let mut hdr = [0u8; 21];
        loop {
            match q_reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err.into()),
            }
            let q_id = i64::from_le_bytes(hdr[0..8].try_into().expect("8 bytes"));
            let has_accepted = hdr[8] != 0;
            let accepted_id =
                has_accepted.then(|| i64::from_le_bytes(hdr[9..17].try_into().expect("8 bytes")));
            let payload_len = u32::from_le_bytes(hdr[17..21].try_into().expect("4 bytes"));
            let payload_offset = q_reader.stream_position()?;
            q_reader.seek(SeekFrom::Current(i64::from(payload_len)))?;

            q_order.push(q_id);
            q_index.insert(
                q_id,
                QuestionSlot {
                    payload_offset,
                    payload_len,
                    accepted_answer_id: accepted_id,
                    total_answer_count: 0,
                    top_answers: Vec::new(),
                },
            );
        }
    }

    // 2. Stream answer headers in this partition; skip orphan answer bodies without allocating.
    if a_path.is_file() {
        let mut a_reader = BufReader::new(File::open(&a_path)?);
        let mut hdr = [0u8; 28];
        loop {
            match a_reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err.into()),
            }
            let parent_id = i64::from_le_bytes(hdr[0..8].try_into().expect("8 bytes"));
            let answer_id = i64::from_le_bytes(hdr[8..16].try_into().expect("8 bytes"));
            let score = i64::from_le_bytes(hdr[16..24].try_into().expect("8 bytes"));
            let body_len = u32::from_le_bytes(hdr[24..28].try_into().expect("4 bytes"));
            let body_offset = a_reader.stream_position()?;
            a_reader.seek(SeekFrom::Current(i64::from(body_len)))?;

            if let Some(slot) = q_index.get_mut(&parent_id) {
                slot.total_answer_count += 1;
                insert_bounded_answer_ref(
                    &mut slot.top_answers,
                    AnswerRef {
                        id: answer_id,
                        score,
                        body_offset,
                        body_len,
                    },
                    slot.accepted_answer_id,
                );
            }
        }
    }

    // 3. Materialize joined questions sequentially onto disk, one question at a time.
    let joined_path = staging.file_path(&format!("joined_{bucket}.bin"));
    let mut joined_writer = BufWriter::new(File::create(&joined_path)?);
    let mut q_file = File::open(&q_path)?;
    let mut a_file = a_path.is_file().then(|| File::open(&a_path)).transpose()?;
    let bucket_u8 = bucket as u8;

    for q_id in q_order {
        let Some(slot) = q_index.remove(&q_id) else {
            continue;
        };
        q_file.seek(SeekFrom::Start(slot.payload_offset))?;
        let mut q_buf = vec![0u8; slot.payload_len as usize];
        q_file.read_exact(&mut q_buf)?;
        let question: Question = serde_json::from_slice(&q_buf)
            .map_err(|err| PergamonError::InvalidPack(format!("staging question decode: {err}")))?;

        let mut answers = Vec::with_capacity(slot.top_answers.len());
        if let Some(ref mut af) = a_file {
            for aref in &slot.top_answers {
                af.seek(SeekFrom::Start(aref.body_offset))?;
                let mut a_buf = vec![0u8; aref.body_len as usize];
                af.read_exact(&mut a_buf)?;
                let body = String::from_utf8(a_buf)
                    .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
                answers.push(Answer {
                    id: aref.id,
                    body,
                    score: aref.score,
                });
            }
        }

        if let Some(ref mut map) = relevant_post_to_bucket {
            map.insert(question.id, bucket_u8);
            for answer in &answers {
                map.insert(answer.id, bucket_u8);
            }
        }

        write_framed_json(
            &mut joined_writer,
            &JoinedQuestion {
                question,
                total_answer_count: slot.total_answer_count,
                answers,
            },
        )?;
    }
    joined_writer.flush()?;

    drop(q_file);
    drop(a_file);
    let _ = fs::remove_file(&q_path);
    let _ = fs::remove_file(&a_path);
    Ok(())
}

fn insert_bounded_answer_ref(
    list: &mut Vec<AnswerRef>,
    candidate: AnswerRef,
    accepted_answer_id: Option<i64>,
) {
    let candidate_accepted = accepted_answer_id == Some(candidate.id);
    if list.len() >= MAX_ANSWERS_PER_QUESTION
        && !candidate_accepted
        && let Some(worst) = list.last()
    {
        let worst_accepted = accepted_answer_id == Some(worst.id);
        if worst_accepted
            || candidate.score < worst.score
            || (candidate.score == worst.score && candidate.id >= worst.id)
        {
            return;
        }
    }
    list.push(candidate);
    list.sort_by(|a, b| {
        let a_accepted = accepted_answer_id == Some(a.id);
        let b_accepted = accepted_answer_id == Some(b.id);
        b_accepted
            .cmp(&a_accepted)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.id.cmp(&b.id))
    });
    list.truncate(MAX_ANSWERS_PER_QUESTION);
}

fn stage_comments_xml(
    comments_path: &Path,
    staging: &StagingDirGuard,
    relevant_post_to_bucket: &HashMap<i64, u8>,
) -> Result<()> {
    let mut xml = Reader::from_reader(BufReader::new(File::open(comments_path)?));
    let mut buf = Vec::new();
    let mut c_writers: Vec<Option<BufWriter<File>>> = (0..NUM_PARTITIONS).map(|_| None).collect();

    loop {
        match xml.read_event_into(&mut buf).map_err(xml_error)? {
            Event::Empty(ref start) | Event::Start(ref start)
                if start.name().as_ref() == b"row" =>
            {
                let mut comment_id: i64 = 0;
                let mut post_id: Option<i64> = None;
                let mut score: i64 = 0;
                let mut text = String::new();

                for attr in start.attributes() {
                    let attr = attr.map_err(xml_error)?;
                    let value = attr.unescape_value().map_err(xml_error)?;
                    match attr.key.as_ref() {
                        b"Id" => comment_id = value.trim().parse().unwrap_or(0),
                        b"PostId" => post_id = value.trim().parse().ok(),
                        b"Score" => score = value.trim().parse().unwrap_or(0),
                        b"Text" => text = value.into_owned(),
                        _ => {}
                    }
                }

                let trimmed_text = text.trim();
                if let Some(pid) = post_id
                    && !trimmed_text.is_empty()
                    && let Some(&q_bucket) = relevant_post_to_bucket.get(&pid)
                {
                    let writer =
                        open_partition_writer(&mut c_writers, staging, "c", usize::from(q_bucket))?;
                    let text_bytes = trimmed_text.as_bytes();
                    let text_len = u32::try_from(text_bytes.len()).map_err(|_| {
                        PergamonError::InvalidPack("staged comment exceeds 4 GiB".into())
                    })?;
                    writer.write_all(&pid.to_le_bytes())?;
                    writer.write_all(&comment_id.to_le_bytes())?;
                    writer.write_all(&score.to_le_bytes())?;
                    writer.write_all(&text_len.to_le_bytes())?;
                    writer.write_all(text_bytes)?;
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    for mut w in c_writers.into_iter().flatten() {
        w.flush()?;
    }
    Ok(())
}

fn load_partition_comments(
    staging: &StagingDirGuard,
    bucket: usize,
) -> Result<HashMap<i64, Vec<Comment>>> {
    let c_path = staging.file_path(&format!("c_{bucket}.bin"));
    if !c_path.is_file() {
        return Ok(HashMap::new());
    }

    let mut comments_by_post: HashMap<i64, Vec<Comment>> = HashMap::new();
    {
        let mut reader = BufReader::new(File::open(&c_path)?);
        let mut hdr = [0u8; 28];
        loop {
            match reader.read_exact(&mut hdr) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err.into()),
            }
            let post_id = i64::from_le_bytes(hdr[0..8].try_into().expect("8 bytes"));
            let comment_id = i64::from_le_bytes(hdr[8..16].try_into().expect("8 bytes"));
            let score = i64::from_le_bytes(hdr[16..24].try_into().expect("8 bytes"));
            let text_len = u32::from_le_bytes(hdr[24..28].try_into().expect("4 bytes"));

            let mut text_buf = vec![0u8; text_len as usize];
            reader.read_exact(&mut text_buf)?;
            let text = String::from_utf8(text_buf)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());

            let entry = comments_by_post.entry(post_id).or_default();
            insert_bounded_comment(
                entry,
                Comment {
                    id: comment_id,
                    score,
                    text,
                },
            );
        }
    }
    let _ = fs::remove_file(&c_path);
    Ok(comments_by_post)
}

enum ParsedRow {
    Question(Question),
    Answer { parent_id: i64, answer: Answer },
    Skipped,
}

fn parse_post_row(start: &BytesStart<'_>) -> Result<ParsedRow> {
    let mut post_type_id: Option<u8> = None;
    let mut id: Option<i64> = None;
    let mut parent_id: Option<i64> = None;
    let mut accepted_answer_id: Option<i64> = None;
    let mut score: i64 = 0;
    let mut title = String::new();
    let mut body = String::new();
    let mut raw_tags = String::new();
    let mut owner_display_name: Option<String> = None;
    let mut owner_user_id: Option<String> = None;
    let mut creation_date: Option<String> = None;

    for attr in start.attributes() {
        let attr = attr.map_err(xml_error)?;
        let value = attr.unescape_value().map_err(xml_error)?;
        match attr.key.as_ref() {
            b"PostTypeId" => post_type_id = value.trim().parse().ok(),
            b"Id" => id = value.trim().parse().ok(),
            b"ParentId" => parent_id = value.trim().parse().ok(),
            b"AcceptedAnswerId" => accepted_answer_id = value.trim().parse().ok(),
            b"Score" => score = value.trim().parse().unwrap_or(0),
            b"Title" => title = value.into_owned(),
            b"Body" => body = value.into_owned(),
            b"Tags" => raw_tags = value.into_owned(),
            b"OwnerDisplayName" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    owner_display_name = Some(trimmed.to_string());
                }
            }
            b"OwnerUserId" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    owner_user_id = Some(trimmed.to_string());
                }
            }
            b"CreationDate" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    creation_date = Some(trimmed.to_string());
                }
            }
            _ => {}
        }
    }

    match post_type_id {
        Some(1) => {
            let Some(id) = id else {
                return Ok(ParsedRow::Skipped);
            };
            let title = title.trim().to_string();
            if title.is_empty() {
                return Ok(ParsedRow::Skipped);
            }
            let author =
                owner_display_name.or_else(|| owner_user_id.map(|uid| format!("user-{uid}")));
            let published_year = creation_date.as_deref().and_then(parse_year);
            let tags = parse_tags(&raw_tags);
            Ok(ParsedRow::Question(Question {
                id,
                slug: String::new(),
                title,
                body,
                tags,
                score,
                accepted_answer_id,
                author,
                published_year,
            }))
        }
        Some(2) => {
            let (Some(id), Some(parent_id)) = (id, parent_id) else {
                return Ok(ParsedRow::Skipped);
            };
            Ok(ParsedRow::Answer {
                parent_id,
                answer: Answer { id, body, score },
            })
        }
        _ => Ok(ParsedRow::Skipped),
    }
}

fn insert_bounded_comment(list: &mut Vec<Comment>, candidate: Comment) {
    if list.len() >= MAX_COMMENTS_PER_POST
        && let Some(worst) = list.last()
        && (candidate.score < worst.score
            || (candidate.score == worst.score && candidate.id >= worst.id))
    {
        return;
    }
    list.push(candidate);
    list.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    list.truncate(MAX_COMMENTS_PER_POST);
}

/// Parses Stack Exchange tag strings in `<tag1><tag2>`, `|tag1|tag2|`, or mixed
/// merged-dump `<site>|tag1|tag2|` formats.
fn parse_tags(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut tags = Vec::new();
    let iter: Vec<&str> = if trimmed.contains('<') || trimmed.contains('>') || trimmed.contains('|') {
        trimmed
            .split(['<', '>', '|'])
            .map(str::trim)
            .collect()
    } else {
        trimmed
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(str::trim)
            .collect()
    };

    for tag in iter {
        if !tag.is_empty() {
            let owned = tag.to_string();
            if !tags.contains(&owned) {
                tags.push(owned);
            }
        }
    }
    tags
}

fn parse_year(creation_date: &str) -> Option<i64> {
    let prefix = creation_date.get(..4)?;
    if prefix.bytes().all(|b| b.is_ascii_digit()) {
        prefix.parse().ok()
    } else {
        None
    }
}

fn xml_error(err: impl std::fmt::Display) -> PergamonError {
    PergamonError::InvalidPack(format!("malformed Stack Exchange XML dump: {err}"))
}

// ---------------------------------------------------------------------------
// Document rendering & taxonomy mapping
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct QaMetadata<'a> {
    post_id: i64,
    score: i64,
    answer_count: usize,
    accepted_answer_id: Option<i64>,
    tags: &'a [String],
}

fn build_qa_document(
    question: &Question,
    answers: &[Answer],
    total_answer_count: usize,
    comments_by_post: &HashMap<i64, Vec<Comment>>,
    language: &str,
    default_taxonomy: &[String],
    allow_data_images: bool,
) -> DocumentInput {
    let distilled_q = distill_html_with_data_images(&question.body, allow_data_images);
    let mut html = String::with_capacity(distilled_q.html.len() + 256);
    let mut plain_parts: Vec<String> = Vec::new();

    if !distilled_q.plain_text.is_empty() {
        plain_parts.push(distilled_q.plain_text.clone());
    }

    html.push_str(&format!(
        "<section class=\"qa-question\" data-score=\"{}\">",
        question.score
    ));
    html.push_str(&distilled_q.html);
    if let Some(q_comments) = comments_by_post.get(&question.id) {
        render_comments(&mut html, &mut plain_parts, q_comments);
    }
    html.push_str("</section>");

    for answer in answers {
        let is_accepted = question.accepted_answer_id == Some(answer.id);
        let distilled_a = distill_html_with_data_images(&answer.body, allow_data_images);
        if !distilled_a.plain_text.is_empty() {
            plain_parts.push(distilled_a.plain_text);
        }

        if is_accepted {
            html.push_str(&format!(
                "\n<section class=\"qa-answer is-accepted\" data-score=\"{score}\"><h2>Accepted Answer (Score: {score})</h2>",
                score = answer.score
            ));
        } else {
            html.push_str(&format!(
                "\n<section class=\"qa-answer\" data-score=\"{score}\"><h2>Answer (Score: {score})</h2>",
                score = answer.score
            ));
        }
        html.push_str(&distilled_a.html);
        if let Some(a_comments) = comments_by_post.get(&answer.id) {
            render_comments(&mut html, &mut plain_parts, a_comments);
        }
        html.push_str("</section>");
    }

    let plain_text = plain_parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let word_count = plain_text.split_whitespace().count() as u64;

    let (html, toc) = inject_heading_ids_and_extract_toc(&html);
    let toc_json = if toc.is_empty() {
        None
    } else {
        serde_json::to_string(&toc).ok()
    };

    let summary = summarize_plain_text(&distilled_q.plain_text, 240)
        .or_else(|| summarize_plain_text(&plain_text, 240));

    let taxonomy = infer_qa_taxonomy(
        &question.title,
        &question.tags,
        &plain_text,
        default_taxonomy,
    );

    let metadata_json = serde_json::to_string(&QaMetadata {
        post_id: question.id,
        score: question.score,
        answer_count: total_answer_count,
        accepted_answer_id: question.accepted_answer_id,
        tags: &question.tags,
    })
    .ok();

    DocumentInput {
        slug: question.slug.clone(),
        parent_slug: None,
        doc_type: DocType::Qa,
        title: question.title.clone(),
        subtitle: None,
        author: question.author.clone(),
        published_year: question.published_year,
        language: language.to_string(),
        summary,
        content_format: ContentFormat::Html,
        body: html.into_bytes(),
        plain_text,
        toc_json,
        metadata_json,
        word_count,
        taxonomy,
    }
}

fn render_comments(html: &mut String, plain_parts: &mut Vec<String>, comments: &[Comment]) {
    if comments.is_empty() {
        return;
    }
    html.push_str("<ul class=\"qa-comments\">");
    for comment in comments {
        html.push_str(&format!(
            "<li data-score=\"{}\">{}</li>",
            comment.score,
            escape_html(&comment.text)
        ));
        plain_parts.push(comment.text.clone());
    }
    html.push_str("</ul>");
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn infer_qa_taxonomy(
    title: &str,
    tags: &[String],
    plain_text: &str,
    default_taxonomy: &[String],
) -> Vec<String> {
    let mut taxonomy = Vec::new();
    let mut push_unique = |taxon: &str| {
        if !taxonomy.iter().any(|existing| existing == taxon) {
            taxonomy.push(taxon.to_string());
        }
    };

    let mut allowed_pillars: Vec<&str> = Vec::new();
    for taxon in default_taxonomy {
        let pillar = taxon.split('/').next().unwrap_or(taxon).trim();
        if !pillar.is_empty() && !allowed_pillars.contains(&pillar) {
            allowed_pillars.push(pillar);
        }
    }

    let is_allowed = |taxon: &str| -> bool {
        if allowed_pillars.is_empty() {
            return true;
        }
        let pillar = taxon.split('/').next().unwrap_or(taxon);
        allowed_pillars.contains(&pillar)
    };

    // Always include top-level pillar(s) from default_taxonomy.
    for pillar in &allowed_pillars {
        push_unique(pillar);
    }

    let mut matched_subtopic = false;
    for tag in tags {
        let lower = tag.to_ascii_lowercase();
        for mapped in tag_heuristic_taxa(&lower) {
            if !is_allowed(mapped) {
                continue;
            }
            push_unique(mapped);
            if let Some((pillar, _)) = mapped.split_once('/') {
                push_unique(pillar);
                matched_subtopic = true;
            }
        }
    }

    // Classify from title + tags only (not full answer body text, which causes noisy
    // cross-pillar spillover from common words like "pipe", "root", "virus", "battery").
    let hints: Vec<&str> = tags.iter().map(String::as_str).collect();
    for taxon in classify_taxonomy(title, &hints, "") {
        if !is_allowed(&taxon) {
            continue;
        }
        if taxon.contains('/') {
            matched_subtopic = true;
        }
        push_unique(&taxon);
    }

    // Fall back to default_taxonomy subtopics (or body classification when unconstrained)
    // only if no specific subtopic matched from tags/title.
    if !matched_subtopic {
        if !default_taxonomy.is_empty() {
            for taxon in default_taxonomy {
                push_unique(taxon);
            }
        } else {
            for taxon in classify_taxonomy(title, &hints, plain_text) {
                push_unique(&taxon);
            }
        }
    }

    taxonomy
}

fn tag_heuristic_taxa(tag: &str) -> &'static [&'static str] {
    match tag {
        // Energy & Electronics
        "electronics" | "arduino" | "circuit" | "circuits" | "pcb" | "microcontroller"
        | "voltage" | "resistor" | "capacitor" | "transistor" | "mosfet" | "power-supply"
        | "schematic" | "soldering" | "op-amp" | "led" | "esp32" | "stm32" | "raspberry-pi" => {
            &["energy/electronics"]
        }
        "solar" | "solar-panels" | "photovoltaic" | "wind-power" => &["energy/solar-wind"],
        "battery" | "batteries" | "lithium-ion" | "lifepo4" | "charging" => &["energy/batteries"],
        "radio" | "amateur-radio" | "ham-radio" | "antenna" | "rf" | "sdr" => &["energy/radio"],

        // Agriculture
        "gardening" | "horticulture" | "soil" | "compost" | "composting" | "fertilizer"
        | "mulch" => &["agriculture/soil"],
        "agriculture"
        | "farming"
        | "crops"
        | "seeds"
        | "planting"
        | "pruning"
        | "orchard"
        | "vegetable-gardening" => &["agriculture/crops"],
        "water-purification" | "water-filtration" | "rainwater" | "irrigation" | "well" => {
            &["agriculture/water"]
        }
        "food-preservation" | "canning" | "fermentation" | "sourdough" | "pickling" => {
            &["agriculture/preservation"]
        }
        "beekeeping" | "livestock" | "chickens" | "poultry" | "aquaculture" => {
            &["agriculture/livestock"]
        }
        "foraging" | "mushrooms" | "wild-edibles" => &["agriculture/foraging"],

        // Computing
        "rust" | "c" | "c++" | "cpp" | "python" | "java" | "javascript" | "typescript" | "go"
        | "golang" | "zig" | "haskell" | "compiler" | "compilers" | "algorithms"
        | "data-structures" | "programming" => &["computing/compilers"],
        "linux" | "unix" | "bash" | "shell" | "kernel" | "posix" | "systemd" | "ubuntu"
        | "debian" | "arch-linux" | "git" | "docker" | "vim" => &["computing/systems"],
        "networking" | "tcp" | "udp" | "http" | "https" | "dns" | "tls" | "ssl" | "ssh"
        | "routing" | "sockets" => &["computing/networking"],
        "cpu" | "arm" | "riscv" | "fpga" | "assembly" | "embedded" | "uart" | "spi" | "i2c" => {
            &["computing/hardware"]
        }

        // Medicine
        "first-aid" | "trauma" | "wound-care" | "cpr" | "emergency-medicine" | "burns"
        | "bleeding" => &["medicine/first-aid"],
        "medical" | "medicine" | "health" | "pharmacology" | "antibiotics" | "clinical"
        | "anatomy" | "physiology" => &["medicine/pharmacology"],
        "infectious-disease" | "virology" | "bacteriology" | "immunology" | "vaccines" => {
            &["medicine/infectious-disease"]
        }
        "sanitation" | "hygiene" | "sterilization" => &["medicine/sanitation"],

        // Science
        "math" | "mathematics" | "calculus" | "linear-algebra" | "algebra" | "geometry"
        | "probability" | "statistics" | "number-theory" | "real-analysis" => {
            &["science/mathematics"]
        }
        "physics"
        | "quantum-mechanics"
        | "classical-mechanics"
        | "thermodynamics"
        | "electromagnetism"
        | "optics"
        | "relativity" => &["science/physics"],
        "chemistry"
        | "organic-chemistry"
        | "inorganic-chemistry"
        | "biochemistry"
        | "stoichiometry"
        | "physical-chemistry" => &["science/chemistry"],
        "biology" | "genetics" | "molecular-biology" | "ecology" | "evolution" | "microbiology"
        | "botany" => &["science/biology"],
        "geology" | "meteorology" | "earth-science" | "climate" | "weather" => &["science/earth"],
        "astronomy" | "astrophysics" | "cosmology" | "orbital-mechanics" => &["science/astronomy"],

        // Shelter & Craft
        "woodworking" | "carpentry" | "joinery" | "framing" | "roofing" => &["shelter/carpentry"],
        "masonry" | "concrete" | "brick" | "mortar" | "foundation" => &["shelter/masonry"],
        "plumbing" | "hvac" | "heating" | "insulation" => &["shelter/plumbing"],
        "blacksmithing" | "metallurgy" | "welding" | "metalworking" | "forging" => {
            &["shelter/metallurgy"]
        }
        "sewing" | "textiles" | "leatherworking" | "weaving" => &["shelter/textiles"],

        // Engineering
        "machining" | "lathe" | "milling" | "cnc" | "hand-tools" => &["engineering/tools"],
        "engines" | "diesel" | "automotive" | "internal-combustion" => &["engineering/engines"],
        "hydraulics" | "pumps" | "pneumatics" | "fluid-dynamics" => &["engineering/hydraulics"],
        "structural-engineering" | "civil-engineering" | "bridges" | "rigging" => {
            &["engineering/structures"]
        }

        // Culture
        "history" | "world-history" | "archaeology" => &["culture/history"],
        "law" | "legal" | "copyright" | "licensing" => &["culture/law"],
        "philosophy" | "ethics" | "logic" => &["culture/philosophy"],
        "linguistics" | "grammar" | "etymology" => &["culture/languages"],
        "music" | "music-theory" => &["culture/music"],
        "literature" | "poetry" | "writing" => &["culture/literature"],

        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use pergamon_core::pack::reader::PackReader;
    use pergamon_core::pack::types::MediaTier;
    use pergamon_core::pack::verify::verify_pack;
    use serde_json::Value;

    use super::*;

    struct RemoveDirOnDrop(PathBuf);

    impl Drop for RemoveDirOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("pergamon-se-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    fn meta_input() -> PackMetaInput {
        PackMetaInput {
            pack_id: "se-field-qa".to_string(),
            title: "Stack Exchange Field Q&A".to_string(),
            description: "Synthetic Q&A fixture".to_string(),
            source_url: "https://stackexchange.com".to_string(),
            license: "CC-BY-SA-4.0".to_string(),
            language: "en".to_string(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_string(),
        }
    }

    const POSTS_FIXTURE: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<posts>
  <row Id="100" PostTypeId="1" AcceptedAnswerId="102" CreationDate="2023-05-14T10:00:00.000" Score="42"
       Title="How to debounce a tactile switch on Arduino?"
       Tags="&lt;arduino&gt;&lt;electronics&gt;&lt;circuit&gt;"
       OwnerDisplayName="Ada"
       Body="&lt;p&gt;My tactile switch triggers multiple interrupts.&lt;/p&gt;&lt;script&gt;evil()&lt;/script&gt;&lt;pre&gt;&lt;code class=&quot;cpp&quot;&gt;void loop() {
    int state = digitalRead(PIN);
}&lt;/code&gt;&lt;/pre&gt;" />
  <row Id="101" PostTypeId="2" ParentId="100" CreationDate="2023-05-14T11:00:00.000" Score="99"
       OwnerUserId="77"
       Body="&lt;p&gt;You can also use a hardware Schmitt trigger such as a 74HC14 hex inverter.&lt;/p&gt;" />
  <row Id="102" PostTypeId="2" ParentId="100" CreationDate="2023-05-14T12:00:00.000" Score="55"
       OwnerDisplayName="Bob"
       Body="&lt;p&gt;Add an RC low-pass filter or track millis() in software:&lt;/p&gt;&lt;pre&gt;&lt;code&gt;if (now - last &gt; 50) {
    handle_press();
}&lt;/code&gt;&lt;/pre&gt;" />
  <row Id="200" PostTypeId="1" CreationDate="2024-02-01T08:30:00.000" Score="18"
       Title="Improving clay soil drainage for raised beds"
       Tags="|gardening|soil|"
       OwnerUserId="9001"
       Body="&lt;p&gt;Our garden plot has heavy clay soil that pools rainwater.&lt;/p&gt;" />
  <row Id="201" PostTypeId="2" ParentId="200" CreationDate="2024-02-01T09:15:00.000" Score="25"
       OwnerDisplayName="Clara"
       Body="&lt;p&gt;Top-dress with aged compost and coarse leaf mold to build humic aggregates.&lt;/p&gt;" />
  <row Id="300" PostTypeId="4" CreationDate="2024-01-01T00:00:00.000" Score="0"
       Body="&lt;p&gt;Tag wiki excerpt that should be skipped.&lt;/p&gt;" />
</posts>
"##;

    const COMMENTS_FIXTURE: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<comments>
  <row Id="1" PostId="100" Score="3" Text="What pull-up resistor value are you using?" />
  <row Id="2" PostId="100" Score="12" Text="Check bounce duration on an oscilloscope first." />
  <row Id="3" PostId="100" Score="1" Text="Low-score comment 1" />
  <row Id="4" PostId="100" Score="2" Text="Low-score comment 2" />
  <row Id="5" PostId="100" Score="4" Text="Medium comment 4" />
  <row Id="6" PostId="100" Score="8" Text="High comment 8 &amp; &lt;safe&gt;" />
  <row Id="7" PostId="100" Score="6" Text="Good comment 6" />
  <row Id="8" PostId="102" Score="15" Text="A 100nF ceramic capacitor across the switch works reliably." />
</comments>
"##;

    #[test]
    fn parse_tags_supports_angle_and_pipe_formats() {
        assert_eq!(
            parse_tags("<arduino><electronics><circuit>"),
            vec!["arduino", "electronics", "circuit"]
        );
        assert_eq!(parse_tags("|rust|linux|c++|"), vec!["rust", "linux", "c++"]);
        assert_eq!(
            parse_tags("<serverfault>|networking|subnet|ipv4|"),
            vec!["serverfault", "networking", "subnet", "ipv4"]
        );
        assert!(parse_tags("   ").is_empty());
    }

    #[test]
    fn builds_verifiable_pack_from_directory_with_comments_and_sorting() {
        let dir = RemoveDirOnDrop(temp_dir("dir-input"));
        std::fs::write(dir.0.join("Posts.xml"), POSTS_FIXTURE).expect("write Posts.xml");
        std::fs::write(dir.0.join("Comments.xml"), COMMENTS_FIXTURE).expect("write Comments.xml");
        let pack_path = dir.0.join("out.perg");

        let stats =
            build_stackexchange_pack(&dir.0, &pack_path, meta_input(), BuildOptions::default())
                .expect("build stackexchange pack");
        assert_eq!(stats.meta.document_count, 2);
        assert_eq!(stats.skipped_files, 1);

        let report = verify_pack(&pack_path).expect("verify pack");
        assert!(report.is_ok(), "{:?}", report.errors);

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open pack");
        let q1 = reader
            .get_document_by_slug("how-to-debounce-a-tactile-switch-on-arduino")
            .expect("question 100");
        assert_eq!(q1.doc_type, DocType::Qa);
        assert_eq!(q1.author.as_deref(), Some("Ada"));
        assert_eq!(q1.published_year, Some(2023));

        let body = String::from_utf8(reader.read_document_body(&q1).expect("read body"))
            .expect("utf8 body");
        assert!(
            body.contains("<section class=\"qa-question\" data-score=\"42\">"),
            "{body}"
        );
        assert!(!body.contains("<script>"), "{body}");
        assert!(
            body.contains(
                "<pre><code>void loop() {\n    int state = digitalRead(PIN);\n}</code></pre>"
            ),
            "{body}"
        );
        assert!(
            body.contains(
                "<pre><code>if (now - last &gt; 50) {\n    handle_press();\n}</code></pre>"
            ) || body
                .contains("<pre><code>if (now - last > 50) {\n    handle_press();\n}</code></pre>"),
            "{body}"
        );

        // Accepted answer (score 55) must appear before higher-voted non-accepted answer (score 99).
        let accepted_pos = body
            .find("<section class=\"qa-answer is-accepted\" data-score=\"55\"><h2 id=\"accepted-answer-score-55\">Accepted Answer (Score: 55)</h2>")
            .expect("accepted answer section");
        let other_pos = body
            .find("<section class=\"qa-answer\" data-score=\"99\"><h2 id=\"answer-score-99\">Answer (Score: 99)</h2>")
            .expect("non-accepted answer section");
        assert!(
            accepted_pos < other_pos,
            "accepted answer should render before higher-voted non-accepted answer"
        );

        // Comments: top 5 kept for post 100 (scores 12, 8, 6, 4, 3; scores 2 and 1 dropped).
        assert!(body.contains("<ul class=\"qa-comments\">"), "{body}");
        assert!(
            body.contains("Check bounce duration on an oscilloscope first."),
            "{body}"
        );
        assert!(body.contains("High comment 8 &amp; &lt;safe&gt;"), "{body}");
        assert!(!body.contains("Low-score comment 1"), "{body}");
        assert!(!body.contains("Low-score comment 2"), "{body}");
        assert!(
            body.contains("A 100nF ceramic capacitor across the switch works reliably."),
            "{body}"
        );

        // Metadata JSON
        let meta_json: Value =
            serde_json::from_str(q1.metadata_json.as_deref().expect("metadata_json present"))
                .expect("valid json");
        assert_eq!(meta_json["post_id"], 100);
        assert_eq!(meta_json["score"], 42);
        assert_eq!(meta_json["answer_count"], 2);
        assert_eq!(meta_json["accepted_answer_id"], 102);
        assert_eq!(
            meta_json["tags"],
            serde_json::json!(["arduino", "electronics", "circuit"])
        );

        // FTS5 search on answer text (Schmitt trigger / 74HC14)
        let fts_hits: Vec<String> = reader
            .search_fts("74HC14", 10)
            .expect("fts search")
            .into_iter()
            .map(|h| h.slug)
            .collect();
        assert!(
            fts_hits.contains(&"how-to-debounce-a-tactile-switch-on-arduino".to_string()),
            "{fts_hits:?}"
        );

        // Taxonomy mapping from tags
        let elec_hits: Vec<String> = reader
            .search_fts("tags:\"energy/electronics\"", 10)
            .expect("search electronics taxonomy")
            .into_iter()
            .map(|h| h.slug)
            .collect();
        assert!(
            elec_hits.contains(&"how-to-debounce-a-tactile-switch-on-arduino".to_string()),
            "{elec_hits:?}"
        );

        let agri_hits: Vec<String> = reader
            .search_fts("tags:agriculture", 10)
            .expect("search agriculture taxonomy")
            .into_iter()
            .map(|h| h.slug)
            .collect();
        assert!(
            agri_hits.contains(&"improving-clay-soil-drainage-for-raised-beds".to_string()),
            "{agri_hits:?}"
        );

        // Pipe-delimited tags and OwnerUserId fallback on question 200
        let q2 = reader
            .get_document_by_slug("improving-clay-soil-drainage-for-raised-beds")
            .expect("question 200");
        assert_eq!(q2.author.as_deref(), Some("user-9001"));
        assert_eq!(q2.published_year, Some(2024));
    }

    #[test]
    fn accepts_direct_posts_xml_path_and_respects_max_documents() {
        let dir = RemoveDirOnDrop(temp_dir("file-input"));
        let posts_path = dir.0.join("Posts.xml");
        std::fs::write(&posts_path, POSTS_FIXTURE).expect("write Posts.xml");
        let pack_path = dir.0.join("limited.perg");

        let options = BuildOptions {
            max_documents: Some(1),
            default_taxonomy: vec!["education/reference".to_string()],
            ..BuildOptions::default()
        };
        let stats = build_stackexchange_pack(&posts_path, &pack_path, meta_input(), options)
            .expect("build from direct Posts.xml");
        assert_eq!(stats.meta.document_count, 1);

        let report = verify_pack(&pack_path).expect("verify pack");
        assert!(report.is_ok(), "{:?}", report.errors);

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open pack");
        let hits: Vec<String> = reader
            .search_fts("tags:\"education/reference\"", 10)
            .expect("search default taxonomy")
            .into_iter()
            .map(|h| h.slug)
            .collect();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn caps_answers_per_question_and_handles_zero_max_documents_and_symbol_title() {
        let dir = RemoveDirOnDrop(temp_dir("cap-and-zero"));
        let mut posts = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><posts>");
        posts.push_str(
            r#"<row Id="500" PostTypeId="1" AcceptedAnswerId="511" Score="10" Title="???" Tags="&lt;rust&gt;" Body="&lt;p&gt;Symbol-only title question.&lt;/p&gt;" />"#,
        );
        // 10 non-accepted answers with scores 10..=100 plus 1 accepted answer with score 1.
        for i in 1..=10 {
            let id = 500 + i;
            let score = i * 10;
            posts.push_str(&format!(
                r#"<row Id="{id}" PostTypeId="2" ParentId="500" Score="{score}" Body="&lt;p&gt;Answer body number {id}&lt;/p&gt;" />"#
            ));
        }
        posts.push_str(
            r#"<row Id="511" PostTypeId="2" ParentId="500" Score="1" Body="&lt;p&gt;Accepted answer body 511&lt;/p&gt;" />"#,
        );
        posts.push_str("</posts>");

        let posts_path = dir.0.join("Posts.xml");
        std::fs::write(&posts_path, &posts).expect("write Posts.xml");

        // Full build: verify symbol-only slug fallback, answer cap at 8, and full answer_count == 11.
        let pack_path = dir.0.join("capped.perg");
        let stats = build_stackexchange_pack(
            &posts_path,
            &pack_path,
            meta_input(),
            BuildOptions::default(),
        )
        .expect("build capped pack");
        assert_eq!(stats.meta.document_count, 1);

        let report = verify_pack(&pack_path).expect("verify capped pack");
        assert!(report.is_ok(), "{:?}", report.errors);

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open capped pack");
        let doc = reader
            .get_document_by_slug("question-500")
            .expect("symbol-only title falls back to question-500");
        let meta_json: Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("valid json");
        assert_eq!(meta_json["answer_count"], 11);
        assert_eq!(meta_json["accepted_answer_id"], 511);

        let body =
            String::from_utf8(reader.read_document_body(&doc).expect("read body")).expect("utf8");
        assert_eq!(
            body.matches("<section class=\"qa-answer").count(),
            MAX_ANSWERS_PER_QUESTION
        );
        assert!(body.contains("Accepted answer body 511"), "{body}");
        assert!(body.contains("Answer body number 510"), "{body}");
        assert!(body.contains("Answer body number 504"), "{body}");
        // Lowest 3 non-accepted answers (501, 502, 503) must be dropped.
        assert!(!body.contains("Answer body number 503"), "{body}");
        assert!(!body.contains("Answer body number 502"), "{body}");
        assert!(!body.contains("Answer body number 501"), "{body}");

        // max_documents: Some(0) produces an empty verifiable pack.
        let empty_pack = dir.0.join("empty.perg");
        let zero_stats = build_stackexchange_pack(
            &posts_path,
            &empty_pack,
            meta_input(),
            BuildOptions {
                max_documents: Some(0),
                ..BuildOptions::default()
            },
        )
        .expect("build zero-limit pack");
        assert_eq!(zero_stats.meta.document_count, 0);
        let zero_report = verify_pack(&empty_pack).expect("verify zero-limit pack");
        assert!(zero_report.is_ok(), "{:?}", zero_report.errors);
    }

    #[test]
    fn rejects_malformed_xml_with_error() {
        let dir = RemoveDirOnDrop(temp_dir("malformed"));
        let posts_path = dir.0.join("Posts.xml");
        std::fs::write(
            &posts_path,
            "<posts><row Id=\"1\" PostTypeId=\"1\" Title=\"Broken\" Body=\"x\"></wrong></posts>",
        )
        .expect("write malformed xml");
        let pack_path = dir.0.join("bad.perg");

        let err = build_stackexchange_pack(
            &posts_path,
            &pack_path,
            meta_input(),
            BuildOptions::default(),
        )
        .expect_err("malformed xml should fail");
        assert!(
            matches!(err, PergamonError::InvalidPack(_)),
            "expected InvalidPack, got {err:?}"
        );
    }

    #[test]
    fn out_of_order_and_orphan_answers_are_bounded_and_staging_is_cleaned() {
        let dir = RemoveDirOnDrop(temp_dir("out-of-order-orphans"));
        let mut posts = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><posts>");

        // 200 orphan answers for nonexistent questions before any real question.
        for i in 0..200 {
            let id = 10_000 + i;
            let parent = 90_000 + (i % 50);
            posts.push_str(&format!(
                r#"<row Id="{id}" PostTypeId="2" ParentId="{parent}" Score="999" Body="&lt;p&gt;Orphan answer {id}&lt;/p&gt;" />"#
            ));
        }

        // 15 answers for question 700 appearing BEFORE question 700 in the XML!
        posts.push_str(
            r#"<row Id="701" PostTypeId="2" ParentId="700" Score="1" Body="&lt;p&gt;Accepted out-of-order answer 701&lt;/p&gt;" />"#,
        );
        for i in 2..=15 {
            let id = 700 + i;
            let score = i * 5;
            posts.push_str(&format!(
                r#"<row Id="{id}" PostTypeId="2" ParentId="700" Score="{score}" Body="&lt;p&gt;Out-of-order answer {id}&lt;/p&gt;" />"#
            ));
        }

        // Question 700 appears AFTER all its answers.
        posts.push_str(
            r#"<row Id="700" PostTypeId="1" AcceptedAnswerId="701" Score="30" Title="How to wire a solar charge controller?" Tags="&lt;solar&gt;&lt;electronics&gt;" Body="&lt;p&gt;Connect battery before panels.&lt;/p&gt;" />"#,
        );
        // 200 more orphan answers after the question.
        for i in 200..400 {
            let id = 10_000 + i;
            let parent = 95_000 + (i % 50);
            posts.push_str(&format!(
                r#"<row Id="{id}" PostTypeId="2" ParentId="{parent}" Score="50" Body="&lt;p&gt;Trailing orphan {id}&lt;/p&gt;" />"#
            ));
        }
        posts.push_str("</posts>");

        let comments = r#"<?xml version="1.0" encoding="utf-8"?>
<comments>
  <row Id="1" PostId="90001" Score="99" Text="Orphan comment must be ignored" />
  <row Id="2" PostId="700" Score="10" Text="Always fuse the battery lead." />
  <row Id="3" PostId="701" Score="20" Text="Confirmed on MPPT controllers." />
</comments>"#;

        std::fs::write(dir.0.join("Posts.xml"), &posts).expect("write Posts.xml");
        std::fs::write(dir.0.join("Comments.xml"), comments).expect("write Comments.xml");
        let pack_path = dir.0.join("staged.perg");

        let stats =
            build_stackexchange_pack(&dir.0, &pack_path, meta_input(), BuildOptions::default())
                .expect("build pack");
        assert_eq!(stats.meta.document_count, 1);

        // Verify no leftover staging directories remain next to output_path.
        for entry in std::fs::read_dir(&dir.0).expect("read dir") {
            let name = entry.expect("entry").file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.contains(".se-staging-"),
                "leftover staging directory was not cleaned up: {name}"
            );
        }

        let report = verify_pack(&pack_path).expect("verify pack");
        assert!(report.is_ok(), "{:?}", report.errors);

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open pack");
        let doc = reader
            .get_document_by_slug("how-to-wire-a-solar-charge-controller")
            .expect("question 700");
        let meta_json: Value =
            serde_json::from_str(doc.metadata_json.as_deref().expect("metadata_json"))
                .expect("valid json");
        assert_eq!(meta_json["answer_count"], 15);
        assert_eq!(meta_json["accepted_answer_id"], 701);

        let body =
            String::from_utf8(reader.read_document_body(&doc).expect("read body")).expect("utf8");
        assert_eq!(
            body.matches("<section class=\"qa-answer").count(),
            MAX_ANSWERS_PER_QUESTION
        );
        assert!(body.contains("Accepted out-of-order answer 701"), "{body}");
        assert!(body.contains("Out-of-order answer 715"), "{body}");
        assert!(body.contains("Out-of-order answer 709"), "{body}");
        assert!(!body.contains("Out-of-order answer 708"), "{body}");
        assert!(!body.contains("Orphan answer"), "{body}");
        assert!(body.contains("Always fuse the battery lead."), "{body}");
        assert!(body.contains("Confirmed on MPPT controllers."), "{body}");
        assert!(!body.contains("Orphan comment"), "{body}");
    }
}
