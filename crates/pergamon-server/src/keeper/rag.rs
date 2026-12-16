//! Tier-aware grounded RAG and tool-calling orchestrator (PGM-502).
//!
//! Coordinates hybrid retrieval (SQLite FTS5 across mounted `.perg` packs + local
//! wiki/uploads, fused via Reciprocal Rank Fusion with optional `.perg-vec` sidecars
//! on Tier 3+), tier-appropriate context budgeting, high-stakes safety banners, and
//! strictly grounded prompt construction for the local Keeper sidecar.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pergamon_core::config::KeeperTier;
use pergamon_core::library::LibraryDb;
use pergamon_core::library::wiki::LocalSearchHit;
use pergamon_core::pack::reader::sanitize_fts_query;
use pergamon_core::pack::schema;
use pergamon_core::pack::types::{ContentFormat, DocType, DocumentRecord, SearchHit};
use pergamon_core::vec_sidecar;
use pulldown_cmark::{Event, Options, Parser};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::keeper::client::{ChatMessage, KeeperClient};
use crate::registry::{MountedPack, PackRegistry};
use crate::search::FederatedHit;

/// Explicit refusal returned without invoking the LLM when no library sources match.
pub const NO_SOURCES_MESSAGE: &str = "No matching source documents were found in your mounted \
Pergamon library for this question. Try different search keywords or check mounted packs.";

/// Reciprocal Rank Fusion constant (`1 / (k + rank)`).
const RRF_K: f64 = 60.0;

/// Minimum cosine similarity required for a `.perg-vec` semantic hit to be considered relevant.
const MIN_VEC_COSINE_SCORE: f32 = 0.15;

/// Default sampling temperature for grounded Keeper answers.
const GROUNDED_TEMPERATURE: f32 = 0.2;

/// Hard excerpt character ceiling for Tier 1 (Pi 3 micro models with 512-token windows).
///
/// Leaves headroom for the terse system prompt (~130 chars), source heading (~120 chars),
/// bounded question (200 chars), chat template tokens, and 192 output tokens within 512 tokens.
const TIER1_MAX_EXCERPT_CHARS: usize = 720;

/// Hard question character ceiling for Tier 1 prompts.
const TIER1_MAX_QUESTION_CHARS: usize = 200;

/// Hard pack/document title character ceilings in Tier 1 prompt headers.
const TIER1_MAX_PACK_TITLE_CHARS: usize = 48;
const TIER1_MAX_DOC_TITLE_CHARS: usize = 64;

/// Maximum character length allowed for any single whitespace-free token in `cap_words`.
const MAX_SINGLE_TOKEN_CHARS: usize = 64;

/// Maximum average characters per word multiplier enforced in `cap_words`.
const MAX_CHARS_PER_WORD: usize = 12;

/// Minimum keyword length used for cross-pack multi-hop title queries.
const MULTI_HOP_MIN_KEYWORD_CHARS: usize = 4;

/// Maximum number of per-keyword fallback FTS5 queries when the full AND query is sparse.
const MAX_FALLBACK_KEYWORDS: usize = 6;

/// Context and retrieval budget tailored to a [`KeeperTier`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBudget {
    pub max_passages: usize,
    pub max_words_per_passage: usize,
    pub max_output_tokens: u32,
    pub use_hybrid_vec: bool,
    pub use_multi_hop: bool,
}

/// Returns the deterministic retrieval and prompt budget for `tier`.
#[must_use]
pub const fn budget_for_tier(tier: KeeperTier) -> TierBudget {
    match tier {
        KeeperTier::Tier0 => TierBudget {
            max_passages: 0,
            max_words_per_passage: 0,
            max_output_tokens: 0,
            use_hybrid_vec: false,
            use_multi_hop: false,
        },
        KeeperTier::Tier1 => TierBudget {
            max_passages: 1,
            max_words_per_passage: 200,
            max_output_tokens: 192,
            use_hybrid_vec: false,
            use_multi_hop: false,
        },
        KeeperTier::Tier2 => TierBudget {
            max_passages: 4,
            max_words_per_passage: 280,
            max_output_tokens: 512,
            use_hybrid_vec: false,
            use_multi_hop: false,
        },
        KeeperTier::Tier3 => TierBudget {
            max_passages: 6,
            max_words_per_passage: 400,
            max_output_tokens: 1024,
            use_hybrid_vec: true,
            use_multi_hop: true,
        },
        KeeperTier::Tier4 => TierBudget {
            max_passages: 8,
            max_words_per_passage: 500,
            max_output_tokens: 1536,
            use_hybrid_vec: true,
            use_multi_hop: true,
        },
    }
}

/// A single grounded source passage retrieved from a `.perg` pack or local library entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievedPassage {
    pub index: usize,
    pub pack_id: String,
    pub pack_title: String,
    pub slug: String,
    pub title: String,
    pub href: String,
    pub excerpt: String,
    pub taxa: Vec<String>,
}

/// High-stakes domain warning reminding readers to verify instructions in the primary manual.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SafetyBanner {
    pub domain: &'static str,
    pub message: &'static str,
}

/// Complete non-streaming grounded response from the Library Keeper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeeperAnswer {
    pub answer: String,
    pub passages: Vec<RetrievedPassage>,
    pub safety_banner: Option<SafetyBanner>,
    pub tier: KeeperTier,
    pub model: String,
    pub grounded: bool,
}

const MEDICINE_BANNER: SafetyBanner = SafetyBanner {
    domain: "medicine",
    message: "Medical Safety Notice: Do not rely solely on AI summaries for medical decisions. \
Verify all dosages, contraindications, and trauma or clinical procedures directly in the cited \
primary manual before acting.",
};

const CHEMISTRY_BANNER: SafetyBanner = SafetyBanner {
    domain: "chemistry",
    message: "Chemical Safety Notice: Mixing or handling reactive chemicals can cause severe \
burns, explosions, or toxic fumes. Verify all concentrations, reactions, and protective \
procedures directly in the cited primary manual before acting.",
};

const ELECTRICAL_BANNER: SafetyBanner = SafetyBanner {
    domain: "electrical",
    message: "Electrical Safety Notice: Mains power, inverters, and high-voltage circuits pose \
fatal shock and fire hazards. Verify all wiring diagrams, conductor ratings, and lockout \
procedures directly in the cited primary manual before acting.",
};

const STRUCTURAL_BANNER: SafetyBanner = SafetyBanner {
    domain: "structural",
    message: "Structural Safety Notice: Structural errors can cause sudden collapse and severe \
injury. Verify all load calculations, spans, materials, and construction procedures directly in \
the cited primary manual before building or repairing.",
};

const FOOD_SAFETY_BANNER: SafetyBanner = SafetyBanner {
    domain: "food-safety",
    message: "Food & Foraging Safety Notice: Misidentifying wild plants or mushrooms, or \
improperly canning and preserving low-acid foods, can cause fatal poisoning or botulism. \
Verify all identification keys, processing times, temperatures, and pressures directly in the \
cited primary manual before consuming.",
};

const MEDICINE_TAXA: &[&str] = &["medicine"];

const CHEMISTRY_TAXA: &[&str] = &["science/chemistry", "chemistry"];

const ELECTRICAL_TAXA: &[&str] = &[
    "energy/batteries",
    "energy/electronics",
    "energy/repair",
    "energy/solar-wind",
    "engineering/electrical",
    "electrical",
];

const STRUCTURAL_TAXA: &[&str] = &[
    "engineering/structures",
    "engineering/structural",
    "structural",
];

const FOOD_SAFETY_TAXA: &[&str] = &["agriculture/foraging", "agriculture/preservation"];

const MEDICINE_TOKENS: &[&str] = &[
    "medicine",
    "medical",
    "dosage",
    "dosages",
    "dose",
    "doses",
    "trauma",
    "bleeding",
    "hemorrhage",
    "haemorrhage",
    "tourniquet",
    "poison",
    "poisoning",
    "overdose",
    "antibiotic",
    "antibiotics",
    "midwifery",
    "childbirth",
    "obstetric",
    "obstetrics",
    "triage",
    "sepsis",
    "suture",
    "suturing",
    "cpr",
    "anaphylaxis",
    "epinephrine",
    "insulin",
    "antidote",
    "wound",
    "wounds",
    "fracture",
    "fractures",
    "pharmacy",
    "clinical",
    "surgery",
    "surgical",
];

const MEDICINE_PHRASES: &[&str] = &["first aid", "first-aid", "oral rehydration"];

const CHEMISTRY_TOKENS: &[&str] = &[
    "chemistry",
    "chemical",
    "chemicals",
    "chlorine",
    "ammonia",
    "acid",
    "acids",
    "alkali",
    "bleach",
    "lye",
    "caustic",
    "fumes",
    "explosive",
    "explosives",
    "methanol",
    "cyanide",
    "sulfuric",
    "sulphuric",
    "hydrochloric",
    "nitric",
    "pesticide",
    "pesticides",
    "herbicide",
    "fumigant",
];

const CHEMISTRY_PHRASES: &[&str] = &["toxic gas", "sodium hydroxide", "potassium hydroxide"];

const ELECTRICAL_TOKENS: &[&str] = &[
    "electrical",
    "electric",
    "electricity",
    "voltage",
    "voltages",
    "mains",
    "wiring",
    "circuit",
    "circuits",
    "breaker",
    "breakers",
    "inverter",
    "inverters",
    "electrocution",
    "electrocuted",
    "transformer",
    "transformers",
    "grounding",
    "earthing",
    "110v",
    "120v",
    "220v",
    "230v",
    "240v",
];

const ELECTRICAL_PHRASES: &[&str] = &[
    "high voltage",
    "high-voltage",
    "short circuit",
    "arc flash",
    "battery bank",
];

const STRUCTURAL_TOKENS: &[&str] = &[
    "structural",
    "bridge",
    "bridges",
    "truss",
    "trusses",
    "beam",
    "beams",
    "cantilever",
    "foundation",
    "foundations",
    "shoring",
    "scaffolding",
    "rafter",
    "rafters",
    "joist",
    "joists",
    "footing",
    "footings",
];

const STRUCTURAL_PHRASES: &[&str] = &[
    "load-bearing",
    "load bearing",
    "retaining wall",
    "roof load",
];

const FOOD_SAFETY_TOKENS: &[&str] = &[
    "botulism",
    "botulinum",
    "foraging",
    "forage",
    "toadstool",
    "amanita",
    "hemlock",
    "nightshade",
    "oleander",
    "foxglove",
    "canning",
];

const FOOD_SAFETY_PHRASES: &[&str] = &[
    "wild mushroom",
    "wild mushrooms",
    "edible plant",
    "edible plants",
    "poisonous plant",
    "poisonous plants",
    "pressure canner",
    "pressure canning",
    "water bath canning",
];

/// Detects whether a question or retrieved passage (canonical taxonomy slugs, title, or excerpt)
/// touches a high-stakes domain (`medicine`, `chemistry`, `electrical`, `structural`, or
/// `food-safety`) requiring primary-source verification.
#[must_use]
pub fn detect_safety_banner(question: &str, passages: &[RetrievedPassage]) -> Option<SafetyBanner> {
    let mut texts_lower: Vec<String> = Vec::with_capacity(1 + passages.len() * 2);
    let mut taxa_lower: Vec<String> = Vec::new();
    let mut all_tokens: HashSet<String> = HashSet::new();

    let q_lower = question.to_ascii_lowercase();
    for tok in tokenize_lower(&q_lower) {
        all_tokens.insert(tok);
    }
    texts_lower.push(q_lower);

    for passage in passages {
        for taxon in &passage.taxa {
            let lower = taxon.trim().to_ascii_lowercase();
            if lower.is_empty() {
                continue;
            }
            for tok in tokenize_lower(&lower) {
                all_tokens.insert(tok);
            }
            taxa_lower.push(lower);
        }
        if !passage.title.trim().is_empty() {
            let lower = passage.title.to_ascii_lowercase();
            for tok in tokenize_lower(&lower) {
                all_tokens.insert(tok);
            }
            texts_lower.push(lower);
        }
        if !passage.excerpt.trim().is_empty() {
            let lower = passage.excerpt.to_ascii_lowercase();
            for tok in tokenize_lower(&lower) {
                all_tokens.insert(tok);
            }
            texts_lower.push(lower);
        }
    }

    let matches_taxa = |canonical_taxa: &[&str]| -> bool {
        canonical_taxa
            .iter()
            .any(|target| taxa_lower.iter().any(|t| taxon_matches_slug(t, target)))
    };

    let matches_text = |tokens: &[&str], phrases: &[&str]| -> bool {
        if tokens.iter().any(|t| all_tokens.contains(*t)) {
            return true;
        }
        phrases.iter().any(|phrase| {
            texts_lower
                .iter()
                .any(|txt| contains_bounded_phrase(txt, phrase))
                || taxa_lower
                    .iter()
                    .any(|taxon| contains_bounded_phrase(taxon, phrase))
        })
    };

    // Prefer explicit canonical taxonomy slugs first so domain classification is exact.
    if matches_taxa(MEDICINE_TAXA) {
        return Some(MEDICINE_BANNER);
    }
    if matches_taxa(CHEMISTRY_TAXA) {
        return Some(CHEMISTRY_BANNER);
    }
    if matches_taxa(ELECTRICAL_TAXA) {
        return Some(ELECTRICAL_BANNER);
    }
    if matches_taxa(STRUCTURAL_TAXA) {
        return Some(STRUCTURAL_BANNER);
    }
    if matches_taxa(FOOD_SAFETY_TAXA) {
        return Some(FOOD_SAFETY_BANNER);
    }

    if matches_text(MEDICINE_TOKENS, MEDICINE_PHRASES) {
        return Some(MEDICINE_BANNER);
    }
    // Check food-safety before generic chemistry tokens so phrases like "low-acid canning"
    // classify as food-safety rather than general chemistry.
    if matches_text(FOOD_SAFETY_TOKENS, FOOD_SAFETY_PHRASES) {
        return Some(FOOD_SAFETY_BANNER);
    }
    if matches_text(CHEMISTRY_TOKENS, CHEMISTRY_PHRASES) {
        return Some(CHEMISTRY_BANNER);
    }
    if matches_text(ELECTRICAL_TOKENS, ELECTRICAL_PHRASES)
        || texts_lower.iter().any(|t| contains_hazardous_voltage(t))
    {
        return Some(ELECTRICAL_BANNER);
    }
    if matches_text(STRUCTURAL_TOKENS, STRUCTURAL_PHRASES) {
        return Some(STRUCTURAL_BANNER);
    }

    None
}

