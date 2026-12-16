# Pergamon — Technical Specification

> **Humanity's last stronghold of information: a self-contained, hyper-compressed, open-source web library engineered to run on a Raspberry Pi off a single drive, endure decades without the internet, and scale from a 512MB Pi Zero 2W to an AI-assisted Scholar node.**

---

## 1. Vision & Design Principles

Named after the ancient Library of Pergamon, this project is an open-source web server, extreme-efficiency archival format, and curated civilization-rebuilding corpus. Its mission is to preserve the full breadth of human knowledge—science, medicine, pre-industrial craftsmanship, modern engineering, literature, law, languages, software bootstraps, maps, and education—in a footprint so compact and resilient that anyone can download it, plug a drive into a Raspberry Pi, and keep civilization's memory alive.

### Core Principles
1. **Cover Everything Essential to Civilization**: Not just Wikipedia and classic novels—include pre-industrial trades (*Survivor Library*), appropriate technology (*CD3WD*, *Appropedia*), medical guides (*Hesperian*, *WikiMed*), STEM textbooks (*OpenStax*, *LibreTexts*, *MIT OCW*), chemical/physical constants, star charts, software/compiler source bootstraps, maps, and culture.
2. **Shockingly Compact, Instant to Serve**: Strip web bloat, OCR scanned antique manuals, convert diagrams to SVG/1-bit art, drop decorative photos, and apply domain-trained Zstd solid-block compression + content-addressed deduplication so massive libraries fit in a fraction of their raw size—while still serving articles in milliseconds on a Pi 3.
3. **50-Year Longevity Over Hype**: Data is stored in open, self-describing SQLite-based `.perg` cartridges. Even decades from now—without the Pergamon binary—anyone with `sqlite3` and `zstd` can extract every document.
4. **Frugal Hardware First, Scalable by Design**: Runs comfortably on a Raspberry Pi 3 / Zero 2W (**< 64–128 MB RSS** for the core library), while scaling smoothly up to a Pi 5, mini PC, or homelab with tiered local AI **Library Keeper** models.
5. **Zero External Dependencies at Runtime**: No CDNs, no cloud APIs, no required JavaScript frameworks. Renders cleanly on 15-year-old smartphones, Kindle/Kobo e-ink readers, and modern desktops.
6. **Living Library After Collapse**: Communities can write new local wiki articles, field notes, annotations, and sync them between disconnected Pergamon Pis via USB stick ("sneakernet").
7. **Plug-and-Play Onboarding**: A web-based **"Build Your Ark" configurator** lets anyone pick their hardware, storage size, region, language, and AI tier ahead of time and download a pre-configured, self-verifying bundle.

---

## 2. Target Hardware, Deployment & Co-existence

### Runtime Targets
- **Minimum Hardware**: Raspberry Pi Zero 2W (512MB RAM) or Raspberry Pi 3 (1GB RAM), ARMv7 / AArch64.
- **Recommended Hardware**: Raspberry Pi 4 / Pi 5 (4–8GB RAM) or mini PC (unlocks mid/large Library Keeper AI models).
- **Storage**: Scales from a **64GB SD card** (Ultra-Compact Core) to **500GB–1TB+ external USB SSD/HDD** (Full Civilization Archive + Maps + Video + Models).
- **Core Server Resource Budget**:
  - **Memory**: **15–40 MB RSS** idle, **< 64–128 MB RSS** under concurrent local LAN browsing.
  - **CPU**: Near-zero idle CPU; no heavy background indexing required on the Pi for pre-built packs.
- **Co-existence**: Designed to run smoothly alongside other existing Pi services via configurable bind address/port (`pergamon.toml`), minimal systemd unit (`MemoryMax=128M`, `Nice=10`), and a single static Rust binary.

### Deployment Modes (Same Binary, Three Ways to Run)
1. **LAN / Co-existence Mode (Default)**: Runs as a quiet background service alongside other existing Pi apps, advertised on the local network via mDNS (`http://pergamon.local:8080`).
2. **Dedicated Appliance / Kiosk Mode**: For a Pi strictly dedicated to Pergamon—boots straight into a full-screen Pergamon app interface on any attached HDMI/touchscreen display **while simultaneously serving the LAN** (`http://pergamon.local`) so phones and laptops on the same network can browse it too.
3. **Off-Grid "Ark Hotspot" Fallback (Optional)**: In the dedicated Pi image, if no known Ethernet/Wi-Fi network is found within 30 seconds of boot, the Pi automatically broadcasts an open local Wi-Fi AP (`PERGAMON-LIBRARY`) with a captive portal so nearby phones open the library immediately with zero router or DNS.

### Build Target (Pack Creation)
- Bulk ingestion, OCR, diagram vectorization, dictionary training, and compression run via the `pergamon` CLI on a **desktop/laptop/server** (`pergamon build ...`), OR users download pre-built community `.perg` packs via the web configurator / BitTorrent / mirrors.
- Lightweight single-file ingestion (PDF, EPUB, Markdown, HTML, MP4) also runs directly on the Pi.

---

## 3. Humanity's Last Stronghold: The Complete Corpus Blueprint

Drawing from the proven gold-standard offline archives (**Kiwix**, **Internet-in-a-Box**, **Survivor Library**, **CD3WD**, **Appropedia**, **Hesperian**, **Project Gutenberg**, **OpenStax**, **Collapse OS**), Pergamon organizes human knowledge into **10 Civilization Pillars**.