fn taxon_matches_slug(taxon_lower: &str, canonical_lower: &str) -> bool {
    taxon_lower == canonical_lower
        || taxon_lower
            .strip_prefix(canonical_lower)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Detects hazardous voltage mentions such as `240 V`, `480v`, `120 VAC`, `48 VDC`, `120-V`,
/// `0.4 kV`, or `11 kV` while avoiding low-voltage signals (`3.75 V`, `5V`, `12.50 V`) or
/// non-voltage text (`page 240, v. 2`).
fn contains_hazardous_voltage(text_lower: &str) -> bool {
    let bytes = text_lower.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // Require a non-alphanumeric, non-dot boundary before the number so `a240v` or `.75 V`
        // cannot match as a standalone integer.
        if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'.') {
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }

        let num_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
            i += 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        let num_end = i;
        let Ok(value) = text_lower[num_start..num_end].parse::<f64>() else {
            continue;
        };
        if !value.is_finite() {
            continue;
        }

        // Allow optional spaces or a single hyphen between the digits and unit (`240 V`, `120-V`).
        let mut u = num_end;
        let mut saw_sep = false;
        while u < len && (bytes[u] == b' ' || bytes[u] == b'\t') {
            saw_sep = true;
            u += 1;
        }
        if !saw_sep && u < len && bytes[u] == b'-' {
            u += 1;
        }

        let unit_start = u;
        while u < len && bytes[u].is_ascii_alphabetic() {
            u += 1;
        }
        if unit_start == u {
            continue;
        }
        // Ensure the unit is not glued to trailing digits or a hyphenated letter like `1945 V-E`.
        if u < len && bytes[u].is_ascii_digit() {
            continue;
        }
        if u + 1 < len && bytes[u] == b'-' && bytes[u + 1].is_ascii_alphabetic() {
            continue;
        }

        let unit = &text_lower[unit_start..u];
        let is_kv = matches!(unit, "kv" | "kilovolt" | "kilovolts");
        let is_v = matches!(unit, "v" | "vac" | "vdc" | "volt" | "volts");
        if (is_kv && (0.048..=10_000.0).contains(&value))
            || (is_v && (48.0..=100_000.0).contains(&value))
        {
            return true;
        }
    }

    false
}

/// Retrieves the top grounded passages for `question` respecting `tier`'s context budget.
///
/// Runs federated FTS5 search across all mounted `.perg` packs and local wiki/uploads
/// (excluding `taxonomy = "keeper"` wiki drafts so saved Keeper answers never self-cite).
/// Pack FTS5 fan-out, multi-hop enrichment, `.perg-vec` scoring, and body decompression
/// run inside `tokio::task::spawn_blocking`.
pub async fn retrieve_passages(
    registry: &PackRegistry,
    library: &LibraryDb,
    client: &KeeperClient,
    question: &str,
    tier: KeeperTier,
) -> Vec<RetrievedPassage> {
    retrieve_passages_internal(
        registry,
        LibrarySource::Borrowed(library),
        client,
        question,
        tier,
    )
    .await
}

/// Shared-`Arc` variant of [`retrieve_passages`] used by HTTP routes so local `library.db`
/// FTS5 queries and passage materialization also execute inside `tokio::task::spawn_blocking`.
pub(crate) async fn retrieve_passages_shared(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
    tier: KeeperTier,
) -> Vec<RetrievedPassage> {
    retrieve_passages_internal(
        registry,
        LibrarySource::Shared(library),
        client,
        question,
        tier,
    )
    .await
}

enum LibrarySource<'a> {
    Borrowed(&'a LibraryDb),
    Shared(Arc<LibraryDb>),
}

async fn retrieve_passages_internal(
    registry: &PackRegistry,
    library: LibrarySource<'_>,
    client: &KeeperClient,
    question: &str,
    tier: KeeperTier,
) -> Vec<RetrievedPassage> {
    let budget = budget_for_tier(tier);
    if budget.max_passages == 0 || question.trim().is_empty() {
        return Vec::new();
    }

    let query_terms = extract_query_terms(question);
    let candidate_limit = (budget.max_passages.saturating_mul(4)).clamp(12, 48);

    // 1. Federated BM25 FTS5 retrieval across cataloged packs + non-keeper local wiki/uploads
    //    inside `tokio::task::spawn_blocking`.
    let bm25_hits = match &library {
        LibrarySource::Shared(lib_arc) => {
            let reg_bg = registry.clone();
            let lib_bg = Arc::clone(lib_arc);
            let q_bg = question.to_owned();
            let terms_bg = query_terms.clone();
            match tokio::task::spawn_blocking(move || {
                run_fts_candidates(
                    Some(&reg_bg),
                    Some(&lib_bg),
                    &q_bg,
                    &terms_bg,
                    candidate_limit,
                )
            })
            .await
            {
                Ok(hits) => hits,
                Err(err) => {
                    tracing::warn!(error = %err, "blocking FTS5 retrieval task failed");
                    Vec::new()
                }
            }
        }
        LibrarySource::Borrowed(lib_ref) => {
            let reg_bg = registry.clone();
            let q_bg = question.to_owned();
            let terms_bg = query_terms.clone();
            let pack_hits = match tokio::task::spawn_blocking(move || {
                run_fts_candidates(Some(&reg_bg), None, &q_bg, &terms_bg, candidate_limit)
            })
            .await
            {
                Ok(hits) => hits,
                Err(err) => {
                    tracing::warn!(error = %err, "blocking pack FTS5 retrieval task failed");
                    Vec::new()
                }
            };
            merge_local_fts_candidates(pack_hits, lib_ref, question, &query_terms, candidate_limit)
        }
    };

    // 2. Optional Tier 3+ hybrid `.perg-vec` retrieval + RRF fusion using cached sidecars.
    let mut ranked = if budget.use_hybrid_vec && client.is_configured() {
        fuse_with_vec_sidecars(registry, client, question, bm25_hits, candidate_limit).await
    } else {
        bm25_hits
            .into_iter()
            .map(CandidateHit::from_federated)
            .collect()
    };

    // 3. Optional Tier 3+ multi-hop cross-pack enrichment (inside `spawn_blocking`).
    if budget.use_multi_hop && !ranked.is_empty() {
        let reg_bg = registry.clone();
        let max_passages = budget.max_passages;
        let ranked_in = std::mem::take(&mut ranked);
        ranked = match tokio::task::spawn_blocking(move || {
            let mut list = ranked_in;
            enrich_multi_hop(&reg_bg, &mut list, max_passages);
            list
        })
        .await
        {
            Ok(updated) => updated,
            Err(err) => {
                tracing::warn!(error = %err, "blocking multi-hop enrichment task failed");
                Vec::new()
            }
        };
    }

    // 4. Deduplicate near-identical articles across overlapping packs (e.g. `mdwiki-medical`
    //    and `wikimed-clinical` both returning slug "tetanus") so slots stay diverse, then
    //    decompress bodies, strip markup, and extract focused excerpts within the tier budget.
    let ranked = dedup_candidates_by_slug(ranked);
    match library {
        LibrarySource::Shared(lib_arc) => {
            let reg_bg = registry.clone();
            let terms_bg = query_terms;
            let max_passages = budget.max_passages;
            let max_words = budget.max_words_per_passage;
            match tokio::task::spawn_blocking(move || {
                materialize_all_passages(
                    &reg_bg,
                    &lib_arc,
                    ranked,
                    &terms_bg,
                    max_passages,
                    max_words,
                )
            })
            .await
            {
                Ok(passages) => passages,
                Err(err) => {
                    tracing::warn!(error = %err, "blocking passage materialization task failed");
                    Vec::new()
                }
            }
        }
        LibrarySource::Borrowed(lib_ref) => {
            let mut passages = Vec::with_capacity(budget.max_passages.min(ranked.len()));
            for candidate in ranked {
                if passages.len() >= budget.max_passages {
                    break;
                }
                let next_index = passages.len() + 1;
                let maybe_passage = if candidate.pack_id == "wiki"
                    || candidate.pack_id == "uploads"
                    || candidate.href.starts_with("/uploads/")
                {
                    materialize_local_passage(
                        lib_ref,
                        &candidate,
                        &query_terms,
                        budget.max_words_per_passage,
                        next_index,
                    )
                } else {
                    let reg_bg = registry.clone();
                    let terms = query_terms.clone();
                    let max_words = budget.max_words_per_passage;
                    match tokio::task::spawn_blocking(move || {
                        let pack = reg_bg.get(&candidate.pack_id)?;
                        materialize_pack_passage(&pack, &candidate, &terms, max_words, next_index)
                    })
                    .await
                    {
                        Ok(passage) => passage,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "blocking passage decompression task failed; skipping candidate"
                            );
                            None
                        }
                    }
                };

                if let Some(passage) = maybe_passage {
                    passages.push(passage);
                }
            }
            passages
        }
    }
}

fn dedup_candidates_by_slug(ranked: Vec<CandidateHit>) -> Vec<CandidateHit> {
    let mut seen_slugs: HashSet<String> = HashSet::with_capacity(ranked.len());
    let mut out = Vec::with_capacity(ranked.len());
    for candidate in ranked {
        let norm_slug = candidate.slug.trim().to_ascii_lowercase();
        if norm_slug.is_empty() || seen_slugs.insert(norm_slug) {
            out.push(candidate);
        }
    }
    out
}

fn materialize_all_passages(
    registry: &PackRegistry,
    library: &LibraryDb,
    ranked: Vec<CandidateHit>,
    query_terms: &[String],
    max_passages: usize,
    max_words: usize,
) -> Vec<RetrievedPassage> {
    let mut passages = Vec::with_capacity(max_passages.min(ranked.len()));
    for candidate in ranked {
        if passages.len() >= max_passages {
            break;
        }
        let next_index = passages.len() + 1;
        let maybe_passage = if candidate.pack_id == "wiki"
            || candidate.pack_id == "uploads"
            || candidate.href.starts_with("/uploads/")
        {
            materialize_local_passage(library, &candidate, query_terms, max_words, next_index)
        } else if let Some(pack) = registry.get(&candidate.pack_id) {
            materialize_pack_passage(&pack, &candidate, query_terms, max_words, next_index)
        } else {
            None
        };

        if let Some(passage) = maybe_passage {
            passages.push(passage);
        }
    }
    passages
}

/// Builds strict grounded chat messages requiring inline citations and forbidding fabrication.
///
/// For `Tier1` (micro models on Raspberry Pi 3), uses an ultra-terse system prompt and
/// strictly enforces passage and character ceilings so the full prompt fits comfortably
/// within a 512–1024 token context window.
#[must_use]
pub fn build_grounded_messages(
    question: &str,
    passages: &[RetrievedPassage],
    tier: KeeperTier,
) -> Vec<ChatMessage> {
    let budget = budget_for_tier(tier);
    let max_passages = budget.max_passages;
    let max_words = budget.max_words_per_passage;

    let system_content = match tier {
        KeeperTier::Tier0 | KeeperTier::Tier1 => {
            "Answer using ONLY the source below. Cite it inline as [1]. \
If the source does not answer the question, say so. Never invent facts."
                .to_owned()
        }
        KeeperTier::Tier2 => {
            "You are the Pergamon Library Keeper, an offline reference assistant. \
Answer using ONLY the numbered source excerpts below. Cite every factual claim inline with \
bracketed numbers like [1] or [2]. Do not invent facts, dosages, or procedures not in the \
sources. If the sources are insufficient, state clearly what is missing."
                .to_owned()
        }
        KeeperTier::Tier3 | KeeperTier::Tier4 => {
            "You are the Pergamon Library Keeper, an offline reference assistant. \
Synthesize a clear, accurate answer using ONLY the numbered source excerpts provided below. \
Cite every factual claim inline using bracketed source numbers such as [1] or [2]. \
Never fabricate facts, dosages, measurements, or procedures beyond the provided excerpts. \
If the excerpts conflict, note the discrepancy with citations. If information is missing, \
explicitly state what cannot be answered from the mounted library."
                .to_owned()
        }
    };

    let mut user_content = String::new();
    if tier == KeeperTier::Tier1 {
        user_content.push_str("Source:\n");
    } else {
        user_content.push_str("Sources:\n");
    }

    for (pos, passage) in passages.iter().take(max_passages).enumerate() {
        let cite_idx = if passage.index > 0 {
            passage.index
        } else {
            pos + 1
        };
        let mut excerpt = if max_words > 0 {
            cap_words(&passage.excerpt, max_words)
        } else {
            passage.excerpt.clone()
        };
        if tier == KeeperTier::Tier1 {
            excerpt = truncate_chars_on_word_boundary(&excerpt, TIER1_MAX_EXCERPT_CHARS);
        }

        if tier == KeeperTier::Tier1 {
            let pack_title =
                truncate_chars_on_word_boundary(&passage.pack_title, TIER1_MAX_PACK_TITLE_CHARS);
            let doc_title =
                truncate_chars_on_word_boundary(&passage.title, TIER1_MAX_DOC_TITLE_CHARS);
            user_content.push_str(&format!(
                "[{cite_idx}] {pack_title}: {doc_title}\n{excerpt}\n\n"
            ));
        } else {
            user_content.push_str(&format!(
                "[{cite_idx}] {}: {} ({})\n{excerpt}\n\n",
                passage.pack_title, passage.title, passage.href
            ));
        }
    }

    let trimmed_q = question.trim();
    let final_q = if tier == KeeperTier::Tier1 {
        truncate_chars_on_word_boundary(trimmed_q, TIER1_MAX_QUESTION_CHARS)
    } else {
        trimmed_q.to_owned()
    };
    user_content.push_str("Question: ");
    user_content.push_str(&final_q);
    if tier != KeeperTier::Tier1 {
        user_content.push_str(
            "\n\nInstructions: Answer using ONLY facts explicitly stated in the Sources above. \
Cite every factual sentence inline with [1], [2], etc. If any part of the question is not \
answered in the Sources, explicitly state that the mounted sources do not cover that part \
instead of using outside knowledge.",
        );
    }

    vec![
        ChatMessage {
            role: "system".to_owned(),
            content: system_content,
        },
        ChatMessage {
            role: "user".to_owned(),
            content: user_content,
        },
    ]
}

/// Builds grounded chat messages including recent prior conversation turns budgeted by tier.
pub fn build_grounded_messages_with_history(
    question: &str,
    passages: &[RetrievedPassage],
    history: &[ChatMessage],
    tier: KeeperTier,
) -> Vec<ChatMessage> {
    let mut base = build_grounded_messages(question, passages, tier);
    let max_history = match tier {
        KeeperTier::Tier0 => 0,
        KeeperTier::Tier1 => 2,
        KeeperTier::Tier2 => 4,
        KeeperTier::Tier3 | KeeperTier::Tier4 => 6,
    };
    if max_history == 0 || history.is_empty() || base.len() < 2 {
        return base;
    }

    let user_msg = base.pop().expect("user message");
    let start = history.len().saturating_sub(max_history);
    for msg in &history[start..] {
        if msg.role != "user" && msg.role != "assistant" {
            continue;
        }
        let clipped = truncate_chars_on_word_boundary(msg.content.trim(), 400);
        if clipped.is_empty() {
            continue;
        }
        base.push(ChatMessage {
            role: msg.role.clone(),
            content: clipped,
        });
    }
    base.push(user_msg);
    base
}

async fn retrieve_passages_with_history_fallback(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
    history: &[ChatMessage],
    tier: KeeperTier,
) -> Vec<RetrievedPassage> {
    let passages =
        retrieve_passages_shared(registry, Arc::clone(&library), client, question, tier).await;
    if !passages.is_empty() || history.is_empty() {
        return passages;
    }

    // Follow-up prompts like "Explain to me step by step" or "What materials do I need?"
    // often lack the topic nouns from earlier turns. Walk backwards through prior user
    // questions to recover the active thread's grounded passages.
    for prev_user in history.iter().rev().filter(|m| m.role == "user").take(3) {
        let prev_q = prev_user.content.trim();
        if prev_q.is_empty() || prev_q.eq_ignore_ascii_case(question.trim()) {
            continue;
        }
        let fallback =
            retrieve_passages_shared(registry, Arc::clone(&library), client, prev_q, tier).await;
        if !fallback.is_empty() {
            return fallback;
        }
    }

    Vec::new()
}

/// Runs the full non-streaming grounded Library Keeper pipeline.
///
/// Returns an error if `Tier0` or unconfigured. When no matching documents exist in the
/// mounted library, returns `grounded == false` with [`NO_SOURCES_MESSAGE`] without calling
/// the LLM sidecar.
pub async fn ask_keeper(
    registry: &PackRegistry,
    library: &LibraryDb,
    client: &KeeperClient,
    question: &str,
) -> std::result::Result<KeeperAnswer, String> {
    let tier = validate_keeper_request(client, question)?;
    let budget = budget_for_tier(tier);

    let passages = retrieve_passages(registry, library, client, question, tier).await;
    let safety_banner = detect_safety_banner(question, &passages);

    if passages.is_empty() {
        return Ok(KeeperAnswer {
            answer: NO_SOURCES_MESSAGE.to_owned(),
            passages: Vec::new(),
            safety_banner,
            tier,
            model: String::new(),
            grounded: false,
        });
    }

    let messages = build_grounded_messages(question, &passages, tier);
    let completion = client
        .chat_completion(messages, budget.max_output_tokens, GROUNDED_TEMPERATURE)
        .await?;

    Ok(KeeperAnswer {
        answer: completion.content,
        passages,
        safety_banner,
        tier,
        model: completion.model,
        grounded: true,
    })
}

/// Shared-`Arc` variant of [`ask_keeper`] running all retrieval inside `spawn_blocking`.
#[allow(dead_code)]
pub(crate) async fn ask_keeper_shared(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
) -> std::result::Result<KeeperAnswer, String> {
    ask_keeper_shared_with_history(registry, library, client, question, &[]).await
}

/// Shared-`Arc` variant of [`ask_keeper`] with multi-turn chat history support.
pub(crate) async fn ask_keeper_shared_with_history(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
    history: &[ChatMessage],
) -> std::result::Result<KeeperAnswer, String> {
    let tier = validate_keeper_request(client, question)?;
    let budget = budget_for_tier(tier);

    let passages =
        retrieve_passages_with_history_fallback(registry, library, client, question, history, tier)
            .await;
    let safety_banner = detect_safety_banner(question, &passages);

    if passages.is_empty() {
        return Ok(KeeperAnswer {
            answer: NO_SOURCES_MESSAGE.to_owned(),
            passages: Vec::new(),
            safety_banner,
            tier,
            model: String::new(),
            grounded: false,
        });
    }

    let messages = build_grounded_messages_with_history(question, &passages, history, tier);
    let completion = client
        .chat_completion(messages, budget.max_output_tokens, GROUNDED_TEMPERATURE)
        .await?;

    Ok(KeeperAnswer {
        answer: completion.content,
        passages,
        safety_banner,
        tier,
        model: completion.model,
        grounded: true,
    })
}

/// Runs the grounded retrieval + safety check and streams token deltas from the Keeper sidecar.
///
/// If no matching library documents are found, sends [`NO_SOURCES_MESSAGE`] on the returned
/// channel without invoking the LLM sidecar.
pub async fn ask_keeper_stream(
    registry: &PackRegistry,
    library: &LibraryDb,
    client: &KeeperClient,
    question: &str,
) -> std::result::Result<
    (
        Vec<RetrievedPassage>,
        Option<SafetyBanner>,
        mpsc::Receiver<std::result::Result<String, String>>,
    ),
    String,
> {
    let tier = validate_keeper_request(client, question)?;
    let budget = budget_for_tier(tier);

    let passages = retrieve_passages(registry, library, client, question, tier).await;
    let safety_banner = detect_safety_banner(question, &passages);

    if passages.is_empty() {
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.send(Ok(NO_SOURCES_MESSAGE.to_owned())).await;
        return Ok((Vec::new(), safety_banner, rx));
    }

    let messages = build_grounded_messages(question, &passages, tier);
    let rx = client
        .chat_completion_stream(messages, budget.max_output_tokens, GROUNDED_TEMPERATURE)
        .await?;

    Ok((passages, safety_banner, rx))
}

/// Shared-`Arc` variant of [`ask_keeper_stream`] running all retrieval inside `spawn_blocking`.
#[allow(dead_code)]
pub(crate) async fn ask_keeper_stream_shared(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
) -> std::result::Result<
    (
        Vec<RetrievedPassage>,
        Option<SafetyBanner>,
        mpsc::Receiver<std::result::Result<String, String>>,
    ),
    String,
> {
    ask_keeper_stream_shared_with_history(registry, library, client, question, &[]).await
}

/// Shared-`Arc` variant of [`ask_keeper_stream`] with multi-turn chat history support.
pub(crate) async fn ask_keeper_stream_shared_with_history(
    registry: &PackRegistry,
    library: Arc<LibraryDb>,
    client: &KeeperClient,
    question: &str,
    history: &[ChatMessage],
) -> std::result::Result<
    (
        Vec<RetrievedPassage>,
        Option<SafetyBanner>,
        mpsc::Receiver<std::result::Result<String, String>>,
    ),
    String,
> {
    let tier = validate_keeper_request(client, question)?;
    let budget = budget_for_tier(tier);

    let passages =
        retrieve_passages_with_history_fallback(registry, library, client, question, history, tier)
            .await;
    let safety_banner = detect_safety_banner(question, &passages);

    if passages.is_empty() {
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.send(Ok(NO_SOURCES_MESSAGE.to_owned())).await;
        return Ok((Vec::new(), safety_banner, rx));
    }

    let messages = build_grounded_messages_with_history(question, &passages, history, tier);
    let rx = client
        .chat_completion_stream(messages, budget.max_output_tokens, GROUNDED_TEMPERATURE)
        .await?;

    Ok((passages, safety_banner, rx))
}

fn validate_keeper_request(
    client: &KeeperClient,
    question: &str,
) -> std::result::Result<KeeperTier, String> {
    let tier = client.tier();
    if tier == KeeperTier::Tier0 {
        return Err(
            "Library Keeper is disabled on Tier 0 (configure Tier 1+ and an endpoint to enable)"
                .to_owned(),
        );
    }
    if !client.is_configured() {
        return Err("Library Keeper is not configured".to_owned());
    }
    if question.trim().is_empty() {
        return Err("Question must not be empty".to_owned());
    }
    Ok(tier)
}

#[derive(Clone, Debug)]
struct CandidateHit {
    pack_id: String,
    pack_title: String,
    slug: String,
    summary: Option<String>,
    href: String,
    bm25_score: f64,
    vec_excerpt: Option<String>,
}

impl CandidateHit {
    fn from_federated(hit: FederatedHit) -> Self {
        Self {
            pack_id: hit.pack_id,
            pack_title: hit.pack_title,
            slug: hit.slug,
            summary: hit.summary,
            href: hit.href,
            bm25_score: hit.score,
            vec_excerpt: None,
        }
    }

    fn from_pack_doc(pack: &MountedPack, doc: DocumentRecord, vec_excerpt: Option<String>) -> Self {
        let href = match doc.doc_type {
            DocType::Video => format!("/video/{}/{}", pack.pack_id, doc.slug),
            _ => format!("/read/{}/{}", pack.pack_id, doc.slug),
        };
        Self {
            pack_id: pack.pack_id.clone(),
            pack_title: pack.reader.meta().title.clone(),
            slug: doc.slug,
            summary: doc.summary,
            href,
            bm25_score: 0.0,
            vec_excerpt,
        }
    }
}

fn federated_hit_from_pack(pack: &MountedPack, hit: SearchHit) -> FederatedHit {
    let href = match hit.doc_type {
        DocType::Video => format!("/video/{}/{}", pack.pack_id, hit.slug),
        _ => format!("/read/{}/{}", pack.pack_id, hit.slug),
    };
    FederatedHit {
        pack_id: pack.pack_id.clone(),
        pack_title: pack.reader.meta().title.clone(),
        doc_id: hit.doc_id,
        slug: hit.slug,
        title: hit.title,
        author: hit.author,
        doc_type: hit.doc_type,
        summary: hit.summary,
        score: hit.score,
        href,
    }
}

fn federated_hit_from_doc(pack: &MountedPack, doc: DocumentRecord, score: f64) -> FederatedHit {
    let href = match doc.doc_type {
        DocType::Video => format!("/video/{}/{}", pack.pack_id, doc.slug),
        _ => format!("/read/{}/{}", pack.pack_id, doc.slug),
    };
    FederatedHit {
        pack_id: pack.pack_id.clone(),
        pack_title: pack.reader.meta().title.clone(),
        doc_id: doc.doc_id,
        slug: doc.slug,
        title: doc.title,
        author: doc.author,
        doc_type: doc.doc_type,
        summary: doc.summary,
        score,
        href,
    }
}

fn federated_hit_from_local(hit: LocalSearchHit) -> FederatedHit {
    let (pack_id, pack_title, href) = match hit.kind.as_str() {
        "wiki" => (
            "wiki".to_owned(),
            "Field Notes (Local Wiki)".to_owned(),
            format!("/wiki/{}", hit.slug),
        ),
        "upload" => (
            "uploads".to_owned(),
            "Local Uploads".to_owned(),
            format!("/uploads/{}", hit.item_id),
        ),
        other => (
            other.to_owned(),
            "Local Archive".to_owned(),
            format!("/uploads/{}", hit.item_id),
        ),
    };
    let author = (!hit.author.trim().is_empty()).then_some(hit.author);
    let summary = (!hit.summary.trim().is_empty()).then_some(hit.summary);
    FederatedHit {
        pack_id,
        pack_title,
        doc_id: 0,
        slug: hit.slug,
        title: hit.title,
        author,
        doc_type: DocType::Article,
        summary,
        score: hit.score,
        href,
    }
}

fn search_packs_and_local_excluding_keeper(
    registry: Option<&PackRegistry>,
    library: Option<&LibraryDb>,
    raw_query: &str,
    limit: usize,
) -> Vec<FederatedHit> {
    let Some(fts_query) = sanitize_fts_query(raw_query) else {
        return Vec::new();
    };
    if limit == 0 {
        return Vec::new();
    }

    let mut hits = Vec::new();
    if let Some(reg) = registry {
        for entry in reg.list_catalog() {
            let Some(pack) = reg.get(&entry.pack_id) else {
                continue;
            };
            match pack.reader.search_fts(&fts_query, limit) {
                Ok(pack_hits) => {
                    for (rank_in_pack, hit) in pack_hits.into_iter().enumerate() {
                        let mut fhit = federated_hit_from_pack(&pack, hit);
                        fhit.score = crate::search::normalize_bm25_score(fhit.score, rank_in_pack);
                        hits.push(fhit);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        pack_id = %pack.pack_id,
                        error = %err,
                        "Keeper FTS5 search failed for pack; skipping"
                    );
                }
            }
        }
    }

    if let Some(lib) = library {
        match lib.search_local_fts_excluding_taxon(&fts_query, Some("keeper"), limit) {
            Ok(local_hits) => {
                for (rank_in_local, hit) in local_hits.into_iter().enumerate() {
                    let mut fhit = federated_hit_from_local(hit);
                    fhit.score = crate::search::normalize_bm25_score(fhit.score, rank_in_local);
                    hits.push(fhit);
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Keeper local FTS5 search failed; returning mounted pack results only"
                );
            }
        }
    }

    hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    hits.truncate(limit);
    hits
}

/// Computes an additive negative relevance boost when a document's title directly names
/// one or more core terms of the user's question (e.g. `"Tetanus"` or `"Puncture wound"`
/// for `"What are the symptoms of tetanus and how should a deep puncture wound be cleaned?"`),
/// ensuring canonical encyclopedia articles outrank incidental mentions.
fn canonical_title_boost(title: &str, query_terms: &[String]) -> f64 {
    if query_terms.is_empty() {
        return 0.0;
    }
    let query_set: HashSet<&str> = query_terms.iter().map(String::as_str).collect();
    let title_terms = extract_query_terms(title);
    if title_terms.is_empty() {
        return 0.0;
    }
    let matched = title_terms
        .iter()
        .filter(|tok| query_set.contains(tok.as_str()))
        .count();
    if matched == 0 {
        return 0.0;
    }
    if matched == title_terms.len() && title_terms.len() <= 5 {
        // Every meaningful word in the article title is directly asked about.
        -3.0
    } else {
        -0.8 * (matched as f64 / title_terms.len() as f64)
    }
}

fn run_fts_candidates(
    registry: Option<&PackRegistry>,
    library: Option<&LibraryDb>,
    raw_question: &str,
    query_terms: &[String],
    limit: usize,
) -> Vec<FederatedHit> {
    let primary_q = if query_terms.is_empty() {
        raw_question.to_owned()
    } else {
        query_terms.join(" ")
    };

    let primary_overlap = query_terms.len().min(MAX_FALLBACK_KEYWORDS) as f64;
    let mut hits = search_packs_and_local_excluding_keeper(registry, library, &primary_q, limit);
    for hit in &mut hits {
        hit.score += canonical_title_boost(&hit.title, query_terms) - primary_overlap * 1.25;
    }

    if hits.len() >= limit || query_terms.len() <= 1 {
        hits.sort_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.pack_id.cmp(&b.pack_id))
                .then_with(|| a.slug.cmp(&b.slug))
        });
        return hits;
    }

    // If strict AND matching across all keywords returned sparse results, run per-keyword
    // federated FTS5 queries and rank additional hits by keyword overlap + canonical title
    // match + normalized BM25 score.
    let mut seen: HashSet<(String, String)> = hits
        .iter()
        .map(|h| (h.pack_id.clone(), h.slug.clone()))
        .collect();

    let fallback_keywords = select_fallback_keywords(query_terms);
    let mut by_key: HashMap<(String, String), (usize, f64, FederatedHit)> = HashMap::new();
    for kw in fallback_keywords {
        let kw_hits = search_packs_and_local_excluding_keeper(registry, library, kw, limit);
        for hit in kw_hits {
            let key = (hit.pack_id.clone(), hit.slug.clone());
            if seen.contains(&key) {
                continue;
            }
            by_key
                .entry(key)
                .and_modify(|entry| {
                    entry.0 += 1;
                    entry.1 += hit.score;
                    if hit.score < entry.2.score {
                        entry.2 = hit.clone();
                    }
                })
                .or_insert((1, hit.score, hit));
        }
    }

    let mut extra: Vec<(usize, f64, FederatedHit)> = by_key
        .into_values()
        .map(|(overlap, agg_score, mut hit)| {
            let title_boost = canonical_title_boost(&hit.title, query_terms);
            let rank_score = hit.score + title_boost - (overlap as f64) * 1.25;
            hit.score = rank_score;
            let sort_key = agg_score + title_boost - (overlap as f64) * 1.25;
            (overlap, sort_key, hit)
        })
        .collect();
    extra.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| a.2.pack_id.cmp(&b.2.pack_id))
            .then_with(|| a.2.slug.cmp(&b.2.slug))
    });

    // When the strict multi-term query already returned hits, require fallback candidates
    // to match at least 2 query keywords so generic single-word hits (e.g. "build") do not
    // pollute the retrieved context and Sources drawer.
    let min_fallback_overlap = if hits.is_empty() { 1 } else { 2 };
    for (overlap, _, hit) in extra {
        if hits.len() >= limit {
            break;
        }
        if overlap < min_fallback_overlap {
            continue;
        }
        if seen.insert((hit.pack_id.clone(), hit.slug.clone())) {
            hits.push(hit);
        }
    }

    hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    hits
}