Because of Pergamon's **Extreme Compression & Media Discipline** (Section 4), notice how dramatically smaller the normalized `.perg` sizes are compared to raw dumps:

| Pillar | Must-Include Open Sources & Datasets | Raw Size | Compressed `.perg` (Text + Diagrams) | Optional Full Media Add-on |
|---|---|---:|---:|---:|
| **1. General Encyclopedias & Reference** | English Wikipedia (full), Simple English Wikipedia, Wiktionary, Wikibooks, Wikiversity, Wikisource, Wikivoyage, Wikispecies | ~180 GB | **~18–25 GB** | +40–60 GB (compressed key photos) |
| **2. Pre-Industrial Craft & Appropriate Tech** | **Survivor Library** (10,000+ 1830–1925 artisan manuals: blacksmithing, foundry, steam, mills, masonry, glass, soap, textiles — OCR'd + diagrams), **CD3WD** (VITA/ITDG/FAO/Peace Corps), **Appropedia**, **Practical Action**, **Open Source Ecology (OSE)** blueprints, **USDA/FEMA/Military** public-domain field manuals | ~280 GB | **~8–14 GB** | +15 GB (high-detail schematics) |
| **3. Medicine, Public Health & Biology** | **Hesperian Health Guides** (*Where There Is No Doctor/Dentist*, *Midwives*, *Environmental Health*), **WikiMed / MDWiki**, **WHO Essential Medicines & Clinical Guidelines**, **PubMed Central Open Access** (curated trauma, infectious disease, obstetrics, pharmacology), **Field Botany & Mycology ID** (edible/poisonous/medicinal plants) | ~45 GB | **~6–10 GB** | +10 GB (diagnostic/plant ID photos) |
| **4. STEM Textbooks, Science & Constants** | **OpenStax**, **LibreTexts**, **MIT OpenCourseWare** (lecture notes & problem sets), **CK-12**, **PhET HTML5 Interactive Simulations**, **NIST** physical constants & steam tables, **PubChem** core compound properties/hazards, **arXiv** curated foundational papers + abstracts, **Astronomy Star Charts & Ephemeris** (celestial navigation & calendar reconstruction) | ~60 GB | **~10–15 GB** | — |
| **5. Engineering, Repair & Q&A** | **Stack Exchange** (Stack Overflow, Electronics, Physics, Chemistry, Biology, Gardening, DIY, Home Improvement, Amateur Radio, Math, Unix/Linux), **iFixit** open repair guides, **ARRL / Amateur Radio & Antenna** reference, **7400-series / transistor / op-amp** electronics databooks | ~90 GB | **~18–26 GB** | +5 GB (repair photos) |
| **6. Computing & Software Bootstrap Vault** | **Collapse OS / Dusk OS**, **Linux kernel**, **GCC / LLVM / Rustc / Musl / BusyBox / SQLite / Git / Python** source tarballs, **Bootstrappable Builds**, **POSIX & Linux man pages**, **IETF RFCs**, **ARM / x86 / RISC-V / AVR** ISA manuals | ~35 GB | **~8–12 GB** | — |
| **7. World Literature, History, Law & Culture** | **Project Gutenberg** (~70,000+ books), **Standard Ebooks**, **World Philosophy & Sacred Texts**, **Constitutions, Legal Codes & Civic Governance**, **Multilingual Dictionaries & FSI Language Courses**, **Mutopia / IMSLP** public-domain sheet music (MusicXML/MIDI/compact SVG) | ~75 GB | **~12–18 GB** | +10 GB (curated world art plates) |
| **8. Offline Maps & Geography** | **OpenStreetMap** vector tiles (`.perg-map` PMTiles: world overview + regional high-detail), **Topographic Elevation Contours**, **Natural Earth**, **Offline Place Gazetteer** | ~120 GB | **~35–65 GB** | +30 GB (worldwide high-detail) |
| **9. Curated Instructional Video + Transcripts** | **Khan Academy** (math/science/biology), hands-on medical procedures, welding, carpentry, engine repair, farming — encoded in AV1/H.264 360p–480p with **full-text searchable VTT transcripts** | ~400 GB | **~0.5 GB** (transcripts + keyframes only) | +100–250 GB (compressed video packs) |
| **10. Tiered AI Models & Local Space** | Offline GGUF Library Keeper models (Micro 135M -> Scholar 14B) + optional `.perg-vec` embeddings + `library.db` headroom for local wiki/notes | — | **~1–15 GB** | +50–150 GB (local headroom) |
| **TOTALS** | | **~1.3 TB+ raw** | **~115–200 GB** *(entire text/diagram/map civilization core!)* | **~350–750 GB** *(with video, photos, full maps & AI)* |

> **The "Jaw-Drop" Result**: By separating **essential diagrams** from **decorative photo bloat** and applying Pergamon's multi-stage compression pipeline, the **entire text, schematic, textbook, literature, Q&A, software-bootstrap, and regional-map core of human civilization fits in ~115–200 GB** (leaving hundreds of gigabytes on a 500GB–1TB drive for curated instructional video, plant/medical ID photos, world maps, and local AI models—and even allowing a **64GB "Pocket Ark"** edition!).

---

## 4. Extreme Compression & Media Discipline Engine

To achieve surprising, best-in-class compression **without sacrificing millisecond random-access serving on a Raspberry Pi 3**, Pergamon uses a **4-Stage Compression Pipeline**—and draws a clear architectural line between **serving-time compression** and **cold/transfer compression**.

### Note on Neural Compression (`Tufalabs/tufazip`)
Recent breakthroughs like [`Tufalabs/tufazip`](https://github.com/Tufalabs/tufazip) demonstrate that pure Transformer-based arithmetic coding can compress 1 GB of Wikipedia (`enwik9`) down to **~105 MB (~9.5× lossless)**. However, neural arithmetic decoding currently requires **multi-GPU datacenter hardware and hours of compute**—making it physically impossible for live random-access page serving on a 1GB Raspberry Pi 3.

**How Pergamon uses this insight practically:**
1. **Serving Format (`.perg`)**: Uses **Semantic Normalization + Solid-Block Dictionary Zstd + Media Distillation**, achieving **5×–12× effective size reduction over raw dumps** while decompressing any article in **< 2 milliseconds** on a Raspberry Pi 3 with < 2MB RAM.
2. **Optional Cold Distribution Format (`.perg.cold`)**: For ultra-slow internet downloads or archival distribution, Pergamon supports an optional **ultra-high-ratio transfer wrapper** (LZMA2-extreme / ZPAQ, with a pluggable codec hook ready for future lightweight neural decoders as hardware catches up) that unpacks on a desktop into fast-serving `.perg` cartridges.

### The 4-Stage Pergamon Compression Pipeline

#### Stage 1: Semantic Normalization & Bloat Elimination (2×–5× before compression)
- **HTML Distillation**: Strip navigation chrome, edit links, tracking classes, redundant inline styles, and verbose Wikipedia/StackExchange markup into a tiny canonical semantic HTML subset (`<h1>–<h6>`, `<p>`, `<ul>`, `<table>`, `<pre>`, `<img>`, `<a>`, `<math>`).
- **Antique PDF Liberation (Survivor Library, CD3WD, Manuals)**: Scanned PDFs are 95% redundant page-background pixels. During desktop pack building, Pergamon runs **layout-aware OCR** to extract clean searchable text, and **extracts only the embedded diagrams/illustrations**, shrinking 250 GB of scanned books down to **~6–10 GB** with vastly better readability on phones and e-ink screens.
- **Cross-Document Deduplication**: Identical images, shared math symbols, and repeated boilerplate are stored once via **32-byte BLAKE3 content addressing**.

#### Stage 2: Ruthless Media Discipline ("Keep Signal, Drop Fluff")
Every image passes through a policy classifier during pack building:
- **Tier A — Essential Technical Diagrams & Schematics** (circuits, anatomy, woodworking joinery, chemical structures, engine cutaways, star charts):
  - Vectorized to **minified SVG** where possible (2–15 KB each!), OR
  - Converted to **1-bit/4-bit indexed lossless WebP / PNG / JBIG2** (10–30× smaller than JPEG, razor-sharp on e-ink and print).
- **Tier B — Essential Identification & Diagnostic Photos** (edible/poisonous plants, mushrooms, skin conditions, wound care, key world art):
  - Encoded in **AVIF / WebP** capped at 640–1024px max dimension with perceptually lossless tuning (5–10× smaller than raw JPEG).
- **Tier C — Decorative / Non-Essential Photos** (biographical portraits, generic scenery, repeated thumbnails):
  - **Dropped by default** in Compact/Standard packs (replaced with clean alt-text captions), and optionally available as separate add-on media packs (`wikipedia-photos.perg`).
- **Instructional Video**: Downscaled to **360p–480p** (ideal for chalkboards, Khan Academy, and hands-on repair), encoded with **high-efficiency AV1 / H.264** + mono **Opus 24–32kbps audio** (~50–90 MB/hour, 10× smaller than standard YouTube downloads), always paired with a tiny **VTT transcript**.

#### Stage 3: Topic-Sorted Solid-Block Zstd + Trained Dictionaries
Standard per-article compression wastes huge space because short articles (1–4 KB) don't give the compressor enough repeated context.
- **Domain-Trained Zstd Dictionaries**: Each pack trains a custom 112 KB Zstd dictionary (`zstd --train`) on its own vocabulary (e.g., medical terminology, Wikipedia infoboxes, 19th-century prose, Python/C code).
- **Topic-Sorted Solid Blocks (`solid_blocks` table)**: Documents are sorted by **taxonomy + slug** (so all articles on *botany* or *transistors* sit adjacent) and packed into **64 KB – 256 KB solid Zstd frames** (compression level 19–22 at build time).
  - *Why this is magic*: Cross-article repetition compresses nearly as tightly as compressing the entire encyclopedia as one giant stream, yet reading a single article on a Pi 3 only decompresses **one 128 KB block (~1–2 ms, ~256 KB RAM)**!

#### Stage 4: Compact Search Indexing & Auto-Optimal Storage
- FTS5 indexes use **contentless mode (`content=''`)** with `porter unicode61` stemming so text is never duplicated between the compressed solid blocks and the search index.
- **Tiered Compression Profiles**: `pergamon build` and `pergamon repack` support `fast` (default: 128 KiB Zstd L19 solid blocks + `detail=full` FTS5), `compact` (512 KiB Zstd L22 + `detail=column` FTS5), and `archive` (2 MiB LZMA2/XZ L6 + `detail=column` FTS5).
- **Auto-Optimal Random-Access Page Compression (`PERGZDB1`)**: By default, `pergamon build` and `pergamon repack` evaluate 64 KiB Zstd-paged container wrapping (`PERGZDB1`, served transparently through a read-only SQLite VFS with a `<= 1 MiB` per-handle LRU cache and BLAKE3 integrity checks). If page compression saves `>= 10%` on disk, the `.perg` file is wrapped in place while keeping its `.perg` filename; otherwise it stays a plain SQLite file. Any `.perg` pack can always be exported back to a plain SQLite file with `pergamon export-sqlite --input pack.perg --output pack.sqlite` for standalone `sqlite3` recovery.

---

## 5. Architecture Overview

Pergamon splits storage into two clean planes:
1. **Immutable Pack Plane (`/packs/*.perg`, `/packs/*.perg-map`)**: Read-only, self-verifying, hot-pluggable knowledge cartridges.
2. **Writable Local Plane (`/data/library.db` + `/data/uploads/`)**: Holds local user profiles, bookmarks, highlights, personal notes, single-file uploads, and post-collapse local wiki articles.

```mermaid
flowchart TB
    subgraph Clients["Local Network Clients (Zero-CDN / Offline-First)"]
        Phone["Old Phone / Mobile Browser"]
        Eink["E-Ink Reader (No-JS Fallback)"]
        Desktop["Laptop / Desktop Browser"]
    end

    subgraph Pi["Raspberry Pi / Host (Pergamon Single Rust Binary, <64–128MB RAM)"]
        HTTP["Axum HTTP Server + Server-Rendered HTML/CSS"]
        Router["Unified Search & Taxonomy Engine"]
        BlockDec["Solid-Block Zstd Decoder + Media Streamer"]
        Auth["Optional Lightweight Local Profiles"]
        KeeperOrch["Optional Tiered Library Keeper Orchestrator"]
    end

    subgraph Drive["External USB Drive (64GB – 1TB+)"]
        Packs["/packs/*.perg (SQLite + Solid Zstd + FTS5 + BLAKE3)"]
        Maps["/packs/*.perg-map (PMTiles Vector Maps)"]
        LocalDB["/data/library.db (Profiles, Notes, Highlights, Local Wiki)"]
        Models["/models/*.gguf (Tiered Offline AI Models)"]
    end

    subgraph OptionalAI["Optional AI Sidecar (Scaled to Hardware Tier)"]
        LLM["llama-server / OpenAI-Compatible Local Runner"]
    end

    Phone & Eink & Desktop --> HTTP
    HTTP --> Router & BlockDec & Auth & KeeperOrch
    Router --> Packs & LocalDB
    BlockDec --> Packs & Maps & LocalDB
    Auth --> LocalDB
    KeeperOrch -. "Scaled to hardware tier" .-> LLM
    LLM -. "Loads" .-> Models
```

---

## 6. The `.perg` Pack Format Specification

Every knowledge collection is a single **`.perg` file**—a standard **SQLite 3 database** (`application_id = 0x50455247` / `"PERG"`, `journal_mode = DELETE`, opened `SQLITE_OPEN_READONLY` at runtime).

```sql
-- 1. Pack Metadata (key-value manifest)
CREATE TABLE pack_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- Keys: format_version ("1"), pack_id, title, description, source_url,
--       license, language, media_tier ('text'|'diagrams'|'standard'|'full'),
--       created_at, document_count, raw_bytes, compressed_bytes, root_hash (BLAKE3)

-- 2. Trained Zstd Compression Dictionaries
CREATE TABLE zstd_dicts (
    dict_id INTEGER PRIMARY KEY,
    dict    BLOB NOT NULL
);

-- 3. Solid Compressed Text Blocks (64KB–256KB topic-sorted Zstd frames)
CREATE TABLE solid_blocks (
    block_id   INTEGER PRIMARY KEY,
    dict_id    INTEGER REFERENCES zstd_dicts(dict_id),
    raw_size   INTEGER NOT NULL,
    blake3     BLOB NOT NULL,
    data       BLOB NOT NULL                -- zstd-compressed concatenation of document bodies
);

-- 4. Canonical Documents
CREATE TABLE documents (
    doc_id          INTEGER PRIMARY KEY,
    slug            TEXT NOT NULL UNIQUE,
    parent_doc_id   INTEGER,                -- chapter -> book, section -> manual
    doc_type        TEXT NOT NULL,          -- 'article'|'book'|'chapter'|'qa'|'manual'|'video'|'place'
    title           TEXT NOT NULL,
    subtitle        TEXT,
    author          TEXT,
    published_year  INTEGER,
    language        TEXT DEFAULT 'en',
    summary         TEXT,
    content_format  TEXT NOT NULL,          -- 'html'|'markdown'|'pdf_ref'|'video_ref'
    block_id        INTEGER REFERENCES solid_blocks(block_id),
    block_offset    INTEGER,                -- byte offset inside decompressed solid block
    block_length    INTEGER,                -- byte length inside decompressed solid block
    toc_json        TEXT,
    metadata_json   TEXT,
    word_count      INTEGER DEFAULT 0
);
CREATE INDEX idx_documents_parent ON documents(parent_doc_id);
CREATE INDEX idx_documents_type ON documents(doc_type);

-- 5. Content-Addressed Media Blobs (SVGs, 1-bit diagrams, AVIF/WebP photos, VTT transcripts)
CREATE TABLE blobs (
    blob_id      INTEGER PRIMARY KEY,
    hash         BLOB NOT NULL UNIQUE,      -- 32-byte BLAKE3 digest
    mime_type    TEXT NOT NULL,
    encoding     TEXT NOT NULL,             -- 'zstd'|'raw'
    dict_id      INTEGER REFERENCES zstd_dicts(dict_id),
    raw_size     INTEGER NOT NULL,
    data         BLOB NOT NULL
);

-- 6. Asset Path Mapping (internal links/images -> blob_id)
CREATE TABLE asset_paths (
    path    TEXT PRIMARY KEY,
    blob_id INTEGER NOT NULL REFERENCES blobs(blob_id)
);

-- 7. Taxonomy Mapping
CREATE TABLE document_taxonomy (
    doc_id      INTEGER NOT NULL REFERENCES documents(doc_id),
    taxon_slug  TEXT NOT NULL,
    PRIMARY KEY (doc_id, taxon_slug)
);
CREATE INDEX idx_doc_taxon_slug ON document_taxonomy(taxon_slug);

-- 8. Contentless FTS5 Search Index (zero duplicate text storage)
CREATE VIRTUAL TABLE fts_documents USING fts5(
    title,
    author,
    body_text,                              -- normalized plain text + video VTT transcripts
    tags,
    content='',
    tokenize='porter unicode61 remove_diacritics 2'
);

-- 9. Bit-Rot Integrity Table
CREATE TABLE integrity_chunks (
    chunk_id    INTEGER PRIMARY KEY,
    target      TEXT NOT NULL,
    blake3_hash BLOB NOT NULL
);
```

- **Large Video Files**: Stored in a verified companion `<pack>.media/<blake3>.mp4` directory so HTTP `206 Partial Content` Range streaming stays zero-copy and memory-constant on a Pi 3.
- **Offline Maps**: Stored as single-file **PMTiles** (`.perg-map`) paired with a `.perg` gazetteer pack.

---

## 7. Local Writable State (`library.db`) & Post-Collapse Authoring

User and community state lives in `/data/library.db` (`WAL` mode, decoupled from read-only packs):
- **Open Reading by Default**: Zero login friction for anyone on the local Wi-Fi/LAN.
- **Optional Lightweight Local Profiles**: Username + optional PIN/passphrase (Argon2id, local cookie, no internet) for personal **bookmarks**, **reading lists**, **reading progress**, **highlights**, and **margin notes**.
- **Post-Collapse Local Wiki / Field Notes**: Markdown authoring with append-only revision history (`wiki_revisions`), taxonomy tagging, and live FTS5 indexing so community knowledge appears right alongside Wikipedia and manuals.
- **Pi-Side Single-File Uploads**: Upload individual PDFs, EPUBs, Markdown, HTML, images, or MP4s via the web UI (rate-limited text extraction to stay within Pi RAM limits).

---

## 8. Unified Search & Civilization Taxonomy

- **Federated Query Fan-Out**: One search bar queries every mounted `.perg` pack + `library.db` + video transcripts + map places concurrently using bounded I/O workers, merging BM25-ranked results with faceted filters (Collection, Taxonomy, Media Type, Language).
- **Curated Civilization Taxonomy**:
  1. **Medicine & Health** (First Aid, Trauma, Infectious Disease, Midwifery, Dentistry, Sanitation, Pharmacology, Field Botany)
  2. **Water, Food & Agriculture** (Purification, Wells, Soil, Crops, Seed Saving, Preservation, Livestock, Foraging)
  3. **Shelter, Construction & Craft** (Carpentry, Masonry, Plumbing, Heating, Metallurgy, Blacksmithing, Textiles, Glass & Soap)
  4. **Energy, Electronics & Comms** (Solar/Wind, Batteries, Wiring, Motors/Generators, Amateur Radio, Optics, Repair)
  5. **Mechanical & Civil Engineering** (Hand/Machine Tools, Engines, Pumps, Hydraulics, Bridges/Rigging, Manufacturing)
  6. **Pure & Applied Sciences** (Math, Physics, Chemistry, Biology, Earth/Weather, Astronomy & Navigation, Reference Constants)
  7. **Computing & Software Bootstraps** (OS/Compiler Sources, Man Pages, RFCs, Hardware ISAs, Programming Q&A)
  8. **Literature, History, Law & Languages** (Gutenberg, Philosophy, Governance, Dictionaries, Language Courses, Sheet Music)
  9. **Education & Teaching** (K–12 & University Textbooks, Interactive Simulations, Instructional Videos)
  10. **Local & Community** (Offline Maps, Field Notes, Community Wiki, Personal Uploads)

---

## 9. Tiered "Library Keeper" AI Spectrum

Pergamon provides **models of all sorts** so every device—from a 1GB Raspberry Pi 3 up to a GPU homelab—gets an AI companion matched to its real hardware limits, **always grounded in mounted `.perg` packs via RAG + tool use** (never trusting small model weights blindly on life-critical facts).

### Hardware-to-Model Capability Matrix

| Tier | Target Hardware | RAM Footprint | Example Offline Models (GGUF) | Speed (est.) | What the Keeper Can Do |
|---|---|---:|---|---|---|
| **Tier 0: Pure Index** | Pi Zero 2W (512MB) / Ultra-minimal | 0 MB AI | *None* (Deterministic FTS5 + BM25) | Instant | Full library, search, taxonomy, maps, notes, wiki—zero AI overhead |
| **Tier 1: Micro Keeper** | **Pi 3 (1GB)** / Pi Zero 2W (tight) | ~150–450 MB | `SmolLM2-135M / 360M`, `Qwen2.5-0.5B`, `Qwen3-0.6B` (`Q4_K_M` / `IQ4_NL`) | ~5–8 tok/s (Pi 3) | **Focused micro-tasks**: natural-language query -> search keywords, short 2-sentence summary of a single paragraph, simple Q&A over 1 short passage (512–1024 ctx) |
| **Tier 2: Compact Keeper** | **Pi 4 / Pi 5 (4GB)** | ~1.0–2.2 GB | `Llama-3.2-1B / 3B`, `Gemma-3-1B`, `Qwen2.5-1.5B / 3B` (`Q4_K_M`) | ~8–18 tok/s | **Multi-passage RAG**: synthesizes answers across 3–5 retrieved passages, reliable inline citations, step-by-step repair/medical manual walkthroughs |
| **Tier 3: Scholar Keeper** | **Pi 5 (8GB/16GB)** / Mini PC / Laptop | ~5.0–10 GB | `Qwen2.5-7B / 14B`, `Llama-3.1-8B`, `Gemma-3-12B` + local embeddings (`bge-small` / `nomic-embed`) | ~6–30+ tok/s | **Deep Research Librarian**: hybrid semantic + keyword search (`.perg-vec`), multi-hop cross-book synthesis, tutoring at any grade level, drafting local wiki entries |
| **Tier 4: Archivist Suite** | Homelab / Desktop / GPU | 16 GB+ | **32B+ Reasoning LLM** + optional **Specialist Micro-Models**: `Whisper-tiny/base` (voice search), `Opus-MT/NLLB` (offline translation), **Small Vision-Language Model** (plant/rash/schematic photo ID) | 30–100+ tok/s | Full multimodal research station, offline translation of packs into local languages, visual identification grounded against botany/medical packs |

### Grounding, Safety & Sidecar Architecture
- **Sidecar Runner**: Pergamon talks to a local OpenAI-compatible HTTP server (`llama-server` from `llama.cpp`, or `ollama`)—running locally or on a stronger LAN host—so the core Rust binary stays tiny and dependency-free.
- **Tier-Aware Prompting**: Pergamon automatically adapts context window size, number of retrieved chunks, and tool complexity to the configured Keeper tier (e.g., Tier 1 sends 1 tight 300-word excerpt; Tier 3 runs multi-step search + 6 excerpts).
- **Mandatory Citations & Guardrails**: Every answer links directly to the source `.perg` pack + passage. High-stakes domains (Medicine, Chemistry, Electrical, Structural) always display a primary-source verification banner.
- **Universal UX**: Streams via SSE on modern browsers; falls back to plain HTML form POST on e-ink / no-JS browsers. Users can save any Keeper Q&A into personal notes or a local wiki draft.

---

## 10. Onboarding & Pre-Configured Web Downloader ("Build Your Ark")

Getting 50–800GB of curated knowledge onto a Pi should require **zero manual wrangling of raw dumps**. Pergamon ships with a **Web Configurator** (static site hosted on `pergamon.org` / GitHub Pages) and matching **`pergamon init` / `pergamon-get` CLI**:

### Interactive 5-Step Configurator Flow
1. **Choose Your Hardware**: `Pi Zero 2W` | `Pi 3` | `Pi 4` | `Pi 5` | `Mini PC / Laptop` | `Homelab Server`
   - *Auto-configures*: Binary architecture (`armv7` / `aarch64` / `x86_64`), SQLite RAM caps, worker thread count, and recommended AI Keeper tier.
2. **Choose Your Storage Budget**: `64 GB (Pocket Ark)` | `256 GB` | `500 GB` | `1 TB (Full Stronghold)` | `2 TB+`
   - Live capacity bar updates as packs are toggled.
3. **Choose Your Packs & Media Discipline**:
   - Presets: **Essential Survival Core (~64GB)**, **Complete Civilization Text+Diagrams (~180GB)**, **Full 500GB Stronghold**, **Full 1TB Pergamon Archive**.
   - Fine-grained toggles for each of the 10 Civilization Pillars + Media Tier (`Diagrams Only` vs. `+Essential ID Photos` vs. `+Instructional Video`).
4. **Choose Region & Languages**:
   - Select geographic region(s) for high-detail offline OSM vector maps + local climate/flora packs, plus primary/secondary languages.
5. **Choose Your Library Keeper AI Tier**:
   - Shows only models that fit the chosen hardware (with clear RAM & speed expectations) + optional specialist models (voice, translation, vision).

### Turnkey Outputs
The configurator generates:
- **1. Manifest File (`ark-manifest.toml`)**: Exact list of `.perg` packs, `.perg-map` files, `.gguf` models, BLAKE3 hashes, and generated `pergamon.toml` server config.
- **2. One-Line Resumable Downloader**:
  ```bash
  pergamon-get --manifest ark-manifest.toml --dest /mnt/pergamon-drive
  ```
  Supports **resumable HTTP mirrors + BitTorrent (P2P)** so community seeders share bandwidth, automatically verifies every BLAKE3 hash, and writes a ready-to-boot `pergamon.toml`.
- **3. Optional Pre-Configured Pi Image Recipe**: Generates a lightweight `cloud-init` / Raspberry Pi Imager custom config that installs the `pergamon` systemd service, auto-mounts the labeled USB drive, and configures co-existence ports cleanly.

### Distribution, Mirroring & Licensing Model
Official `.perg` packs are built once centrally (deterministically and reproducibly) and distributed via a **3-layer zero-egress hybrid model**:
1. **BitTorrent P2P (Primary)**: Every official `.perg` pack ships with a signed BLAKE3 manifest + `.torrent` / magnet link. Community seeders and homelabs naturally scale bandwidth as adoption grows.
2. **Free & Zero-Egress Origin WebSeeds**:
   - **Internet Archive (`archive.org`)** for free permanent hosting, bandwidth, and automatic torrent generation for public-domain and Creative Commons packs.
   - **Cloudflare R2** (optional fast origin mirror as community interest grows: **$0 egress fees**, paying only for storage).
   - **Community / University HTTP Mirrors**: Untrusted mirrors are safe because `pergamon-get` verifies every downloaded pack against the signed BLAKE3 manifest.
3. **Reproducible Builders & Strict Legal Hygiene**:
   - All `pergamon build` recipes remain 100% open source so anyone can rebuild packs from raw upstream sources if mirrors ever vanish.
   - Official distributed packs strictly contain cleanly licensed open/public-domain material (Public Domain, CC-BY / CC-BY-SA, ODbL, MIT/Apache/GPL), with full source provenance and license attribution embedded in `pack_meta`. Copyrighted or private materials remain strictly local user imports.

---

## 11. User Interface & Reading Experience

- **Warm Archival / Editorial Aesthetic**: One sans-serif family throughout—navigation, headings, and reading text alike (no serif fonts anywhere, including print)—with monospace for code/tables, and **zero external requests**.
- **Themes**: **Forest** (default — Pergamon Design System rag paper `#F5F1E8`, vellum `#E8E1D2`, gall ink `#161512`, deep oxide forest `#19382C` topbar & footer, strict 90° geometry), **White** (clean `#FFFFFF` with oxide forest accent), **Dark** (deep forest-charcoal night study), **Archival** (warm paper and terracotta ink), and **E-Ink High Contrast** (pure `#FFF`/`#000`, crisp borders, zero animations).
- **100% Server-Rendered HTML + CSS** with minimal progressive vanilla JS (works on Kindle/Kobo e-ink and ancient phones).
- **Home Page & Navigation**:
  - **Unified Search Bar** front and center + **10 Civilization Pillars** taxonomy grid.
  - **Emergency Quick-Access Strip**: Subtle, admin-configurable 1-tap strip pinned near the top for high-stress situations (Water Purification, Trauma/First Aid, Fire/Shelter, Radio Frequencies, Local Map) so life-saving guides never require typing.
- **Layout & Navigation Conventions** (every page follows these so the library reads as one application):
  - **One outer width**: The top bar and every page shell (`.wrap`, `.ws-shell`, and page-local shells such as Keeper and Video) are capped by the single `--page-max` token (`1200px`), so the logo and page content share the same left and right edges on every page. Templates never hardcode a shell width.
  - **Two inner measures**: Long-form reading sheets (reader, field notes, upload detail) are a centred `--measure` column (`780px`). Single-column list and form pages (`.wrap-text`: topics, bookmarks, notes) stay left-aligned to the logo with content capped at `--text-max` (`860px`). Grid pages (home, admin, upload, profiles) use the full width.
  - **One sidebar layout**: Any page with a sidebar (Search filters, Reader outline, Maps, Keeper chats, and all four Field Notes pages, whose sidebar lists recently updated notes and the "New Field Note" action) uses the shared workspace shell—`.ws-shell` with a tinted, full-height `.ws-sidebar` on the left (plain-text `sb-head` title—never a link, since the top nav already navigates—then `sb-section` / `sb-label` groups) and the page content in `.ws-main`. Pages never build their own boxed or card-style sidebar. Once the sidebar stacks above the content (`≤ 960px`), long sidebar lists are hidden (`sb-desktop-only`) so content stays on the first screen.
  - **Top bar**: Logo on the left, global search on the page centre line (hidden on Home, where the hero search replaces it), primary nav on the right. Primary nav is limited to reading destinations—**Library**, **Field Notes**, **Maps**, and **Keeper** when available. Utility destinations (Bookmarks, My Notes, Upload, Profiles, System & Mounted Packs) live in the menu, which marks the current page and ends with the reading-theme switch. The menu button is a three-line menu icon with a visible "Menu" label at every width—never an icon that reads as "theme" or "settings" only.
  - **Small screens** (`≤ 720px`): The primary nav collapses into the zero-JS `<details>` menu, which then also lists the primary destinations; the search box takes the freed width. Nothing in the top bar may overflow at `360px`.
  - **Page header**: Every non-home page has a `page-head` (title + one-line subtitle on the left, `page-actions` on the right). Top-level pages (one step below Home: Search, Topic, Maps, Keeper, Field Notes, Upload, Bookmarks, Notes, Profiles, System) start directly with the title—a "Library / X" breadcrumb would only repeat the title beneath it. Breadcrumbs appear only on nested pages, where they show the parent path (e.g. `Library / Field Notes / <note> / History`, `Library / Uploads / <file>`). There are no "Back to Library" buttons—the logo and Library link already go home. `page-actions` holds actions only (New, Edit, Cancel, Rescan). Keeper follows the same pattern, with the chat title as the page title and its status pills as `page-actions`. Reader and video shells keep a single "← Library" link at the top of their sidebar instead of a breadcrumb.
  - **Shared primitives over inline styles**: Status colours use pill classes (`pill-ok`, `pill-danger`); new components belong in `archival.css`, not page-local `<style>` blocks.
  - **Versioned stylesheet**: `base.html` links `/static/archival.css?v=<content hash>` (first 12 hex chars of the stylesheet's BLAKE3 hash), so any CSS change gets a new URL and a browser never renders new markup against its cached copy of the old CSS.
- **Viewers & Cross-Pack Discovery**:
  - **Book & Article Reader**: `65–72ch` measure, collapsible TOC, chapter navigation, margin notes, highlights, bookmarks.
  - **"Related Across Your Library" Sidebar**: Lightweight automatic cross-pack discovery—when reading any article, Pergamon runs a fast bounded lookup by shared taxonomy + title/key terms across all other mounted packs (e.g., linking a Wikipedia medical article directly to *Where There Is No Doctor*, *Survivor Library* manuals, Stack Exchange threads, and instructional videos) with zero extra storage overhead.
  - **Printable Field Sheets**: Clean `@media print` CSS + single-file HTML export for printing emergency manuals.
  - **Offline Vector Map Viewer**: PMTiles viewer + gazetteer search + coordinate lookup + links to nearby articles.
  - **Instructional Video Player**: HTML5 `<video>` with HTTP Range streaming + clickable, search-linked VTT transcripts.

---

## 12. Resilience, Data Integrity & Sneakernet Sync

- **Bit-Rot Detection**: `pergamon verify /mnt/drive/packs/` checks BLAKE3 hashes across all `.perg` solid blocks and companion media files; status dashboard reports drive health and RAM usage.
- **Power-Loss Safety**: `.perg` packs are mounted strictly read-only; `library.db` uses SQLite WAL with safe fsync checkpoints.
- **Easy Cloning**: Because packs are immutable files, cloning an entire library to a spare drive is a plain `rsync` / `cp`.
- **Sneakernet Sync (`.perg-delta`)**: Export local wiki articles, revisions, and opted-in public notes/uploads to a USB stick (`pergamon sync export`) and merge cleanly into another Pergamon Pi (`pergamon sync import`) with UUIDv7 IDs and non-destructive side-by-side conflict handling.

---

## 13. Tech Stack & Crate Selection

| Layer | Choice | Rationale |
|---|---|---|
| **Language** | **Rust** (Edition 2024) | ~10–25 MB RSS idle, zero GC pauses, memory-safe, fastest multi-core desktop pack builder |
| **Web Server** | `axum` + `tokio` | Native HTTP `206` Range streaming (video & PMTiles), SSE streaming (Keeper), bounded thread pool |
| **Database & Search** | `rusqlite` (bundled SQLite3 + `FTS5`) | Self-contained, strict `PRAGMA cache_size` control, 50-year format survivability |
| **Compression** | `zstd` (dictionary + solid-block framing) + optional `lzma`/`xz` cold transfer | Best decompression speed-to-ratio on ARMv7/AArch64 |
| **Hashing / Integrity** | `blake3` | SIMD-accelerated content addressing and bit-rot verification |
| **HTML Templating & Assets** | `askama` + `rust-embed` | Compile-time templates, zero external runtime files |
| **Cross-Compilation** | `cargo-zigbuild` / `cross` | Static binaries for `armv7` (Pi 3), `aarch64` (Pi 3/4/5/Zero 2W), `x86_64` |

---

## 14. Phased Implementation Roadmap

### Phase 1 — Core Archival Engine & Compression Pipeline (MVP)
- [x] Rust workspace (`pergamon-core`, `pergamon-server`, `pergamon-build`, `pergamon-cli`).
- [x] `.perg` v1 SQLite schema + topic-sorted **solid-block Zstd** + dictionary trainer + BLAKE3 verifier (`pergamon verify`).
- [x] First pack builders: `gutenberg`, `wikipedia` (with HTML distillation & media-tier policy), and `folder` (Markdown/HTML/PDF + OCR pipeline for survival/medical manuals).
- [x] Federated FTS5 unified search + Civilization Taxonomy browser.
- [x] Warm archival UI (Light / Dark / E-Ink), Book/Article reader, printable field sheets.
- [x] ARMv7/AArch64 static binary benchmarked on <64MB RAM.

### Phase 2 — Study Tools, Local Wiki & Onboarding Configurator
- [x] `library.db`: optional local profiles, bookmarks, reading progress, highlights, margin notes.
- [x] Post-collapse local wiki authoring (Markdown + revision history + FTS5) & Pi-side single-file uploads.
- [x] Static **"Build Your Ark" Web Configurator** + `pergamon-get` resumable HTTP/BitTorrent manifest downloader.

### Phase 3 — Rich Media, Maps, Full Corpus Builders & Sneakernet Sync
- [x] Additional builders: `stackexchange`, `cd3wd`, `survivor-library` (OCR + diagram extractor), `video` (AV1/H.264 + VTT transcript indexing), `maps` (PMTiles + gazetteer).
- [x] Offline vector map viewer & Range-streaming video player with clickable transcripts.
- [x] Sneakernet `.perg-delta` USB export/import with conflict-safe merging.

### Phase 4 — Tiered "Library Keeper" AI Companion
- [x] OpenAI-compatible sidecar client (`llama-server` / `ollama`) with tier-aware context & prompt profiles (Tier 1 Micro 135M–0.5B -> Tier 4 Archivist + Specialist models).
- [x] Grounded RAG + tool-calling loop with mandatory inline citations & safety banners.
- [x] Optional `.perg-vec` compact quantized embedding sidecars for Tier 3+ hybrid search.
- [x] Keeper UI (SSE streaming + no-JS e-ink fallback + "Save to Notes / Local Wiki").

---

## 15. License

- **License**: **AGPL-3.0** — guarantees Pergamon and any modified Pergamon web server deployments stay open source and freely available to humanity. See [LICENSE](./LICENSE).