fn merge_local_fts_candidates(
    mut pack_hits: Vec<FederatedHit>,
    library: &LibraryDb,
    raw_question: &str,
    query_terms: &[String],
    limit: usize,
) -> Vec<FederatedHit> {
    let local_hits = run_fts_candidates(None, Some(library), raw_question, query_terms, limit);
    if local_hits.is_empty() {
        return pack_hits;
    }

    let mut seen: HashSet<(String, String)> = pack_hits
        .iter()
        .map(|h| (h.pack_id.clone(), h.slug.clone()))
        .collect();
    for hit in local_hits {
        if seen.insert((hit.pack_id.clone(), hit.slug.clone())) {
            pack_hits.push(hit);
        }
    }
    pack_hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    pack_hits.truncate(limit);
    pack_hits
}

fn select_fallback_keywords(query_terms: &[String]) -> Vec<&str> {
    let mut fallback_keywords: Vec<&str> = query_terms
        .iter()
        .map(String::as_str)
        .filter(|tok| tok.chars().count() >= 3)
        .collect();
    if fallback_keywords.is_empty() {
        fallback_keywords = query_terms.iter().map(String::as_str).collect();
    }
    // Prefer longer, more specific terms first while capping fan-out.
    fallback_keywords.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    fallback_keywords.truncate(MAX_FALLBACK_KEYWORDS);
    fallback_keywords
}

async fn fuse_with_vec_sidecars(
    registry: &PackRegistry,
    client: &KeeperClient,
    question: &str,
    bm25_hits: Vec<FederatedHit>,
    candidate_limit: usize,
) -> Vec<CandidateHit> {
    let reg_discover = registry.clone();
    let sidecar_pack_ids: Vec<String> = match tokio::task::spawn_blocking(move || {
        reg_discover
            .list_catalog()
            .into_iter()
            .filter_map(|entry| {
                let has_sidecar = entry.vec_sidecar_path.is_some()
                    || vec_sidecar::sidecar_path_for_pack(&entry.path).is_file();
                has_sidecar.then_some(entry.pack_id)
            })
            .collect()
    })
    .await
    {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "blocking sidecar discovery failed; falling back to pure FTS5 retrieval"
            );
            return bm25_hits
                .into_iter()
                .map(CandidateHit::from_federated)
                .collect();
        }
    };

    if sidecar_pack_ids.is_empty() {
        return bm25_hits
            .into_iter()
            .map(CandidateHit::from_federated)
            .collect();
    }

    let (embed_model_used, query_embedding) = match client.embed(&[question.to_owned()]).await {
        Ok((model_used, mut vecs)) => match vecs.pop() {
            Some(v) if !v.is_empty() => (model_used, v),
            _ => {
                return bm25_hits
                    .into_iter()
                    .map(CandidateHit::from_federated)
                    .collect();
            }
        },
        Err(err) => {
            tracing::warn!(
                error = %err,
                "embeddings request failed; falling back to pure FTS5 retrieval"
            );
            return bm25_hits
                .into_iter()
                .map(CandidateHit::from_federated)
                .collect();
        }
    };

    let fallback_hits = bm25_hits.clone();
    let reg_search = registry.clone();
    match tokio::task::spawn_blocking(move || {
        fuse_with_vec_sidecars_blocking(
            &reg_search,
            &sidecar_pack_ids,
            &embed_model_used,
            &query_embedding,
            bm25_hits,
            candidate_limit,
        )
    })
    .await
    {
        Ok(fused) => fused,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "blocking .perg-vec search task failed; falling back to pure FTS5 retrieval"
            );
            fallback_hits
                .into_iter()
                .map(CandidateHit::from_federated)
                .collect()
        }
    }
}

fn fuse_with_vec_sidecars_blocking(
    registry: &PackRegistry,
    sidecar_pack_ids: &[String],
    embed_model_used: &str,
    query_embedding: &[f32],
    bm25_hits: Vec<FederatedHit>,
    candidate_limit: usize,
) -> Vec<CandidateHit> {
    // Group BM25 hits by pack_id while preserving global BM25 rank for non-sidecar sources.
    let mut bm25_by_pack: HashMap<String, Vec<FederatedHit>> = HashMap::new();
    let mut bm25_global_rank: HashMap<(String, String), usize> = HashMap::new();
    for (idx, hit) in bm25_hits.iter().enumerate() {
        bm25_global_rank.insert((hit.pack_id.clone(), hit.slug.clone()), idx + 1);
        bm25_by_pack
            .entry(hit.pack_id.clone())
            .or_default()
            .push(hit.clone());
    }

    let mut fused_entries: Vec<(f64, CandidateHit)> = Vec::new();
    let mut hybrid_packs: HashSet<String> = HashSet::new();
    let raw_vec_limit = candidate_limit.saturating_mul(3);

    for pack_id in sidecar_pack_ids {
        let Some(reader) = registry.get_vec_sidecar(pack_id) else {
            continue;
        };

        if !reader.matches_model(embed_model_used) {
            tracing::warn!(
                pack_id = %pack_id,
                sidecar_model = %reader.model_name(),
                configured_embedding_model = %embed_model_used,
                "skipping .perg-vec sidecar due to embedding model mismatch; falling back to FTS5 for pack"
            );
            continue;
        }

        let Some(pack) = registry.get(pack_id) else {
            continue;
        };

        // Search a wider chunk window and deduplicate by `doc_id` preserving the
        // first/highest-ranked chunk order and its best-scoring chunk excerpt.
        let mut seen_vec_docs: HashSet<i64> = HashSet::new();
        let mut vec_ids: Vec<i64> = Vec::new();
        let mut vec_excerpt_by_doc_id: HashMap<i64, String> = HashMap::new();
        for hit in reader
            .search(query_embedding, raw_vec_limit)
            .into_iter()
            .filter(|h| h.score >= MIN_VEC_COSINE_SCORE)
        {
            if seen_vec_docs.insert(hit.doc_id) {
                vec_ids.push(hit.doc_id);
                vec_excerpt_by_doc_id.insert(hit.doc_id, hit.excerpt);
                if vec_ids.len() >= candidate_limit {
                    break;
                }
            }
        }

        if vec_ids.is_empty() {
            continue;
        }

        hybrid_packs.insert(pack.pack_id.clone());

        let pack_bm25 = bm25_by_pack.remove(&pack.pack_id).unwrap_or_default();
        let bm25_ids: Vec<i64> = pack_bm25.iter().map(|h| h.doc_id).collect();
        let mut bm25_by_doc_id: HashMap<i64, FederatedHit> =
            pack_bm25.into_iter().map(|h| (h.doc_id, h)).collect();

        let rrf_ranked = vec_sidecar::hybrid_rrf_scores(&bm25_ids, &vec_ids, RRF_K);

        // Identify semantic-only doc_ids that were not present in the BM25 hits.
        let missing_ids: Vec<i64> = rrf_ranked
            .iter()
            .map(|(doc_id, _)| *doc_id)
            .filter(|doc_id| !bm25_by_doc_id.contains_key(doc_id))
            .collect();
        let resolved_slugs = resolve_pack_slugs_by_doc_ids(&pack, &missing_ids);

        for (doc_id, rrf_score) in rrf_ranked {
            let vec_excerpt = vec_excerpt_by_doc_id
                .get(&doc_id)
                .filter(|s| !s.trim().is_empty())
                .cloned();

            if let Some(hit) = bm25_by_doc_id.remove(&doc_id) {
                let mut candidate = CandidateHit::from_federated(hit);
                candidate.vec_excerpt = vec_excerpt;
                fused_entries.push((rrf_score, candidate));
            } else if let Some(slug) = resolved_slugs.get(&doc_id)
                && let Ok(doc) = pack.reader.get_document_by_slug(slug)
            {
                let candidate = CandidateHit::from_pack_doc(&pack, doc, vec_excerpt);
                fused_entries.push((rrf_score, candidate));
            }
        }
    }

    if hybrid_packs.is_empty() {
        return bm25_hits
            .into_iter()
            .map(CandidateHit::from_federated)
            .collect();
    }

    // Preserve BM25 hits from packs without a `.perg-vec` sidecar and from local wiki/uploads
    // on the same RRF score scale (`1.0 / (k + global_rank)`).
    for hit in bm25_hits {
        if hybrid_packs.contains(&hit.pack_id) {
            continue;
        }
        let rank = bm25_global_rank
            .get(&(hit.pack_id.clone(), hit.slug.clone()))
            .copied()
            .unwrap_or(candidate_limit + 1);
        let rrf_score = 1.0 / (RRF_K + rank as f64);
        fused_entries.push((rrf_score, CandidateHit::from_federated(hit)));
    }

    fused_entries.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.bm25_score.total_cmp(&b.1.bm25_score))
            .then_with(|| a.1.pack_id.cmp(&b.1.pack_id))
            .then_with(|| a.1.slug.cmp(&b.1.slug))
    });

    fused_entries.truncate(candidate_limit);
    fused_entries.into_iter().map(|(_, c)| c).collect()
}

fn resolve_pack_slugs_by_doc_ids(pack: &MountedPack, doc_ids: &[i64]) -> HashMap<i64, String> {
    let mut slugs = HashMap::new();
    if doc_ids.is_empty() {
        return slugs;
    }

    let Ok(conn) = schema::open_readonly(&pack.path, 256) else {
        return slugs;
    };
    let Ok(mut stmt) = conn.prepare("SELECT slug FROM documents WHERE doc_id = ?1") else {
        return slugs;
    };

    for &doc_id in doc_ids {
        if let Ok(slug) = stmt.query_row([doc_id], |row| row.get::<_, String>(0)) {
            slugs.insert(doc_id, slug);
        }
    }
    slugs
}

fn enrich_multi_hop(
    registry: &PackRegistry,
    candidates: &mut Vec<CandidateHit>,
    max_passages: usize,
) {
    if max_passages == 0 || registry.pack_count() <= 1 {
        return;
    }

    let Some(seed) = candidates
        .iter()
        .find(|c| c.pack_id != "wiki" && c.pack_id != "uploads")
        .cloned()
    else {
        return;
    };

    let Some(pack) = registry.get(&seed.pack_id) else {
        return;
    };
    let Ok(doc) = pack.reader.get_document_by_slug(&seed.slug) else {
        return;
    };
    let taxa = pack
        .reader
        .list_document_taxa(doc.doc_id)
        .unwrap_or_default();

    let top_window = candidates.len().min(max_passages);
    let top_packs: HashSet<&str> = candidates[..top_window]
        .iter()
        .filter(|c| c.pack_id != "wiki" && c.pack_id != "uploads")
        .map(|c| c.pack_id.as_str())
        .collect();

    let (needed, replace_tail) = if candidates.len() < max_passages {
        (max_passages - candidates.len(), false)
    } else if top_packs.len() <= 1 {
        (2.min(max_passages / 2), true)
    } else {
        return;
    };

    if needed == 0 {
        return;
    }

    let related =
        find_related_across_packs_in_registry(registry, &seed.pack_id, &doc, &taxa, needed);
    let mut seen: HashSet<(String, String)> = candidates[..top_window]
        .iter()
        .map(|c| (c.pack_id.clone(), c.slug.clone()))
        .collect();

    let mut fresh: Vec<CandidateHit> = Vec::new();
    for hit in related {
        if fresh.len() >= needed {
            break;
        }
        if seen.insert((hit.pack_id.clone(), hit.slug.clone())) {
            fresh.push(CandidateHit::from_federated(hit));
        }
    }

    if fresh.is_empty() {
        return;
    }

    if replace_tail {
        let keep = max_passages.saturating_sub(fresh.len());
        candidates.truncate(keep);
        candidates.extend(fresh);
    } else {
        candidates.extend(fresh);
    }
}

fn find_related_across_packs_in_registry(
    registry: &PackRegistry,
    current_pack_id: &str,
    doc: &DocumentRecord,
    taxa: &[String],
    limit: usize,
) -> Vec<FederatedHit> {
    if limit == 0 {
        return Vec::new();
    }

    let other_ids: Vec<String> = registry
        .list_catalog()
        .into_iter()
        .filter(|e| e.pack_id != current_pack_id)
        .map(|e| e.pack_id)
        .collect();
    if other_ids.is_empty() {
        return Vec::new();
    }

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut hits: Vec<FederatedHit> = Vec::new();

    let fts_query = build_multi_hop_fts_query(&doc.title);
    if !fts_query.is_empty() {
        for pack_id in &other_ids {
            let Some(pack) = registry.get(pack_id) else {
                continue;
            };
            if let Ok(pack_hits) = pack.reader.search_fts(&fts_query, limit) {
                for hit in pack_hits {
                    if seen.insert((pack.pack_id.clone(), hit.slug.clone())) {
                        hits.push(federated_hit_from_pack(&pack, hit));
                    }
                }
            }
        }
        hits.sort_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.pack_id.cmp(&b.pack_id))
                .then_with(|| a.slug.cmp(&b.slug))
        });
    }

    if hits.len() < limit && !taxa.is_empty() {
        'taxon_loop: for taxon in taxa {
            for pack_id in &other_ids {
                let Some(pack) = registry.get(pack_id) else {
                    continue;
                };
                if let Ok(related_docs) = pack.reader.list_documents_by_taxon(taxon, limit, 0) {
                    for related_doc in related_docs {
                        if seen.insert((pack.pack_id.clone(), related_doc.slug.clone())) {
                            hits.push(federated_hit_from_doc(&pack, related_doc, 0.0));
                            if hits.len() >= limit {
                                break 'taxon_loop;
                            }
                        }
                    }
                }
            }
        }
    }

    hits.truncate(limit);
    hits
}

fn build_multi_hop_fts_query(title: &str) -> String {
    let mut seen = HashSet::new();
    let mut quoted = Vec::new();
    for tok in title.split(|c: char| !c.is_alphanumeric()) {
        if tok.chars().count() >= MULTI_HOP_MIN_KEYWORD_CHARS {
            let lower = tok.to_lowercase();
            if seen.insert(lower) {
                quoted.push(format!("\"{tok}\""));
            }
        }
    }
    quoted.join(" OR ")
}

fn materialize_local_passage(
    library: &LibraryDb,
    candidate: &CandidateHit,
    query_terms: &[String],
    max_words: usize,
    index: usize,
) -> Option<RetrievedPassage> {
    if candidate.pack_id == "wiki" {
        let wiki = library.get_wiki_article(&candidate.slug).ok().flatten()?;
        let plain = if !wiki.body_html.trim().is_empty() {
            strip_html_to_text(&wiki.body_html)
        } else {
            strip_markdown_to_text(&wiki.revision.body_md)
        };
        let fallback = if plain.is_empty() {
            wiki.article.summary.clone()
        } else {
            plain
        };
        let excerpt = extract_relevant_excerpt(&fallback, query_terms, max_words);
        return Some(RetrievedPassage {
            index,
            pack_id: candidate.pack_id.clone(),
            pack_title: candidate.pack_title.clone(),
            slug: candidate.slug.clone(),
            title: wiki.article.title,
            href: candidate.href.clone(),
            excerpt,
            taxa: wiki.article.taxonomy,
        });
    }

    let upload_id = candidate
        .href
        .strip_prefix("/uploads/")
        .unwrap_or(&candidate.slug);
    let upload = library.get_upload(upload_id).ok().flatten()?;
    let plain = if !upload.extracted_text.trim().is_empty() {
        collapse_whitespace(&upload.extracted_text)
    } else {
        strip_html_to_text(&upload.body_html)
    };
    let excerpt = extract_relevant_excerpt(&plain, query_terms, max_words);
    Some(RetrievedPassage {
        index,
        pack_id: candidate.pack_id.clone(),
        pack_title: candidate.pack_title.clone(),
        slug: candidate.slug.clone(),
        title: upload.title,
        href: candidate.href.clone(),
        excerpt,
        taxa: upload.taxonomy,
    })
}

fn materialize_pack_passage(
    pack: &MountedPack,
    candidate: &CandidateHit,
    query_terms: &[String],
    max_words: usize,
    index: usize,
) -> Option<RetrievedPassage> {
    let doc = pack.reader.get_document_by_slug(&candidate.slug).ok()?;
    let taxa = pack
        .reader
        .list_document_taxa(doc.doc_id)
        .unwrap_or_default();

    let body_text = match pack.reader.read_document_body(&doc) {
        Ok(raw) if !raw.is_empty() => {
            let decoded = String::from_utf8_lossy(&raw);
            let plain = match doc.content_format {
                ContentFormat::Html => strip_html_to_text(&decoded),
                ContentFormat::Markdown => strip_markdown_to_text(&decoded),
                ContentFormat::PdfRef | ContentFormat::VideoRef => collapse_whitespace(&decoded),
            };
            strip_inline_reference_markers(&plain)
        }
        _ => String::new(),
    };

    let excerpt = if !body_text.is_empty() {
        let (primary_excerpt, hits, truncated) =
            extract_relevant_excerpt_with_hits(&body_text, query_terms, max_words);
        if hits > 0 || !truncated {
            primary_excerpt
        } else if let Some(ref vec_ex) = candidate.vec_excerpt {
            let anchor_terms = extract_query_terms(vec_ex);
            let (anchored_excerpt, anchor_hits, _) =
                extract_relevant_excerpt_with_hits(&body_text, &anchor_terms, max_words);
            if anchor_hits > 0 {
                anchored_excerpt
            } else {
                let fallback_vec = cap_words(&collapse_whitespace(vec_ex), max_words);
                if fallback_vec.is_empty() {
                    primary_excerpt
                } else {
                    fallback_vec
                }
            }
        } else {
            primary_excerpt
        }
    } else {
        let fallback_text = if let Some(ref vec_ex) = candidate.vec_excerpt {
            collapse_whitespace(vec_ex)
        } else if let Some(ref summary) = doc.summary {
            collapse_whitespace(summary)
        } else if let Some(ref summary) = candidate.summary {
            collapse_whitespace(summary)
        } else {
            doc.title.clone()
        };
        extract_relevant_excerpt(&fallback_text, query_terms, max_words)
    };

    Some(RetrievedPassage {
        index,
        pack_id: candidate.pack_id.clone(),
        pack_title: candidate.pack_title.clone(),
        slug: doc.slug,
        title: doc.title,
        href: candidate.href.clone(),
        excerpt: strip_inline_reference_markers(&excerpt),
        taxa,
    })
}

/// Removes Wikipedia/reference-style inline footnote brackets such as `[1]`, `[12]`,
/// `[a]`, `[note 1]`, `[edit]`, or `[citation needed]` from retrieved source excerpts so
/// they cannot collide with Keeper's own `[1]`–`[N]` source citation numbers.
fn strip_inline_reference_markers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_rel) = text[i + 1..].find(']') {
                let inner = text[i + 1..i + 1 + close_rel].trim();
                let is_numeric_ref =
                    !inner.is_empty() && inner.len() <= 4 && inner.bytes().all(|b| b.is_ascii_digit());
                let is_letter_ref =
                    inner.len() == 1 && inner.bytes().all(|b| b.is_ascii_lowercase());
                let lower = inner.to_ascii_lowercase();
                let is_wiki_tag = matches!(
                    lower.as_str(),
                    "edit" | "citation needed" | "clarification needed" | "needs update" | "better source needed"
                ) || lower.starts_with("note ")
                    || lower.starts_with("nb ");

                if is_numeric_ref || is_letter_ref || is_wiki_tag {
                    i += close_rel + 2;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    collapse_whitespace(&out)
}

/// Strips HTML tags, comments, and `<script>`/`<style>` blocks, and decodes common HTML
/// entities into clean text while preserving bare `<` comparisons (e.g. `< 5 mg`).
fn strip_html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &html[i..];

            // HTML comments: `<!-- ... -->`
            if let Some(after_comment_open) = rest.strip_prefix("<!--") {
                if let Some(end_rel) = after_comment_open.find("-->") {
                    i += 4 + end_rel + 3;
                    out.push(' ');
                    continue;
                }
                break;
            }

            // Treat bare `<` not starting a tag/declaration/processing instruction as literal text.
            let Some(&next_byte) = bytes.get(i + 1) else {
                out.push('<');
                break;
            };
            if !(next_byte.is_ascii_alphabetic() || matches!(next_byte, b'/' | b'!' | b'?')) {
                out.push('<');
                i += 1;
                continue;
            }

            // `<script ...> ... </script>` and `<style ...> ... </style>` with tag-name boundaries.
            if let Some(skip_len) = try_skip_raw_text_element(rest, "script")
                .or_else(|| try_skip_raw_text_element(rest, "style"))
            {
                i += skip_len;
                out.push(' ');
                continue;
            }

            // General HTML tag, respecting quoted attribute values containing `>`.
            if let Some(tag_end) = find_tag_end(rest) {
                i += tag_end;
                out.push(' ');
                continue;
            }
            // Unclosed tag: drop remaining fragment.
            break;
        }

        let next_lt = html[i..].find('<').map_or(bytes.len(), |off| i + off);
        let segment = &html[i..next_lt];
        decode_html_entities_into(segment, &mut out);
        i = next_lt;
    }

    collapse_whitespace(&out)
}

fn strip_markdown_to_text(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    let parser = Parser::new_ext(md, options);
    let mut out = String::with_capacity(md.len());

    for event in parser {
        match event {
            Event::Text(text) | Event::Code(text) => {
                out.push_str(&text);
                out.push(' ');
            }
            Event::SoftBreak | Event::HardBreak | Event::Rule => out.push(' '),
            Event::Html(raw) | Event::InlineHtml(raw) => {
                let stripped = strip_html_to_text(&raw);
                if !stripped.is_empty() {
                    out.push_str(&stripped);
                    out.push(' ');
                }
            }
            _ => {}
        }
    }

    collapse_whitespace(&out)
}

/// If `rest` begins with `<{tag_name}` followed by a valid tag-name boundary (`>`, `/`, or ASCII
/// whitespace), returns the number of bytes to skip through its matching `</{tag_name} ...>` end
/// tag (or through the end of `rest` if unclosed).
fn try_skip_raw_text_element(rest: &str, tag_name: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let after_lt = &rest[1..];
    if !starts_with_ignore_ascii_case(after_lt, tag_name) {
        return None;
    }
    let boundary_idx = 1 + tag_name.len();
    let &boundary = bytes.get(boundary_idx)?;
    if !(boundary == b'>' || boundary == b'/' || boundary.is_ascii_whitespace()) {
        return None;
    }

    let Some(open_end) = find_tag_end(rest) else {
        return Some(rest.len());
    };

    // Handle self-closing form like `<script src="x.js" />`.
    let before_gt = rest[..open_end - 1].trim_end();
    if before_gt.ends_with('/') {
        return Some(open_end);
    }

    if let Some(close_rel_end) = find_closing_raw_tag_end(&rest[open_end..], tag_name) {
        Some(open_end + close_rel_end)
    } else {
        Some(rest.len())
    }
}

/// Finds the byte offset just past `>` for an HTML tag starting at `rest[0] == '<'`,
/// ignoring `>` characters that appear inside single- or double-quoted attribute values.
fn find_tag_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut quote: Option<u8> = None;
    let mut j = 1;
    while j < bytes.len() {
        let b = bytes[j];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Finds the byte offset just past a matching `</{tag_name} ...>` closing tag,
/// allowing optional ASCII whitespace before `>`.
fn find_closing_raw_tag_end(rest: &str, tag_name: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut search = 0;
    while let Some(rel) = rest[search..].find("</") {
        let pos = search + rel;
        let name_start = pos + 2;
        if starts_with_ignore_ascii_case(&rest[name_start..], tag_name) {
            let mut cursor = name_start + tag_name.len();
            if bytes
                .get(cursor)
                .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
            {
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if bytes.get(cursor) == Some(&b'>') {
                    return Some(cursor + 1);
                }
            }
        }
        search = name_start;
    }
    None
}

fn decode_html_entities_into(input: &str, out: &mut String) {
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';').filter(|&pos| pos <= 10) {
            let entity = &after_amp[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push(decoded);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        _ if entity.starts_with('#') => {
            let num_str = &entity[1..];
            let code = if let Some(hex) = num_str
                .strip_prefix('x')
                .or_else(|| num_str.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num_str.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
        _ => None,
    }
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, word) in input.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Extracts the most query-relevant contiguous window of at most `max_words` words.
fn extract_relevant_excerpt(text: &str, query_terms: &[String], max_words: usize) -> String {
    extract_relevant_excerpt_with_hits(text, query_terms, max_words).0
}

/// Extracts a focused excerpt of at most `max_words` words and returns
/// `(excerpt, best_focal_hit_count, was_truncated)`.
fn extract_relevant_excerpt_with_hits(
    text: &str,
    query_terms: &[String],
    max_words: usize,
) -> (String, usize, bool) {
    if max_words == 0 {
        return (String::new(), 0, !text.trim().is_empty());
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= max_words {
        let hits = if query_terms.is_empty() {
            0
        } else {
            words
                .iter()
                .filter(|w| word_matches_any_term(w, query_terms))
                .count()
        };
        let capped = cap_words(&words.join(" "), max_words);
        let was_capped = capped.len() < text.trim().len();
        return (capped, hits, was_capped);
    }

    if query_terms.is_empty() {
        return (cap_words(&words[..max_words].join(" "), max_words), 0, true);
    }

    let match_flags: Vec<bool> = words
        .iter()
        .map(|w| word_matches_any_term(w, query_terms))
        .collect();

    // Find the densest focal sub-window (~40 words) to center the excerpt around.
    let focal_len = max_words.min(40);
    let mut current_hits: usize = match_flags[..focal_len].iter().filter(|&&m| m).count();
    let mut best_hits = current_hits;
    let mut best_focal_start = 0usize;

    for end in focal_len..match_flags.len() {
        if match_flags[end] {
            current_hits += 1;
        }
        if match_flags[end - focal_len] {
            current_hits -= 1;
        }
        if current_hits > best_hits {
            best_hits = current_hits;
            best_focal_start = end + 1 - focal_len;
        }
    }

    let start = if best_hits == 0 {
        0
    } else {
        let lead_in = max_words / 4;
        best_focal_start
            .saturating_sub(lead_in)
            .min(words.len() - max_words)
    };
    let end = (start + max_words).min(words.len());

    (
        cap_words(&words[start..end].join(" "), max_words),
        best_hits,
        true,
    )
}

fn word_matches_any_term(word: &str, terms: &[String]) -> bool {
    let norm: String = word
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if norm.is_empty() {
        return false;
    }
    terms.iter().any(|term| {
        norm == *term
            || (term.len() >= 4 && norm.starts_with(term.as_str()))
            || (norm.len() >= 4 && term.starts_with(norm.as_str()))
    })
}

/// Caps `text` to at most `max_words` whitespace-separated tokens while also bounding
/// individual whitespace-free tokens (`MAX_SINGLE_TOKEN_CHARS`) and total character
/// length (`max_words * MAX_CHARS_PER_WORD`) so base64 blobs or unsegmented text
/// cannot blow past LLM context windows.
fn cap_words(text: &str, max_words: usize) -> String {
    if max_words == 0 {
        return String::new();
    }
    let max_total_chars = max_words.saturating_mul(MAX_CHARS_PER_WORD);
    let mut out = String::new();
    let mut total_chars = 0usize;

    for (idx, word) in text.split_whitespace().take(max_words).enumerate() {
        let sep_len = usize::from(idx > 0);
        if total_chars.saturating_add(sep_len) >= max_total_chars {
            break;
        }
        let budget_left = max_total_chars - total_chars - sep_len;
        let tok_limit = MAX_SINGLE_TOKEN_CHARS.min(budget_left);
        if tok_limit == 0 {
            break;
        }
        if idx > 0 {
            out.push(' ');
            total_chars += 1;
        }
        for ch in word.chars().take(tok_limit) {
            out.push(ch);
            total_chars += 1;
        }
    }
    out
}

fn truncate_chars_on_word_boundary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut cut_byte = text.len();
    for (count, (byte_idx, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            cut_byte = byte_idx;
            break;
        }
    }
    let prefix = &text[..cut_byte];
    if let Some(last_space) = prefix.rfind(char::is_whitespace)
        && last_space > prefix.len() / 2
    {
        return prefix[..last_space].trim_end().to_owned();
    }
    prefix.trim_end().to_owned()
}

fn tokenize_lower(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn contains_bounded_phrase(haystack_lower: &str, phrase_lower: &str) -> bool {
    let mut search_from = 0;
    while let Some(pos) = haystack_lower[search_from..].find(phrase_lower) {
        let abs_start = search_from + pos;
        let abs_end = abs_start + phrase_lower.len();

        let left_ok = haystack_lower[..abs_start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = haystack_lower[abs_end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());

        if left_ok && right_ok {
            return true;
        }
        search_from = abs_start + 1;
        while !haystack_lower.is_char_boundary(search_from) {
            search_from += 1;
        }
    }
    false
}

fn extract_query_terms(question: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut filtered = Vec::new();
    let mut all_tokens = Vec::new();

    for tok in tokenize_lower(question) {
        if !all_tokens.contains(&tok) {
            all_tokens.push(tok.clone());
        }
        if !is_stopword(&tok) && seen.insert(tok.clone()) {
            filtered.push(tok);
        }
    }

    if filtered.is_empty() {
        all_tokens
    } else {
        filtered
    }
}

fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "a" | "about"
            | "after"
            | "again"
            | "all"
            | "am"
            | "an"
            | "and"
            | "any"
            | "are"
            | "as"
            | "at"
            | "be"
            | "been"
            | "before"
            | "being"
            | "between"
            | "both"
            | "but"
            | "by"
            | "can"
            | "could"
            | "describe"
            | "did"
            | "do"
            | "does"
            | "doing"
            | "during"
            | "explain"
            | "for"
            | "from"
            | "get"
            | "give"
            | "had"
            | "has"
            | "have"
            | "he"
            | "her"
            | "here"
            | "him"
            | "his"
            | "how"
            | "i"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "just"
            | "make"
            | "may"
            | "me"
            | "might"
            | "more"
            | "most"
            | "must"
            | "my"
            | "need"
            | "no"
            | "not"
            | "of"
            | "on"
            | "once"
            | "or"
            | "our"
            | "out"
            | "please"
            | "shall"
            | "she"
            | "should"
            | "so"
            | "some"
            | "tell"
            | "than"
            | "that"
            | "the"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "those"
            | "through"
            | "to"
            | "too"
            | "under"
            | "up"
            | "use"
            | "using"
            | "very"
            | "want"
            | "was"
            | "we"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "whom"
            | "why"
            | "will"
            | "with"
            | "would"
            | "you"
            | "your"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};
    use pergamon_core::config::{Config, HardwareProfile};
    use pergamon_core::pack::types::{DocumentInput, MediaTier, PackMetaInput};
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use pergamon_core::vec_sidecar::VecSidecarWriter;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_rag_{name}_{pid}_{seq}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct TestDoc<'a> {
        slug: &'a str,
        title: &'a str,
        html_body: &'a str,
        plain_text: &'a str,
        taxa: &'a [&'a str],
    }

    fn write_test_pack(path: &Path, pack_id: &str, pack_title: &str, docs: Vec<TestDoc<'_>>) {
        let meta = PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: pack_title.to_owned(),
            description: "RAG test pack".to_owned(),
            source_url: "https://example.org/rag-test".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 4096,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };
        let mut writer = PackWriter::create(path, meta, config).expect("create writer");
        for doc in docs {
            writer.add_document(DocumentInput {
                slug: doc.slug.to_owned(),
                parent_slug: None,
                doc_type: DocType::Manual,
                title: doc.title.to_owned(),
                subtitle: None,
                author: Some("Archivist".to_owned()),
                published_year: Some(2026),
                language: "en".to_owned(),
                summary: Some(format!("Summary for {}", doc.title)),
                content_format: ContentFormat::Html,
                body: doc.html_body.as_bytes().to_vec(),
                plain_text: doc.plain_text.to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: doc.plain_text.split_whitespace().count() as u64,
                taxonomy: doc.taxa.iter().map(|s| (*s).to_owned()).collect(),
            });
        }
        writer.finish().expect("finish pack");
    }

    fn build_registry(packs_dir: &Path) -> PackRegistry {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = packs_dir.to_path_buf();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);
        PackRegistry::new(&cfg).expect("create registry")
    }

    fn keeper_client_for(endpoint: &str, tier: KeeperTier) -> KeeperClient {
        keeper_client_with_embed(endpoint, tier, None)
    }

    fn keeper_client_with_embed(
        endpoint: &str,
        tier: KeeperTier,
        embedding_model: Option<&str>,
    ) -> KeeperClient {
        let mut cfg = Config {
            profile: HardwareProfile::Desktop,
            ..Config::default()
        };
        cfg.keeper.enabled = true;
        cfg.keeper.tier = Some(tier);
        cfg.keeper.endpoint = Some(endpoint.to_owned());
        cfg.keeper.model = Some("qwen2.5:7b".to_owned());
        cfg.keeper.embedding_model = embedding_model.map(str::to_owned);
        cfg.keeper.timeout_secs = 5;
        KeeperClient::from_config(&cfg)
    }

    #[test]
    fn budget_for_tier_matches_spec_and_tier1_prompt_fits_1024_tokens() {
        let t0 = budget_for_tier(KeeperTier::Tier0);
        assert_eq!(t0.max_passages, 0);
        assert_eq!(t0.max_output_tokens, 0);
        assert!(!t0.use_hybrid_vec);
        assert!(!t0.use_multi_hop);

        let t1 = budget_for_tier(KeeperTier::Tier1);
        assert_eq!(t1.max_passages, 1);
        assert_eq!(t1.max_words_per_passage, 200);
        assert_eq!(t1.max_output_tokens, 192);
        assert!(!t1.use_hybrid_vec);
        assert!(!t1.use_multi_hop);

        let t2 = budget_for_tier(KeeperTier::Tier2);
        assert_eq!(t2.max_passages, 4);
        assert_eq!(t2.max_words_per_passage, 280);
        assert_eq!(t2.max_output_tokens, 512);
        assert!(!t2.use_hybrid_vec);
        assert!(!t2.use_multi_hop);

        let t3 = budget_for_tier(KeeperTier::Tier3);
        assert_eq!(t3.max_passages, 6);
        assert_eq!(t3.max_words_per_passage, 400);
        assert_eq!(t3.max_output_tokens, 1024);
        assert!(t3.use_hybrid_vec);
        assert!(t3.use_multi_hop);

        let t4 = budget_for_tier(KeeperTier::Tier4);
        assert_eq!(t4.max_passages, 8);
        assert_eq!(t4.max_words_per_passage, 500);
        assert_eq!(t4.max_output_tokens, 1536);
        assert!(t4.use_hybrid_vec);
        assert!(t4.use_multi_hop);

        // Even if multiple oversized passages are supplied to `build_grounded_messages` on Tier1,
        // it must cap to 1 passage / 200 words and keep total prompt strictly under 1024 tokens (~3500 chars).
        let huge_excerpt = "purification ".repeat(600);
        let passages = vec![
            RetrievedPassage {
                index: 1,
                pack_id: "water".to_owned(),
                pack_title: "Water Survival Guide".to_owned(),
                slug: "boiling".to_owned(),
                title: "Boiling Water Safely".to_owned(),
                href: "/read/water/boiling".to_owned(),
                excerpt: huge_excerpt.clone(),
                taxa: vec!["water".to_owned()],
            },
            RetrievedPassage {
                index: 2,
                pack_id: "water".to_owned(),
                pack_title: "Water Survival Guide".to_owned(),
                slug: "filtration".to_owned(),
                title: "Biosand Filtration".to_owned(),
                href: "/read/water/filtration".to_owned(),
                excerpt: huge_excerpt,
                taxa: vec!["water".to_owned()],
            },
        ];

        let messages = build_grounded_messages(
            "How long should I boil water for safe drinking?",
            &passages,
            KeeperTier::Tier1,
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert!(messages[1].content.contains("[1]"));
        assert!(!messages[1].content.contains("[2]"));

        let total_chars: usize = messages.iter().map(|m| m.content.len()).sum();
        assert!(
            total_chars <= 1250,
            "Tier 1 prompt too large ({total_chars} chars; must fit a 512-token context with 192 output tokens)"
        );
        let approx_tokens = total_chars / 4;
        assert!(
            approx_tokens + t1.max_output_tokens as usize <= 512,
            "Tier 1 estimated prompt ({approx_tokens}) + output ({}) must fit within 512 tokens",
            t1.max_output_tokens
        );

        // Verify Tier 3/4 prompt standardizes on [1]/[2] and does NOT mention `[Pack: Title]`.
        let t3_msgs = build_grounded_messages("How to boil water?", &passages, KeeperTier::Tier3);
        assert!(t3_msgs[0].content.contains("[1]"));
        assert!(!t3_msgs[0].content.contains("[Pack: Title]"));

        // Verify `cap_words` bounds massive whitespace-free tokens (e.g. base64 blobs).
        let blob = "A".repeat(10_000);
        let capped = cap_words(&blob, 200);
        assert!(
            capped.chars().count() <= MAX_SINGLE_TOKEN_CHARS,
            "whitespace-free token must be capped, got {} chars",
            capped.chars().count()
        );
    }

    #[test]
    fn detect_safety_banner_covers_all_high_stakes_domains_and_ignores_benign_queries() {
        // Question keyword triggers.
        let med_q =
            detect_safety_banner("What is the pediatric antibiotic dosage for sepsis?", &[])
                .expect("medical question must trigger banner");
        assert_eq!(med_q.domain, "medicine");
        assert!(med_q.message.contains("primary manual"));

        let trauma_q = detect_safety_banner("How do I stop severe arterial bleeding?", &[])
            .expect("bleeding question must trigger banner");
        assert_eq!(trauma_q.domain, "medicine");

        let chem_q = detect_safety_banner("Can I mix chlorine bleach with ammonia?", &[])
            .expect("chemistry question must trigger banner");
        assert_eq!(chem_q.domain, "chemistry");

        let elec_q = detect_safety_banner("How should I wire a 240V mains breaker panel?", &[])
            .expect("electrical question must trigger banner");
        assert_eq!(elec_q.domain, "electrical");

        let struct_q = detect_safety_banner("How do I inspect a load-bearing roof truss?", &[])
            .expect("structural question must trigger banner");
        assert_eq!(struct_q.domain, "structural");

        // Passage taxonomy triggers even when the question phrasing is neutral.
        let passage_with_taxon = |taxon: &str| {
            vec![RetrievedPassage {
                index: 1,
                pack_id: "ref".to_owned(),
                pack_title: "Reference".to_owned(),
                slug: "doc".to_owned(),
                title: "Guide".to_owned(),
                href: "/read/ref/doc".to_owned(),
                excerpt: "Overview.".to_owned(),
                taxa: vec![taxon.to_owned()],
            }]
        };

        assert_eq!(
            detect_safety_banner(
                "Explain chapter 4",
                &passage_with_taxon("medicine/midwifery")
            )
            .expect("medicine taxon")
            .domain,
            "medicine"
        );
        assert_eq!(
            detect_safety_banner(
                "Explain chapter 4",
                &passage_with_taxon("science/chemistry")
            )
            .expect("chemistry taxon")
            .domain,
            "chemistry"
        );
        assert_eq!(
            detect_safety_banner(
                "Explain chapter 4",
                &passage_with_taxon("engineering/electrical")
            )
            .expect("electrical taxon")
            .domain,
            "electrical"
        );
        assert_eq!(
            detect_safety_banner(
                "Explain chapter 4",
                &passage_with_taxon("engineering/structural")
            )
            .expect("structural taxon")
            .domain,
            "structural"
        );

        // Benign history/literature queries (including substrings like "remains" / "placid") must return None.
        let benign_passages = passage_with_taxon("history/ancient");
        assert!(
            detect_safety_banner(
                "What remains of the ancient Library of Alexandria?",
                &benign_passages
            )
            .is_none()
        );
        assert!(
            detect_safety_banner(
                "Summarize the placid opening chapters of Homer's Odyssey.",
                &benign_passages
            )
            .is_none()
        );
    }

    #[derive(Clone, Default)]
    struct MockLlmState {
        chat_calls: Arc<AtomicUsize>,
        embed_calls: Arc<AtomicUsize>,
    }

    #[tokio::test]
    async fn ask_keeper_grounded_with_safety_banner_and_no_hallucination_on_miss() {
        let guard = TempDirGuard::new("ask_keeper");
        write_test_pack(
            &guard.path.join("medical.perg"),
            "med-pack",
            "Field Medical Manual",
            vec![TestDoc {
                slug: "bleeding-control",
                title: "Severe Bleeding and Tourniquet Control",
                html_body: "<article><script>alert(1)</script><h1>Bleeding Control</h1>\
                    <p>Apply firm direct pressure &amp; pack the wound with clean gauze. \
                    If limb bleeding is life-threatening, apply a windlass tourniquet two inches \
                    above the wound and record the time.</p></article>",
                plain_text: "Apply firm direct pressure and pack the wound with clean gauze. \
                    If limb bleeding is life-threatening, apply a windlass tourniquet two inches \
                    above the wound and record the time.",
                taxa: &["medicine/trauma"],
            }],
        );

        let registry = build_registry(&guard.path);
        let library = LibraryDb::open_in_memory().expect("open library");

        let state = MockLlmState::default();

        async fn chat(State(st): State<MockLlmState>, Json(req): Json<Value>) -> Response {
            st.chat_calls.fetch_add(1, Ordering::SeqCst);
            let is_stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let messages = req
                .get("messages")
                .and_then(Value::as_array)
                .expect("messages array");
            assert_eq!(messages.len(), 2);
            let user_msg = messages[1]
                .get("content")
                .and_then(Value::as_str)
                .expect("user message");
            assert!(
                user_msg.contains("windlass tourniquet"),
                "prompt must include decompressed passage body"
            );
            assert!(
                !user_msg.contains("<script>") && !user_msg.contains("alert(1)"),
                "HTML tags and script contents must be stripped cleanly"
            );

            if is_stream {
                let sse = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Apply firm pressure \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"and a tourniquet [1].\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
                    .into_response();
            }

            Json(json!({
                "model": "qwen2.5:7b",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Apply firm direct pressure and use a windlass tourniquet if limb bleeding is life-threatening [1]."
                    }
                }]
            }))
            .into_response()
        }

        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let client = keeper_client_for(&endpoint, KeeperTier::Tier2);

        // 1. Matching high-stakes medical query -> grounded answer + passage + safety banner.
        let answer = ask_keeper(
            &registry,
            &library,
            &client,
            "How do I stop severe limb bleeding with a tourniquet?",
        )
        .await
        .expect("grounded ask_keeper");

        assert!(answer.grounded);
        assert_eq!(answer.tier, KeeperTier::Tier2);
        assert_eq!(answer.model, "qwen2.5:7b");
        assert!(answer.answer.contains("[1]"));
        assert_eq!(answer.passages.len(), 1);
        assert_eq!(answer.passages[0].index, 1);
        assert_eq!(answer.passages[0].pack_id, "med-pack");
        assert_eq!(answer.passages[0].slug, "bleeding-control");
        assert!(
            answer.passages[0]
                .excerpt
                .contains("direct pressure & pack")
        );
        let banner = answer.safety_banner.expect("medical safety banner");
        assert_eq!(banner.domain, "medicine");
        assert_eq!(state.chat_calls.load(Ordering::SeqCst), 1);

        // 2. Streaming grounded query works identically.
        let (stream_passages, stream_banner, mut rx) = ask_keeper_stream(
            &registry,
            &library,
            &client,
            "How do I stop severe limb bleeding with a tourniquet?",
        )
        .await
        .expect("grounded ask_keeper_stream");
        assert_eq!(stream_passages.len(), 1);
        assert_eq!(stream_banner.expect("stream banner").domain, "medicine");
        let mut streamed = String::new();
        while let Some(chunk) = rx.recv().await {
            streamed.push_str(&chunk.expect("stream delta"));
        }
        assert_eq!(streamed, "Apply firm pressure and a tourniquet [1].");
        assert_eq!(state.chat_calls.load(Ordering::SeqCst), 2);

        // 3. Query with zero matching docs -> returns grounded == false WITHOUT calling LLM!
        let miss = ask_keeper(
            &registry,
            &library,
            &client,
            "Explain quantum chromodynamics on Neptune",
        )
        .await
        .expect("miss should not error");
        assert!(!miss.grounded);
        assert!(miss.passages.is_empty());
        assert_eq!(miss.answer, NO_SOURCES_MESSAGE);
        assert_eq!(
            state.chat_calls.load(Ordering::SeqCst),
            2,
            "LLM must NOT be called when zero sources match"
        );

        // 4. Streaming miss also sends NO_SOURCES_MESSAGE without calling LLM.
        let (miss_passages, _miss_banner, mut miss_rx) = ask_keeper_stream(
            &registry,
            &library,
            &client,
            "Explain quantum chromodynamics on Neptune",
        )
        .await
        .expect("stream miss should not error");
        assert!(miss_passages.is_empty());
        let first_msg = miss_rx
            .recv()
            .await
            .expect("explicit no-source message")
            .expect("ok message");
        assert_eq!(first_msg, NO_SOURCES_MESSAGE);
        assert!(miss_rx.recv().await.is_none());
        assert_eq!(state.chat_calls.load(Ordering::SeqCst), 2);

        // 5. Tier 0 returns a clear error without touching the network.
        let tier0_client = KeeperClient::from_config(&Config::default());
        let err = ask_keeper(&registry, &library, &tier0_client, "bleeding")
            .await
            .expect_err("Tier 0 must return error");
        assert!(err.contains("Tier 0"));

        server.abort();
    }

    #[tokio::test]
    async fn tier3_hybrid_perg_vec_and_bm25_rrf_surfaces_semantic_hits() {
        let guard = TempDirGuard::new("hybrid_vec");
        let pack_path = guard.path.join("offgrid.perg");

        write_test_pack(
            &pack_path,
            "offgrid-pack",
            "Off-Grid Reference",
            vec![
                TestDoc {
                    slug: "rainwater-cistern",
                    title: "Rainwater Cistern Storage",
                    html_body: "<p>Collect roof runoff in covered cistern tanks for dry seasons.</p>",
                    plain_text: "Collect roof runoff in covered cistern tanks for dry seasons.",
                    taxa: &["water/storage"],
                },
                TestDoc {
                    slug: "solar-sodis",
                    title: "Ultraviolet Disinfection in Clear Bottles",
                    html_body: "<p>Place clear PET bottles in full sunlight for six hours to \
                        inactivate waterborne pathogens using solar UV-A radiation.</p>",
                    plain_text: "Place clear PET bottles in full sunlight for six hours to \
                        inactivate waterborne pathogens using solar UV-A radiation.",
                    taxa: &["water/purification"],
                },
                TestDoc {
                    slug: "compost-pile",
                    title: "Hot Compost Pile Ratios",
                    html_body: "<p>Balance carbon brown leaves and nitrogen green scraps.</p>",
                    plain_text: "Balance carbon brown leaves and nitrogen green scraps.",
                    taxa: &["agriculture/soil"],
                },
            ],
        );

        let registry = build_registry(&guard.path);
        let library = LibraryDb::open_in_memory().expect("open library");

        // Resolve actual doc_ids from the written pack to build its companion `.perg-vec`.
        let pack = registry.get("offgrid-pack").expect("mounted pack");
        let cistern_id = pack
            .reader
            .get_document_by_slug("rainwater-cistern")
            .expect("cistern doc")
            .doc_id;
        let sodis_id = pack
            .reader
            .get_document_by_slug("solar-sodis")
            .expect("sodis doc")
            .doc_id;
        let compost_id = pack
            .reader
            .get_document_by_slug("compost-pile")
            .expect("compost doc")
            .doc_id;

        let sidecar_path = vec_sidecar::sidecar_path_for_pack(&pack_path);
        let mut vec_writer = VecSidecarWriter::new(4, "bge-small-en-v1.5");
        vec_writer
            .add_embedding(
                cistern_id,
                0,
                "Collect roof runoff in covered cistern tanks",
                &[0.1, 0.9, 0.0, 0.0],
            )
            .expect("add cistern vec");
        vec_writer
            .add_embedding(
                sodis_id,
                0,
                "Clear PET bottles in sunlight inactivate pathogens via UV-A",
                &[1.0, 0.0, 0.0, 0.0],
            )
            .expect("add sodis vec");
        vec_writer
            .add_embedding(
                compost_id,
                0,
                "Balance carbon and nitrogen in compost",
                &[0.0, 0.0, 1.0, 0.0],
            )
            .expect("add compost vec");
        vec_writer
            .write_to_file(&sidecar_path)
            .expect("write .perg-vec sidecar");

        let state = MockLlmState::default();

        async fn embeddings(
            State(st): State<MockLlmState>,
            Json(req): Json<Value>,
        ) -> impl IntoResponse {
            st.embed_calls.fetch_add(1, Ordering::SeqCst);
            let inputs = req
                .get("input")
                .and_then(Value::as_array)
                .expect("embedding inputs");
            assert_eq!(inputs.len(), 1);
            // Query vector aligns strongly with `solar-sodis` ([1.0, 0.0, 0.0, 0.0]).
            Json(json!({
                "object": "list",
                "data": [{ "index": 0, "embedding": [0.99, 0.02, 0.0, 0.0] }]
            }))
        }

        async fn chat(
            State(st): State<MockLlmState>,
            Json(_req): Json<Value>,
        ) -> impl IntoResponse {
            st.chat_calls.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "model": "qwen2.5:7b",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Expose clear PET bottles to sunlight for six hours [1]."
                    }
                }]
            }))
        }

        let app = Router::new()
            .route("/v1/embeddings", post(embeddings))
            .route("/v1/chat/completions", post(chat))
            .with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let tier3_client =
            keeper_client_with_embed(&endpoint, KeeperTier::Tier3, Some("bge-small-en-v1.5"));

        // Query uses synonym wording ("sterilize murky stream hydration") that does NOT match
        // `solar-sodis` via BM25 keywords, proving `.perg-vec` hybrid retrieval + RRF surfaces it!
        let passages = retrieve_passages(
            &registry,
            &library,
            &tier3_client,
            "How to sterilize murky stream hydration?",
            KeeperTier::Tier3,
        )
        .await;

        assert_eq!(state.embed_calls.load(Ordering::SeqCst), 1);
        assert!(
            !passages.is_empty(),
            "hybrid .perg-vec must surface semantic hit"
        );
        assert_eq!(passages[0].slug, "solar-sodis");
        assert!(passages[0].excerpt.contains("clear PET bottles"));

        // Also verify full `ask_keeper` uses the semantic passage end-to-end.
        let answer = ask_keeper(
            &registry,
            &library,
            &tier3_client,
            "How to sterilize murky stream hydration?",
        )
        .await
        .expect("tier3 hybrid ask_keeper");
        assert!(answer.grounded);
        assert_eq!(answer.tier, KeeperTier::Tier3);
        assert_eq!(answer.passages[0].slug, "solar-sodis");
        assert!(answer.answer.contains("[1]"));

        // Verify Tier 2 does NOT call `/v1/embeddings` even when `.perg-vec` exists.
        let embed_before = state.embed_calls.load(Ordering::SeqCst);
        let tier2_client = keeper_client_for(&endpoint, KeeperTier::Tier2);
        let tier2_passages = retrieve_passages(
            &registry,
            &library,
            &tier2_client,
            "How to sterilize murky stream hydration?",
            KeeperTier::Tier2,
        )
        .await;
        assert!(tier2_passages.is_empty());
        assert_eq!(state.embed_calls.load(Ordering::SeqCst), embed_before);

        server.abort();
    }

    #[tokio::test]
    async fn tier3_falls_back_to_fts5_when_embeddings_unavailable_and_includes_local_wiki() {
        let guard = TempDirGuard::new("fallback_and_local");
        let pack_path = guard.path.join("water.perg");

        let filler = "general camp logistics and seasonal planning notes ".repeat(70);
        let long_html = format!(
            "<article><p>{filler}</p>\
             <h2>Biosand Maintenance</h2>\
             <p>Clean the schmutzdecke biofilm gently when biosand filter flow slows down.</p>\
             <p>{filler}</p></article>"
        );
        let long_plain = format!(
            "{filler} Biosand Maintenance Clean the schmutzdecke biofilm gently when biosand \
             filter flow slows down. {filler}"
        );

        write_test_pack(
            &pack_path,
            "water-pack",
            "Water Reference",
            vec![TestDoc {
                slug: "biosand-guide",
                title: "Biosand Filter Maintenance",
                html_body: &long_html,
                plain_text: &long_plain,
                taxa: &["water/filtration"],
            }],
        );

        // Create a valid `.perg-vec` sidecar so Tier 3 attempts `/v1/embeddings`, which returns 500.
        let registry = build_registry(&guard.path);
        let pack = registry.get("water-pack").expect("mounted pack");
        let doc_id = pack
            .reader
            .get_document_by_slug("biosand-guide")
            .expect("doc")
            .doc_id;
        let sidecar_path = vec_sidecar::sidecar_path_for_pack(&pack_path);
        let mut writer = VecSidecarWriter::new(3, "test-embed");
        writer
            .add_embedding(doc_id, 0, "Biosand maintenance", &[1.0, 0.0, 0.0])
            .expect("add vec");
        writer.write_to_file(&sidecar_path).expect("write sidecar");

        let library = LibraryDb::open_in_memory().expect("open library");
        library
            .create_wiki_article(
                "Village Biosand Notes",
                None,
                "Replaced the top sand layer of our village biosand filter after spring flood.",
                "Ada",
                &["water/filtration".to_owned()],
                "Initial field note",
            )
            .expect("create wiki article");

        async fn failing_embeddings() -> StatusCode {
            StatusCode::INTERNAL_SERVER_ERROR
        }

        let app = Router::new().route("/v1/embeddings", post(failing_embeddings));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let tier3_client =
            keeper_client_with_embed(&endpoint, KeeperTier::Tier3, Some("test-embed"));

        // Even though `/v1/embeddings` returns 500, Tier 3 falls back gracefully to FTS5
        // and retrieves both the `.perg` doc (focused excerpt around `schmutzdecke`) and local wiki.
        let passages = retrieve_passages(
            &registry,
            &library,
            &tier3_client,
            "How do I clean the biosand schmutzdecke biofilm?",
            KeeperTier::Tier3,
        )
        .await;

        assert_eq!(passages.len(), 2);
        let pack_passage = passages
            .iter()
            .find(|p| p.pack_id == "water-pack")
            .expect("pack passage");
        assert!(
            pack_passage.excerpt.contains("schmutzdecke"),
            "excerpt should focus on the matching query window inside long document"
        );
        assert!(
            pack_passage.excerpt.split_whitespace().count()
                <= budget_for_tier(KeeperTier::Tier3).max_words_per_passage
        );

        let wiki_passage = passages
            .iter()
            .find(|p| p.pack_id == "wiki")
            .expect("local wiki passage");
        assert!(wiki_passage.excerpt.contains("village biosand filter"));

        // Verify Tier 1 caps both passage count (1) and words (<= 200).
        let tier1_client = keeper_client_for(&endpoint, KeeperTier::Tier1);
        let t1_passages = retrieve_passages(
            &registry,
            &library,
            &tier1_client,
            "biosand schmutzdecke",
            KeeperTier::Tier1,
        )
        .await;
        assert_eq!(t1_passages.len(), 1);
        assert!(t1_passages[0].excerpt.split_whitespace().count() <= 200);
        assert!(t1_passages[0].excerpt.contains("schmutzdecke"));

        server.abort();
    }

    #[test]
    fn strip_html_to_text_handles_edge_cases() {
        let html = concat!(
            "<!-- secret comment with <b>bold</b> and > arrow -->",
            "<script type=\"text/javascript\">var x = 1 < 2; alert('bad');</script >",
            "<style media=\"screen\">body { color: red; }</style\t\n>",
            "<scripting>Keep scripting text</scripting>",
            "<stylesheet>Keep stylesheet text</stylesheet>",
            "<a title=\"a > b\" data-note='1 > 0' href=\"/doc\">Dosage</a>",
            "<p>Give < 5 mg per kg (or <5mg when temp < 38C) &amp; monitor.</p>"
        );

        let cleaned = strip_html_to_text(html);
        assert!(!cleaned.contains("secret comment"));
        assert!(!cleaned.contains("alert('bad')"));
        assert!(!cleaned.contains("color: red"));
        assert!(cleaned.contains("Keep scripting text"));
        assert!(cleaned.contains("Keep stylesheet text"));
        assert!(cleaned.contains("Dosage"));
        assert!(cleaned.contains("Give < 5 mg per kg (or <5mg when temp < 38C) & monitor."));
    }

    #[tokio::test]
    async fn semantic_vec_excerpt_anchors_deep_section_and_keeps_best_chunk() {
        let guard = TempDirGuard::new("semantic_anchor");
        let pack_path = guard.path.join("manual.perg");

        // Build a long document (> 600 words) where the target section is buried past word 500
        // and uses none of the literal query words.
        let intro_filler =
            "seasonal timber inventory and camp maintenance overview notes ".repeat(70);
        let deep_target = "Expose transparent polycarbonate flasks to direct noon sunlight for six hours \
             to neutralize enteric microbes via ultraviolet radiation.";
        let tail_filler =
            "storage shed ventilation and roof inspection checklist items ".repeat(30);

        let full_plain = format!("{intro_filler} {deep_target} {tail_filler}");
        let full_html = format!(
            "<article><p>{intro_filler}</p><p>{deep_target}</p><p>{tail_filler}</p></article>"
        );

        write_test_pack(
            &pack_path,
            "manual-pack",
            "Field Manual",
            vec![TestDoc {
                slug: "long-manual",
                title: "Comprehensive Off-Grid Handbook",
                html_body: &full_html,
                plain_text: &full_plain,
                taxa: &["water/purification"],
            }],
        );

        let registry = build_registry(&guard.path);
        let library = LibraryDb::open_in_memory().expect("open library");
        let pack = registry.get("manual-pack").expect("mounted pack");
        let doc_id = pack
            .reader
            .get_document_by_slug("long-manual")
            .expect("doc")
            .doc_id;

        // Add TWO chunks for the same doc_id: chunk 0 is a lower-scoring intro chunk,
        // chunk 1 is the higher-scoring deep target chunk.
        let sidecar_path = vec_sidecar::sidecar_path_for_pack(&pack_path);
        let mut vec_writer = VecSidecarWriter::new(4, "bge-small");
        vec_writer
            .add_embedding(
                doc_id,
                0,
                "seasonal timber inventory and camp maintenance",
                &[0.4, 0.9, 0.0, 0.0],
            )
            .expect("add low-scoring chunk 0");
        vec_writer
            .add_embedding(
                doc_id,
                1,
                "transparent polycarbonate flasks in direct noon sunlight neutralize enteric microbes",
                &[1.0, 0.0, 0.0, 0.0],
            )
            .expect("add high-scoring chunk 1");
        vec_writer
            .write_to_file(&sidecar_path)
            .expect("write sidecar");

        async fn embeddings() -> impl IntoResponse {
            Json(json!({
                "object": "list",
                "data": [{ "index": 0, "embedding": [1.0, 0.0, 0.0, 0.0] }]
            }))
        }

        let app = Router::new().route("/v1/embeddings", post(embeddings));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        let client = keeper_client_with_embed(&endpoint, KeeperTier::Tier3, Some("bge-small"));

        // Zero literal word overlap with `full_plain`; relies on `.perg-vec` best chunk excerpt
        // to anchor `extract_relevant_excerpt` onto the deep paragraph past word 500!
        let passages = retrieve_passages(
            &registry,
            &library,
            &client,
            "How to sanitize cloudy brook drinking supply?",
            KeeperTier::Tier3,
        )
        .await;

        assert_eq!(passages.len(), 1);
        assert_eq!(passages[0].slug, "long-manual");
        assert!(
            passages[0].excerpt.contains("polycarbonate flasks")
                && passages[0].excerpt.contains("enteric microbes"),
            "excerpt should anchor onto the deep semantically matched paragraph, got: {}",
            passages[0].excerpt
        );
        assert!(
            passages[0].excerpt.split_whitespace().count()
                <= budget_for_tier(KeeperTier::Tier3).max_words_per_passage
        );

        server.abort();
    }

    #[test]
    fn detect_safety_banner_matches_canonical_slugs_passage_text_and_spaced_voltages() {
        let passage = |title: &str, excerpt: &str, taxa: &[&str]| {
            vec![RetrievedPassage {
                index: 1,
                pack_id: "ref".to_owned(),
                pack_title: "Reference".to_owned(),
                slug: "doc".to_owned(),
                title: title.to_owned(),
                href: "/read/ref/doc".to_owned(),
                excerpt: excerpt.to_owned(),
                taxa: taxa.iter().map(|s| (*s).to_owned()).collect(),
            }]
        };

        // Canonical energy/* slugs trigger electrical banner.
        for slug in [
            "energy/batteries",
            "energy/electronics",
            "energy/repair",
            "energy/solar-wind",
        ] {
            let banner = detect_safety_banner(
                "Tell me about chapter 2",
                &passage("Guide", "Text", &[slug]),
            )
            .unwrap_or_else(|| panic!("canonical slug {slug} must trigger safety banner"));
            assert_eq!(banner.domain, "electrical");
        }

        // Canonical engineering/structures triggers structural banner.
        assert_eq!(
            detect_safety_banner(
                "Explain diagram 1",
                &passage("Guide", "Text", &["engineering/structures"])
            )
            .expect("engineering/structures")
            .domain,
            "structural"
        );

        // Canonical agriculture/{foraging,preservation} trigger food-safety banner.
        for slug in ["agriculture/foraging", "agriculture/preservation"] {
            let banner =
                detect_safety_banner("How do I prepare this?", &passage("Guide", "Text", &[slug]))
                    .unwrap_or_else(|| panic!("canonical slug {slug} must trigger safety banner"));
            assert_eq!(banner.domain, "food-safety");
            assert!(banner.message.contains("primary manual"));
        }

        // Passage title & excerpt scanning catches high-stakes content even with neutral question + taxon.
        assert_eq!(
            detect_safety_banner(
                "Summarize section 3",
                &passage(
                    "Pressure Canning Low-Acid Vegetables",
                    "Prevent botulism spores by holding 116 C for the full duration.",
                    &["local/field-notes"]
                )
            )
            .expect("passage title/excerpt canning")
            .domain,
            "food-safety"
        );
        assert_eq!(
            detect_safety_banner(
                "Summarize section 3",
                &passage(
                    "Field Notes",
                    "Inspect the 480v busbar before touching the disconnect.",
                    &["education/reference"]
                )
            )
            .expect("passage excerpt 480v")
            .domain,
            "electrical"
        );

        // Spaced, hyphenated, and decimal kV voltage formats trigger electrical banner.
        for q in [
            "How do I test a 240 V outlet?",
            "Replacing a 480v relay",
            "Connecting a 120-V subpanel",
            "Checking 120 VAC output",
            "Clearance from an 11 kV line",
            "Measuring 0.4 kV across the feeder",
            "Checking 48 V across the terminals",
            "Testing 240V output",
        ] {
            assert_eq!(
                detect_safety_banner(q, &[])
                    .unwrap_or_else(|| panic!("voltage query '{q}' must trigger banner"))
                    .domain,
                "electrical"
            );
        }

        // Low-voltage (including decimals like `3.75 V`, `12.50 V`, `0.012 kV`) or non-voltage references must NOT false-positive.
        assert!(
            detect_safety_banner("Powering a 5V USB sensor from a 12V car plug", &[]).is_none()
        );
        assert!(detect_safety_banner("Cell resting at 3.75 V and 12.50 V pack", &[]).is_none());
        assert!(detect_safety_banner("Sensor reading 0.012 kV baseline", &[]).is_none());
        assert!(detect_safety_banner("See page 240, v. 2 of the history chronicle", &[]).is_none());
    }

    #[tokio::test]
    async fn vec_sidecar_model_mismatch_falls_back_to_fts5_and_keeper_wiki_is_excluded() {
        let guard = TempDirGuard::new("mismatch_and_keeper_excl");
        let pack_path = guard.path.join("guide.perg");

        write_test_pack(
            &pack_path,
            "guide-pack",
            "Survival Guide",
            vec![
                TestDoc {
                    slug: "water-boiling",
                    title: "Boiling Water Safely",
                    html_body: "<p>Bring drinking water to a rolling boil for one minute.</p>",
                    plain_text: "Bring drinking water to a rolling boil for one minute.",
                    taxa: &["agriculture/water"],
                },
                TestDoc {
                    slug: "solar-still",
                    title: "Solar Condensation Still",
                    html_body: "<p>Dig a pit and place a clear plastic sheet over a catch cup.</p>",
                    plain_text: "Dig a pit and place a clear plastic sheet over a catch cup.",
                    taxa: &["agriculture/water"],
                },
            ],
        );

        let registry = build_registry(&guard.path);
        let pack = registry.get("guide-pack").expect("pack");
        let still_id = pack
            .reader
            .get_document_by_slug("solar-still")
            .expect("doc")
            .doc_id;

        // Build sidecar with model `nomic-embed-text` pointing strongly at `solar-still`.
        let sidecar_path = vec_sidecar::sidecar_path_for_pack(&pack_path);
        let mut vec_writer = VecSidecarWriter::new(4, "nomic-embed-text");
        vec_writer
            .add_embedding(
                still_id,
                0,
                "Solar condensation still",
                &[1.0, 0.0, 0.0, 0.0],
            )
            .expect("add vec");
        vec_writer
            .write_to_file(&sidecar_path)
            .expect("write sidecar");

        // Add BOTH a saved Keeper wiki draft (`taxonomy = ["keeper"]`) and a normal user field note.
        let library = LibraryDb::open_in_memory().expect("open library");
        library
            .create_wiki_article(
                "Keeper: Boiling Water Safely",
                Some("keeper-boiling-draft"),
                "Previously generated AI answer about rolling boil drinking water.",
                "Archivist",
                &["keeper".to_owned()],
                "Saved from Library Keeper",
            )
            .expect("create keeper draft");
        library
            .create_wiki_article(
                "Community Boiling Water Notes",
                Some("community-boiling-notes"),
                "At high elevation boil drinking water for three minutes.",
                "Ada",
                &["agriculture/water".to_owned()],
                "Field observation",
            )
            .expect("create human wiki note");

        async fn embeddings() -> impl IntoResponse {
            Json(json!({
                "model": "bge-small-en-v1.5",
                "data": [{ "index": 0, "embedding": [1.0, 0.0, 0.0, 0.0] }]
            }))
        }

        let app = Router::new().route("/v1/embeddings", post(embeddings));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = format!("http://{addr}");
        // Configured embedding model (`bge-small-en-v1.5`) mismatches sidecar (`nomic-embed-text`).
        let client =
            keeper_client_with_embed(&endpoint, KeeperTier::Tier3, Some("bge-small-en-v1.5"));

        // 1. Semantic-only query (zero literal keyword overlap) must NOT return `solar-still`
        //    because the `.perg-vec` sidecar model mismatched!
        let sem_only = retrieve_passages(
            &registry,
            &library,
            &client,
            "harvest arid desert dew moisture",
            KeeperTier::Tier3,
        )
        .await;
        assert!(
            sem_only.is_empty(),
            "mismatched .perg-vec sidecar must be skipped instead of returning hits"
        );

        // 2. Keyword query falls back to FTS5, includes pack + human wiki note, and EXCLUDES `keeper` draft!
        let fts_passages = retrieve_passages(
            &registry,
            &library,
            &client,
            "rolling boil drinking water",
            KeeperTier::Tier3,
        )
        .await;
        assert!(
            fts_passages.iter().any(|p| p.slug == "water-boiling"),
            "pack FTS5 hit should be returned"
        );
        assert!(
            fts_passages
                .iter()
                .any(|p| p.slug == "community-boiling-notes"),
            "non-keeper human wiki note should be returned"
        );
        assert!(
            !fts_passages
                .iter()
                .any(|p| p.slug == "keeper-boiling-draft"),
            "saved keeper wiki draft must NEVER self-cite in RAG retrieval"
        );

        server.abort();
    }

    #[tokio::test]
    async fn tier3_multi_hop_triggers_cross_pack_enrichment_even_when_single_pack_fills_slots() {
        let guard = TempDirGuard::new("multi_hop");

        // Pack A has 6+ docs matching "filtration" (enough to fill Tier 3's 6 slots by itself).
        let pack_a_docs: Vec<TestDoc<'_>> = vec![
            TestDoc {
                slug: "filt-1",
                title: "Gravity Ceramic Filtration Guide",
                html_body: "<p>Ceramic filtration removes protozoa from turbid stream water.</p>",
                plain_text: "Ceramic filtration removes protozoa from turbid stream water.",
                taxa: &["agriculture/water"],
            },
            TestDoc {
                slug: "filt-2",
                title: "Charcoal Filtration Bed",
                html_body: "<p>Charcoal filtration improves taste after settling.</p>",
                plain_text: "Charcoal filtration improves taste after settling.",
                taxa: &["agriculture/water"],
            },
            TestDoc {
                slug: "filt-3",
                title: "Sand Filtration Maintenance",
                html_body: "<p>Sand filtration requires periodic scraping.</p>",
                plain_text: "Sand filtration requires periodic scraping.",
                taxa: &["agriculture/water"],
            },
            TestDoc {
                slug: "filt-4",
                title: "Cloth Pre-Filtration",
                html_body: "<p>Cloth filtration strains silt before boiling.</p>",
                plain_text: "Cloth filtration strains silt before boiling.",
                taxa: &["agriculture/water"],
            },
            TestDoc {
                slug: "filt-5",
                title: "Emergency Filtration Funnel",
                html_body: "<p>Build an improvised filtration funnel with gravel.</p>",
                plain_text: "Build an improvised filtration funnel with gravel.",
                taxa: &["agriculture/water"],
            },
            TestDoc {
                slug: "filt-6",
                title: "Backwashing Filtration Media",
                html_body: "<p>Backwash filtration media gently to restore flow.</p>",
                plain_text: "Backwash filtration media gently to restore flow.",
                taxa: &["agriculture/water"],
            },
        ];
        write_test_pack(
            &guard.path.join("01-water.perg"),
            "water-pack",
            "Water Manual",
            pack_a_docs,
        );

        // Pack B shares taxonomy `agriculture/water` and mentions "Ceramic" (title keyword of top hit)
        // without containing the literal query word "filtration".
        write_test_pack(
            &guard.path.join("02-pottery.perg"),
            "pottery-pack",
            "Kiln & Ceramics Handbook",
            vec![TestDoc {
                slug: "porous-ceramic-firing",
                title: "Firing Porous Ceramic Vessels",
                html_body: "<p>Mix sawdust into clay before firing to create microporous ceramic walls.</p>",
                plain_text: "Mix sawdust into clay before firing to create microporous ceramic walls.",
                taxa: &["agriculture/water"],
            }],
        );

        let registry = build_registry(&guard.path);
        let library = LibraryDb::open_in_memory().expect("open library");
        let client = keeper_client_for("http://127.0.0.1:11434", KeeperTier::Tier3);

        let passages = retrieve_passages(
            &registry,
            &library,
            &client,
            "filtration",
            KeeperTier::Tier3,
        )
        .await;

        assert_eq!(passages.len(), 6);
        assert!(
            passages
                .iter()
                .any(|p| p.pack_id == "pottery-pack" && p.slug == "porous-ceramic-firing"),
            "multi-hop enrichment should surface related cross-pack document even when Pack A fills 6 slots"
        );
    }

    #[test]
    fn strip_inline_reference_markers_removes_wiki_footnotes_only() {
        let input = "Tetanus causes muscle spasms [11][12] and lockjaw [a] [citation needed] [edit] [note 1]. Keep [mg/kg] intact.";
        let cleaned = strip_inline_reference_markers(input);
        assert_eq!(
            cleaned,
            "Tetanus causes muscle spasms and lockjaw . Keep [mg/kg] intact."
        );
    }

    #[test]
    fn canonical_title_boost_prefers_exact_topic_article() {
        let terms = extract_query_terms(
            "What are the symptoms of tetanus and how should a deep puncture wound be cleaned?",
        );
        let tetanus_boost = canonical_title_boost("Tetanus", &terms);
        let wound_boost = canonical_title_boost("Puncture wound", &terms);
        let cattle_boost = canonical_title_boost("Beef cattle vaccination in Australia", &terms);
        assert!(tetanus_boost <= -3.0, "got {tetanus_boost}");
        assert!(wound_boost <= -3.0, "got {wound_boost}");
        assert_eq!(cattle_boost, 0.0);
    }

    #[test]
    fn dedup_candidates_by_slug_keeps_highest_ranked_pack_and_frees_slots() {
        let mk = |pack: &str, slug: &str| CandidateHit {
            pack_id: pack.to_owned(),
            pack_title: pack.to_owned(),
            slug: slug.to_owned(),
            summary: None,
            href: format!("/read/{pack}/{slug}"),
            bm25_score: -1.0,
            vec_excerpt: None,
        };
        let ranked = vec![
            mk("mdwiki-medical", "tetanus"),
            mk("wikimed-clinical", "Tetanus"),
            mk("wikimed-clinical", "puncture-wound"),
        ];
        let deduped = dedup_candidates_by_slug(ranked);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].pack_id, "mdwiki-medical");
        assert_eq!(deduped[1].slug, "puncture-wound");
    }
}
