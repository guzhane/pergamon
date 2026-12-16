# Pergamon — Project Roadmap & Tickets

Companion execution plan for [SPEC.md](./SPEC.md). All work is broken into **7 Sections (Epics)** and **44 Concrete Tickets** ordered by dependency, with priority, rough size, dependencies, and clear acceptance criteria.

---

## Milestone Overview

| Milestone | Sections Covered | Goal | Exit Criteria |
|---|---|---|---|
| **M1 — Core Archival Engine (MVP)** | Sections 0, 1, 2 (Core), 3 (Core) | Build & serve `.perg` packs on a Raspberry Pi 3 under 64MB RSS | `pergamon build` packs Gutenberg + Simple Wikipedia + sample manuals; `pergamon serve` runs on Pi 3 (<64MB RSS) with unified search, taxonomy, Emergency Strip, reader, and E-Ink theme |
| **M2 — Living Library & Study Tools** | Section 4 | Post-collapse authoring, study tools, and sneakernet sharing | Profiles, bookmarks, highlights, revisioned local wiki, Pi-side uploads, and `.perg-delta` USB sync between two instances |
| **M3 — Full Corpus, Maps & Video** | Section 2 (Full), Section 3 (Media/Maps) | Complete 10-Pillar civilization builders + offline maps & video | Survivor Library/CD3WD OCR builder, Stack Exchange, PMTiles vector map viewer, Range-streaming video + searchable transcripts |
| **M4 — Tiered "Library Keeper" AI** | Section 5 | Optional local AI librarian scaled from Pi 3 (0.5B) to Homelab (32B+) | Grounded RAG with mandatory citations works on Tier 1–4 hardware; gracefully hidden on Tier 0 |
| **M5 — Plug-and-Play Distribution** | Section 6 | Anyone can build & boot an Ark with zero manual wrangling | "Build Your Ark" web configurator, `pergamon-get` BitTorrent/WebSeed downloader, Kiosk + Ark Hotspot Pi image recipe |
| **M6 — Pergamon Live USB** | Section 9 | Single bootable 256 GB USB stick that also works in Pi (Mode B) & Linux host (Mode C) | Lean Debian + `cog` x86_64 image (`< 450 MiB`), `--profile auto`, portable Keeper sidecar, `--index-mode` hybrid FTS5, and `pergamon-flash` with offline cloning |
| **M7 — Pergamon Imager** | Section 10 | Everyday-user cross-platform desktop flasher (Windows/macOS/Linux) with Option A exFAT+ext4 layout | Native-feeling Tauri v2 Imager flashes bootable USB, streams & resumes 150–700 GB packs directly to `PERGAMON` (exFAT) with BLAKE3 verification, supports offline cloning and `pergamon://` handoff |

### Ticket Legend
- **Priority**: `P0` (Critical path / MVP blocker) · `P1` (Core feature) · `P2` (Enhancement / later phase)
- **Size**: `S` (< 1 day) · `M` (1–3 days) · `L` (3–5+ days)
- **Status**: `[ ]` Todo · `[/]` In Progress · `[x]` Done

---

## Section 0 — Repository, Licensing & Toolchain Foundation

### `[x]` PGM-001 — Initialize Rust Workspace & Crate Layout
- **Priority**: `P0` · **Size**: `S` · **Depends on**: None
- **Scope**: Create Cargo workspace with `crates/pergamon-core`, `crates/pergamon-build`, `crates/pergamon-server`, and `crates/pergamon-cli` (single unified `pergamon` binary).
- **Acceptance Criteria**:
  - `cargo check --workspace` and `cargo test --workspace` pass cleanly.
  - Shared workspace dependencies pinned (`rusqlite` with `bundled` + `fts5`, `zstd`, `blake3`, `axum`, `tokio`, `askama`, `serde`, `toml`).

### `[x]` PGM-002 — AGPL-3.0 License, README & Contributor Docs
- **Priority**: `P0` · **Size**: `S` · **Depends on**: `PGM-001`
- **Scope**: Add `LICENSE` (AGPL-3.0), `README.md` summarizing the vision/architecture/quick-start, and `CONTRIBUTING.md`.
- **Acceptance Criteria**:
  - `LICENSE` contains full AGPL-3.0 text; `Cargo.toml` workspace metadata declares `license = "AGPL-3.0-only"`.
  - `README.md` links to `SPEC.md` and `ROADMAP.md`.

### `[x]` PGM-003 — Configuration System (`pergamon.toml` & CLI Flags)
- **Priority**: `P0` · **Size**: `S` · **Depends on**: `PGM-001`
- **Scope**: Implement typed config loader (`pergamon.toml` + env vars + CLI overrides) covering bind address/port, packs directory, data directory, RAM/worker limits, Emergency Quick-Access links, and optional Keeper endpoint.
- **Acceptance Criteria**:
  - Sensible defaults work with zero config file (`pergamon serve --packs ./packs --data ./data`).
  - Hardware presets (`--profile pi-zero`, `pi3`, `pi4`, `pi5`, `desktop`) auto-tune Tokio workers and SQLite cache sizes.

### `[x]` PGM-004 — Cross-Compilation & CI Pipeline (ARMv7 / AArch64 / x86_64)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-001`
- **Scope**: Set up GitHub Actions CI (lint, test, fmt) and static release builds via `cargo-zigbuild` / `cross` for `armv7-unknown-linux-musleabihf` (Pi 3), `aarch64-unknown-linux-musl` (Pi 3/4/5/Zero 2W), and `x86_64-unknown-linux-musl`.
- **Acceptance Criteria**:
  - CI runs `cargo test` and `cargo clippy` on every push.
  - Release workflow produces working static ARMv7 and AArch64 binaries with bundled SQLite3.

---

## Section 1 — `.perg` Archival Format & Extreme Compression Engine

### `[x]` PGM-101 — `.perg` v1 SQLite Schema & Manifest API
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-001`
- **Scope**: Implement `.perg` SQLite v1 DDL (`pack_meta`, `zstd_dicts`, `solid_blocks`, `documents`, `blobs`, `asset_paths`, `document_taxonomy`, contentless `fts_documents`, `integrity_chunks`) with `application_id = 0x50455247` (`"PERG"`).
- **Acceptance Criteria**:
  - Creating and opening a `.perg` file validates `application_id` and `format_version = "1"`.
  - Read-only opener enforces `SQLITE_OPEN_READONLY` and configurable `PRAGMA cache_size`.

### `[x]` PGM-102 — Topic-Sorted Solid-Block Zstd Writer & Dictionary Trainer
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-101`
- **Scope**: Build streaming pack writer that trains a domain Zstd dictionary (`zstd::dict::from_samples`, ~112KB), sorts documents by `(taxon_slug, slug)`, packs them into 64KB–256KB solid Zstd frames (level 19–22), and records `(block_id, block_offset, block_length)` per document.
- **Acceptance Criteria**:
  - Benchmarks demonstrate substantial compression gains over per-article gzip/zstd on a sample Wikipedia/Gutenberg corpus.
  - Every written document round-trips byte-for-byte identically.

### `[x]` PGM-103 — Low-RAM Solid-Block Reader & Bounded LRU Cache
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-102`
- **Scope**: Implement fast random-access document decompression from `solid_blocks` with a tiny, byte-bounded LRU cache of decompressed blocks (e.g., 4MB max on Pi 3).
- **Acceptance Criteria**:
  - Single-article read + decompress completes in `< 5ms` on ARMv7/Pi 3 hardware.
  - Peak memory stays strictly within configured LRU byte cap under concurrent reads.

### `[x]` PGM-104 — Content-Addressed BLAKE3 Blob Store & `pergamon verify`
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-101`
- **Scope**: Implement deduplicated BLAKE3 blob storage (`blobs` + `asset_paths`), pack `root_hash` calculation, `integrity_chunks` population, and the `pergamon verify <path>` CLI command (verifying both `.perg` blocks and companion `.media/` files).
- **Acceptance Criteria**:
  - Identical assets inserted twice are stored once.
  - Flipping a single byte in a `.perg` solid block or media file causes `pergamon verify` to fail with a clear diagnostic pointing to the corrupted chunk.

### `[x]` PGM-105 — HTML Semantic Distiller & Media-Tier Classifier
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-104`
- **Scope**: Build HTML sanitizer/distiller (strips navboxes, inline styles, tracking/chrome -> minimal semantic HTML) and media pipeline supporting `text`, `diagrams`, `standard`, and `full` tiers (SVG minification, 1-bit/4-bit lossless WebP/PNG for line art, capped AVIF/WebP for essential ID photos, alt-text fallback for dropped decorative photos).
- **Acceptance Criteria**:
  - Distilled Wikipedia/Gutenberg HTML is valid, clean, self-contained, and significantly smaller than source HTML.
  - Media tier flag (`--media diagrams` vs `--media standard`) deterministically filters and transcodes images.

### `[x]` PGM-106 — Optional `.perg.cold` Ultra-Compressed Transfer Wrapper
- **Priority**: `P2` · **Size**: `M` · **Depends on**: `PGM-104`
- **Scope**: Implement `pergamon pack-cold` / `pergamon unpack-cold` using extreme LZMA2 (with pluggable codec header for future lightweight neural decoders) for minimal-bandwidth downloads that unpack into fast-serving `.perg` files.
- **Acceptance Criteria**:
  - Round-trip `pack-cold` -> `unpack-cold` produces a byte-identical `.perg` file verified by BLAKE3.

---

## Section 2 — Pack Builders & Civilization Corpus Ingestion

### `[x]` PGM-201 — Shared Builder SDK & Civilization Taxonomy Mapper
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-102`, `PGM-105`
- **Scope**: Define the canonical 10-Pillar Civilization Taxonomy tree in `pergamon-core` and a reusable builder pipeline (parallel parsing, progress reporting, taxonomy keyword/category mapping, FTS5 indexing, `VACUUM` + `ANALYZE` finalization).
- **Acceptance Criteria**:
  - All builders share one consistent CLI progress UI, metadata schema, and taxonomy validation.

### `[x]` PGM-202 — `pergamon build folder` (Markdown, HTML & PDF Manuals)
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-201`
- **Scope**: Generic directory packager for survival/medical/engineering collections (e.g., Hesperian guides, FEMA/USDA manuals, local docs). Supports Markdown, HTML, plain text, and PDF text extraction (plus optional OCR hook).
- **Acceptance Criteria**:
  - Pointing `pergamon build folder` at a mixed directory of Markdown + PDFs produces a searchable, verified `.perg` pack with auto-generated TOC.

### `[x]` PGM-203 — `pergamon build gutenberg` (Project Gutenberg & Standard Ebooks)
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-201`
- **Scope**: Ingest Project Gutenberg / Standard Ebooks EPUBs & HTML catalogs into normalized `book` + `chapter` documents, preserving author, year, cover art (compressed), TOC, and mapping subjects to Literature/History/Science taxonomy.
- **Acceptance Criteria**:
  - Successfully packages a 100-book test set into a single `.perg` pack with working chapter navigation, cover thumbnails, and full-text search.

### `[x]` PGM-204 — `pergamon build wikipedia` (ZIM / XML Dump Ingestor)
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-201`, `PGM-105`
- **Scope**: Ingest Wikipedia (and Wikimedia sister projects: Wiktionary, WikiMed, Wikibooks, Wikisource, Wikivoyage) from Kiwix ZIM or Wikimedia XML dumps into distilled `.perg` packs with configurable media tier (`text` / `diagrams` / `standard`).
- **Acceptance Criteria**:
  - Successfully builds Simple English Wikipedia and WikiMed into `.perg` packs with working internal wikilinks, infoboxes, and diagrams.

### `[x]` PGM-205 — `pergamon build manuals` (Survivor Library & CD3WD OCR Pipeline)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-202`
- **Scope**: Specialized desktop builder for scanned antique PDFs (*Survivor Library*) and structured appropriate-tech archives (*CD3WD*, *Appropedia*): layout-aware OCR (e.g., Tesseract/OCRmyPDF integration) + diagram region cropping into 1-bit/4-bit lossless images.
- **Acceptance Criteria**:
  - Shrinks a sample batch of scanned *Survivor Library* PDFs by >10× while preserving readable illustrations and full-text searchability.

### `[x]` PGM-206 — `pergamon build stackexchange` (Technical Q&A Ingestor)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-201`
- **Scope**: Parse Stack Exchange XML dumps (`Posts.xml`, `Comments.xml`, `Tags.xml`) into compact `qa` documents (question + top accepted/voted answers, code blocks preserved, tag -> taxonomy mapping).
- **Acceptance Criteria**:
  - Packages a full Stack Exchange site dump (e.g., Electronics or Gardening) into a searchable `.perg` pack with vote metadata and accepted-answer highlighting.

### `[x]` PGM-207 — `pergamon build video` (Curated Video + VTT Transcript Packager)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-201`
- **Scope**: Package instructional videos (Khan Academy, medical/repair guides) with optional FFmpeg transcode profile (360p–480p H.264/AV1 + Opus 24–32kbps), storing verified MP4s in `<pack>.media/<blake3>.mp4` and indexing full VTT transcripts into `fts_documents`.
- **Acceptance Criteria**:
  - Searching a phrase spoken in a video returns the video document with a timestamped snippet.

### `[x]` PGM-208 — `pergamon build maps` (PMTiles + Offline Gazetteer Packager)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-201`
- **Scope**: Validate/bundle regional or world OpenStreetMap `.perg-map` (PMTiles) archives and generate a paired `.perg` gazetteer pack (cities, towns, rivers, peaks, coordinates, elevation, links to Wikipedia slugs).
- **Acceptance Criteria**:
  - Searching a town or landmark in unified search returns a `place` result that opens directly at those coordinates on the offline map.

---

## Section 3 — Core Web Server, Unified Search & Archival UI

### `[x]` PGM-301 — Pack Auto-Discovery, Hot-Mount Registry & Bounded Handle Pool
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-103`, `PGM-003`
- **Scope**: Scan configured `/packs/` directory on startup (and via admin rescan), validate `.perg` headers, mount read-only SQLite handles behind an LRU pool with strict per-handle cache caps.
- **Acceptance Criteria**:
  - Dropping a new `.perg` file into `/packs/` and triggering rescan makes it immediately searchable without restarting the server.
  - Mounting 15+ packs stays strictly within the Pi 3 RAM budget.

### `[x]` PGM-302 — Unified Federated FTS5 Search & Faceted Filtering
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-301`
- **Scope**: Implement bounded-concurrency query fan-out across all mounted `.perg` packs + `library.db`, BM25 cross-pack score normalization, snippet extraction, and filters by Collection, Taxonomy, Media Type, and Language.
- **Acceptance Criteria**:
  - Single search bar returns ranked, merged results across Gutenberg, Wikipedia, and Manuals in `< 150ms` on Pi 3.
  - Works with zero JavaScript via standard `GET /search?q=...` form submission.

### `[x]` PGM-303 — Home Page, Civilization Taxonomy Browser & Emergency Quick-Access Strip
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-301`, `PGM-302`
- **Scope**: Build the landing page (Unified Search Bar, admin-configurable 1-tap **Emergency Quick-Access Strip**, 10 Civilization Pillars grid with live document counts) and drill-down taxonomy pages (`/topic/<slug>`).
- **Acceptance Criteria**:
  - Emergency Quick-Access items are configurable in `pergamon.toml` and gracefully link to matching mounted docs/maps.
  - Taxonomy pages paginate cleanly and show content across all mounted packs.

### `[x]` PGM-304 — Warm Archival UI System & Themes (Light / Dark / E-Ink)
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-001`
- **Scope**: Create `askama` base layout, self-hosted typography (serif/sans/mono embedded via `rust-embed`), and zero-CDN CSS implementing **Archival Light**, **Night Study Dark**, and **E-Ink High Contrast** themes (cookie-persisted, server-rendered toggle).
- **Acceptance Criteria**:
  - Zero external network requests (verified in browser DevTools Network tab).
  - E-Ink mode uses pure `#FFF`/`#000`, crisp 1px borders, zero transitions/shadows, and works with JS completely disabled.

### `[x]` PGM-305 — Book & Article Reader + Printable Field Sheets
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-301`, `PGM-304`
- **Scope**: Build `/read/<pack>/<slug>` reader with `65–72ch` measure, collapsible TOC, book chapter prev/next navigation, internal asset/image serving (`/asset/<pack>/<path>`), clean `@media print` CSS, and a **"Download Field Sheet"** single-file self-contained HTML export.
- **Acceptance Criteria**:
  - Multi-chapter Gutenberg books and diagram-heavy Wikipedia/manual articles render cleanly on mobile, desktop, and e-ink.
  - Exported single-file field sheet opens completely offline with embedded base64 diagrams and source/hash footer.

### `[x]` PGM-306 — "Related Across Your Library" Cross-Pack Discovery Sidebar
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-302`, `PGM-305`
- **Scope**: When viewing any document, run a fast, bounded cross-pack lookup using the document's taxonomy slugs and title keywords to surface top related items from *other* mounted packs (e.g., manuals, Q&A, books, videos).
- **Acceptance Criteria**:
  - Adds `< 30ms` overhead (or lazy-loads cleanly / server-renders within budget) and never links back to the same document.

### `[x]` PGM-307 — HTTP Range Media Streaming & Transcript-Synced Video Player
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-301`, `PGM-207`
- **Scope**: Implement zero-copy HTTP `206 Partial Content` streaming for companion `.media/` video files and a native HTML5 `<video>` viewer with clickable, search-highlighted VTT transcript sidebar (gracefully degrades to plain video + text transcript without JS).
- **Acceptance Criteria**:
  - Seeking inside a 200MB MP4 works smoothly on phones/desktops with `< 2MB` server RAM usage.

### `[x]` PGM-308 — Offline Vector Map Viewer (PMTiles)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-301`, `PGM-208`
- **Scope**: Serve `.perg-map` (PMTiles) over HTTP Range requests with a self-hosted offline map viewer (`/maps`), coordinate display, gazetteer search box, and click-through links to nearby Wikipedia/local wiki entries.
- **Acceptance Criteria**:
  - Pan/zoom works 100% offline with zero external tile/glyph/sprite requests.

### `[x]` PGM-309 — System Status, Drive Health & Pack Admin Page
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-301`, `PGM-104`
- **Scope**: Build `/admin` dashboard showing mounted packs, sizes, licenses, last BLAKE3 verification status, disk free space, live process RSS memory, and a "Rescan Packs" action.
- **Acceptance Criteria**:
  - Accurately reports mounted packs, disk usage, and RSS memory on Linux/Pi.

### `[x]` PGM-310 — Unified Page Layout, Short Primary Nav & Shared Page Header
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-304`
- **Scope**: Give every page one outer width and one header pattern (SPEC §11 "Layout & Navigation Conventions"): shared `--page-max` / `--measure` / `--text-max` width tokens for the top bar and all page shells, a centred top-bar search, a primary nav limited to Library / Field Notes / Maps (+ Keeper), utility links (Upload, Bookmarks, Notes, Profiles, System) in the menu, a zero-JS collapsed menu below 720px, `page-head` + `page-actions` on every non-home page (breadcrumbs only on nested pages), one shared sidebar layout (`.ws-shell` / `.ws-sidebar`) for Search, Reader, Maps, Keeper, and Field Notes, sans-serif reading text everywhere (no serif fonts), and a versioned stylesheet URL.
- **Acceptance Criteria**:
  - The logo, top-bar edges, and page content share the same left/right edges on every page; no template hardcodes a shell width.
  - The top-bar search box sits on the page centre line at desktop widths and fills the bar on phones.
  - At 390px wide nothing in the top bar overflows; every primary destination is reachable from the labelled "Menu" button with JS disabled.
  - Single-column list and form pages keep body text to roughly 120 characters per line or fewer.
  - Keeper, Maps, and Field Notes are visually the same kind of page: same sidebar, same title row, same outer width.
  - Renders cleanly in Archival Light, Night, and E-Ink themes; print output is unchanged.

### `[x]` PGM-311 — Shared Stylesheet for Keeper, Maps & Video Pages
- **Priority**: `P2` · **Size**: `M` · **Depends on**: `PGM-310`
- **Scope**: Move the page-local `<style>` blocks in `keeper.html`, `maps.html`, and `video.html` into `archival.css` using the shared primitives, replace repeated inline `style=` attributes (Admin, wiki history, Notes) with classes, and render the Keeper nav link once from `base.html` instead of two copy-pasted blocks per template.
- **Acceptance Criteria**:
  - No page template contains a `<style>` block; Keeper, Maps, and Video look unchanged in all three themes.

### `[x]` PGM-312 — Small-Screen & Safety Polish for Search, Reader & Destructive Actions
- **Priority**: `P2` · **Size**: `M` · **Depends on**: `PGM-310`
- **Scope**: Collapse the search filter panel and the reader's table of contents on phones so results/content are on the first screen, add a zero-JS confirmation step before deleting an upload or a note, stop the Maps page writing its gazetteer query into the global library search box, give signed-out Bookmarks/Notes one shared prompt card, and replace the menu's gear icon with one that reads as "menu" on desktop.
- **Acceptance Criteria**:
  - On a 390px screen the first search result and the article title are visible without scrolling.
  - Deleting an upload or note takes two deliberate actions and works with JS disabled.

### `[x]` PGM-313 — Clean List Excerpts
- **Priority**: `P2` · **Size**: `S` · **Depends on**: `PGM-302`
- **Scope**: Topic and search result excerpts currently repeat the document title and run headings together ("Water Filtration Basics Overview Clean water…"); generate excerpts from body text only, skipping the title and heading lines.
- **Acceptance Criteria**:
  - No excerpt on `/topic/<slug>` or `/search` begins with the document's own title.

---

## Section 4 — Local State, Study Tools, Post-Collapse Authoring & Sneakernet Sync

### `[x]` PGM-401 — `library.db` WAL Schema & Optional Lightweight Local Profiles
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-301`
- **Scope**: Implement `/data/library.db` (SQLite WAL) with schema for local profiles (username + optional Argon2id PIN/passphrase, HTTP-only session cookie), ensuring full open reading when signed out.
- **Acceptance Criteria**:
  - Anonymous users can read/search everything without logging in.
  - Creating/switching local profiles works 100% offline with zero external auth dependencies.

### `[x]` PGM-402 — Bookmarks, Reading Lists & Reading Progress
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-401`, `PGM-305`
- **Scope**: Add one-click bookmarking, custom reading lists (e.g., "Emergency Medical"), and persistent reading progress (last chapter/scroll/video timestamp) per profile.
- **Acceptance Criteria**:
  - Works via plain HTML POST (no JS required) and shows a "Continue Reading" strip for signed-in users.

### `[x]` PGM-403 — Text Highlights & Margin Notes
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-401`, `PGM-305`
- **Scope**: Store highlights and margin notes anchored by `(pack_id, slug, text_quote, prefix, suffix)` so annotations survive minor formatting updates; display inline in the reader and as a searchable "My Notes" index.
- **Acceptance Criteria**:
  - Users can add, edit, delete, and search their own margin notes and highlights.

### `[x]` PGM-404 — Post-Collapse Local Wiki & Field Notes (With Revision History)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-401`, `PGM-302`
- **Scope**: Build `/wiki` Markdown authoring UI with append-only revision history (`wiki_revisions`), taxonomy tagging, diff/history view, and live indexing into `library.db`'s FTS5 table so local community knowledge appears in unified search.
- **Acceptance Criteria**:
  - Creating or editing a local wiki article makes it immediately searchable alongside Wikipedia and manuals.
  - Previous revisions can be inspected and restored cleanly.

### `[x]` PGM-405 — Pi-Side Single-File Upload Importer
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-401`, `PGM-404`
- **Scope**: Allow uploading individual PDF, EPUB, Markdown, HTML, images, or MP4s through `/upload` into `/data/uploads/<blake3>`, with memory-bounded background text extraction into `library.db` FTS5.
- **Acceptance Criteria**:
  - Uploading a PDF or EPUB on a Pi 3 indexes it without exceeding RAM limits and makes it readable/searchable immediately.

### `[x]` PGM-406 — Sneakernet Sync (`.perg-delta` USB Export & Conflict-Safe Import)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-404`, `PGM-405`
- **Scope**: Implement `pergamon sync export` and `pergamon sync import` (plus Admin UI upload/download) packaging local wiki articles, revisions, and opted-in public annotations/uploads into a BLAKE3-verified `.perg-delta` bundle with UUIDv7 IDs.
- **Acceptance Criteria**:
  - Exporting from Pi A and importing on Pi B merges new articles seamlessly.
  - Concurrent edits to the same wiki slug create a visible side-by-side conflict revision without dropping either author's work.

---

## Section 5 — Tiered "Library Keeper" AI Companion

### `[x]` PGM-501 — OpenAI-Compatible Sidecar Client & Capability Auto-Detection
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-003`
- **Scope**: Build async HTTP client for local `llama-server` / `ollama` (`/v1/chat/completions`, `/v1/embeddings`, `/health`) supporting configurable hardware tiers (`tier0`–`tier4`) and automatic graceful hiding when unreachable or disabled.
- **Acceptance Criteria**:
  - When unconfigured or offline, zero Keeper UI elements render and zero background overhead occurs.

### `[x]` PGM-502 — Tier-Aware Grounded RAG & Tool-Calling Orchestrator
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-501`, `PGM-302`
- **Scope**: Implement retrieval-augmented Q&A pipeline that adapts context budget and prompt complexity by tier (Tier 1 Micro 135M–0.5B: 1 concise excerpt; Tier 2 Compact 1B–3B: 3–5 passages; Tier 3+ Scholar: multi-step FTS/vector retrieval), enforcing clickable inline citations (`[Pack: Title]`) and high-stakes medical/engineering safety banners.
- **Acceptance Criteria**:
  - Every Keeper answer cites verifiable mounted documents or explicitly states no source was found.
  - Tier 1 prompt stays within a strict 512–1024 token context so `Qwen2.5-0.5B` runs smoothly on Pi 3.

### `[x]` PGM-503 — Library Keeper Web UI (SSE Streaming + E-Ink Fallback)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-502`, `PGM-304`
- **Scope**: Build `/keeper` chat view and inline "Ask the Keeper" search sidebar with SSE token streaming on modern browsers, plain HTML form POST fallback on e-ink/no-JS browsers, clickable citations, and a **"Save to Notes / Local Wiki"** button.
- **Acceptance Criteria**:
  - Streams tokens smoothly on desktop/mobile and completes cleanly without JavaScript on e-ink.

### `[x]` PGM-504 — Optional `.perg-vec` Quantized Embedding Sidecar (Tier 3+)
- **Priority**: `P2` · **Size**: `L` · **Depends on**: `PGM-502`, `PGM-101`
- **Scope**: Define optional `.perg-vec` companion file storing int8/binary quantized passage embeddings alongside `.perg` packs, enabling hybrid semantic + BM25 search on Tier 3/4 hosts.
- **Acceptance Criteria**:
  - Hybrid search improves conceptual recall on natural-language queries while remaining 100% optional (packs work identically without `.perg-vec`).

### `[x]` PGM-505 — Offline GGUF Model Registry & Tier 4 Specialist Hooks
- **Priority**: `P2` · **Size**: `M` · **Depends on**: `PGM-501`
- **Scope**: Scan `/models/*.gguf` with manifest metadata (tier, RAM requirement, recommended `llama-server` flags) and add pluggable sidecar hooks for Tier 4 specialists (Whisper voice-to-search, Opus-MT offline translation, Vision-Language plant/schematic ID).
- **Acceptance Criteria**:
  - Admin page lists detected offline GGUF models on the USB drive and verifies their BLAKE3 checksums.

---

## Section 6 — Deployment Modes, Pi Benchmarking & "Build Your Ark" Onboarding

### `[x]` PGM-601 — LAN Co-existence Systemd Unit & mDNS (`pergamon.local`)
- **Priority**: `P0` · **Size**: `S` · **Depends on**: `PGM-003`, `PGM-301`
- **Scope**: Ship production systemd unit (`MemoryMax=128M`, `Nice=10`), Avahi/mDNS service definition (`pergamon.local`), and configurable reverse-proxy/port documentation for co-existing cleanly alongside other Pi services.
- **Acceptance Criteria**:
  - `pergamon.service` starts reliably on boot, auto-waits for external USB mount, and advertises `http://pergamon.local:<port>`.

### `[x]` PGM-602 — Dedicated Appliance / Kiosk Mode & Off-Grid "Ark Hotspot" Recipe
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-601`
- **Scope**: Provide turnkey Pi appliance setup script / `cloud-init` recipe that (a) launches full-screen kiosk Pergamon on local HDMI/touchscreen while serving LAN, and (b) optionally falls back to an open `PERGAMON-LIBRARY` Wi-Fi AP + captive portal if no router is found within 30 seconds of boot.
- **Acceptance Criteria**:
  - Plugging power into a dedicated Pi boots directly into Pergamon on-screen and serves LAN/hotspot clients with zero manual setup.

### `[x]` PGM-603 — Starter Benchmark Corpus & Pi 3 Resource Verification Harness
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-202`, `PGM-203`, `PGM-204`, `PGM-305`
- **Scope**: Create an automated benchmark script that builds a starter test corpus (100 Gutenberg classics + Simple English Wikipedia + sample medical/CD3WD manuals), measures raw-vs-`.perg` compression ratio, FTS5 latency, solid-block read time, and peak RSS memory on constrained hardware.
- **Acceptance Criteria**:
  - Documents repeatable numbers for compression ratio, p95 search latency, p95 article read latency, and RSS memory (`< 64MB` idle).

### `[x]` PGM-604 — Signed Pack Manifest & BitTorrent / WebSeed Publisher
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-104`
- **Scope**: Build release tooling (`pergamon publish`) that generates signed BLAKE3 catalog manifests (`catalog.toml`), `.torrent` files with HTTP WebSeeds (Internet Archive + optional Cloudflare R2 / community mirrors), and license attribution notices.
- **Acceptance Criteria**:
  - Published catalog manifest verifies cleanly against a public signing key; `.torrent` includes both tracker/DHT and WebSeed URLs.

### `[x]` PGM-605 — `pergamon-get` Resumable HTTP + BitTorrent Downloader
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-604`
- **Scope**: Build `pergamon-get --manifest ark-manifest.toml --dest <drive>` CLI supporting resumable downloads via BitTorrent + HTTP WebSeed fallback, automatic BLAKE3 verification of every `.perg` / `.perg-map` / `.gguf` file, and automatic `pergamon.toml` generation on the destination drive.
- **Acceptance Criteria**:
  - Interrupted downloads resume cleanly without re-downloading verified chunks; tampered mirrors are rejected immediately.

### `[x]` PGM-606 — Static "Build Your Ark" Web Configurator
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-604`, `PGM-605`
- **Scope**: Build lightweight static web app (hostable on GitHub Pages / `pergamon.org`) implementing the 5-step onboarding wizard (Hardware -> Storage Budget -> Corpus Pillars & Media Tier -> Region & Languages -> AI Keeper Tier) with live size meter, outputting `ark-manifest.toml`, the one-line `pergamon-get` command, and optional Pi image recipe.
- **Acceptance Criteria**:
  - Selecting Pi 3 + 500GB + Region + Tier 1 Micro Keeper outputs a valid, self-consistent `ark-manifest.toml` that `pergamon-get` executes end-to-end.

---

## Section 7 — Production Hardening & Full-Scale Review Remediation

### `[x]` PGM-701 — Core Config, Complete `.perg` Verification, Streaming `PackWriter`, `SharedBlockCache` & Distribution Core
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-104`, `PGM-604`, `PGM-605`
- **Scope**: Add `admin_token` and Keeper embedding config fields; enforce decompression allocation caps, bi-directional `integrity_chunks` + `table:*` + `map:*` verification, SQLite-staged streaming `PackWriter` with deterministic 32 MiB dictionary reservoir sampling, global `SharedBlockCache`, B-tree taxon range queries, and safe FTS5 sanitization; harden `.perg-vec` norm validation, deterministic Bencode catalog signing, `<pack>.media/*` distribution, Ed25519 `ArkManifest` verification, and isolated `aria2c` temp staging.

### `[x]` PGM-702 — Release Pipeline, Systemd Hardening, Bookworm Hotspot/Captive Portal, Kiosk & Benchmark Harness
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-004`, `PGM-601`, `PGM-602`, `PGM-603`
- **Scope**: Ship `pergamon-get` in `release.yml`, add JS/catalog CI checks, harden systemd mount namespaces and USB mount guards, make Ark Hotspot NetworkManager-safe on Debian Bookworm with periodic upstream Wi-Fi recovery and RFC-compliant captive DNS TTLs, install missing kiosk display packages with `/var/cache` profile storage, and add concurrent latency gates to `benchmark_corpus.sh`.

### `[x]` PGM-703 — `library.db` WAL Read Pool, Streaming Uploads, `FlateDecode` PDFs, XSS Fix & Framed `.perg-delta` Sync
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-701`, `PGM-405`, `PGM-406`
- **Scope**: Add WAL read connection pool + `Immediate` write transactions, idempotent `conflict_parent_rev_id` and private-upload migrations, path-streamed uploads with ZIP EOCD bounds and `/FlateDecode` PDF text extraction, shared `is_safe_url` Markdown XSS fix, single-pass `apply_inline_highlights`, PIN brute-force backoff, and constant-RAM streaming framed `.perg-delta` sync with true 2-parent conflict DAG merging.

### `[x]` PGM-704 — "Build Your Ark" Web Configurator Alignment, Bookworm `cloud-init.yaml` & Catalog Hygiene
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-701`, `PGM-702`
- **Scope**: Align web configurator paths (`/mnt/pergamon`), Keeper port (`11434`), `.media/` & `.gguf` entries, Ed25519 public key support, sample-catalog notice banner and open-license metadata, and generate a bootable Bookworm-compatible `cloud-init.yaml` matching `deploy/appliance/`.

### `[x]` PGM-705 — Pack Builders: Heading IDs, `/asset/` Rewriting, SVG/HTML5 Sanitization, `FlateDecode` Manuals & Streaming Ingestion
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-701`
- **Scope**: Inject heading `id`s matching `toc_json`, rewrite relative `<img src>` to `/asset/{pack_id}/...` in `folder` and `gutenberg` builders (with EPUB cover/chapter figures), sanitize SVGs and harden `distill.rs` MathML/script states, decompress `/FlateDecode` PDF streams in `manuals.rs`, stream `stackexchange.rs` via on-disk SQLite and `maps.rs` line-by-line, and register `.perg-map` integrity hashes.

### `[x]` PGM-706 — Keeper AI Embedding/Safety/SSE Hardening & Offline 2D Canvas PMTiles v3 Map Viewer
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-701`, `PGM-703`
- **Scope**: Wire separate `embedding_endpoint`/`embedding_model` and sidecar model verification, canonical safety banners + RAG `keeper`-tag exclusion, HTTP/SSE protocol & singleflight probe fixes, eliminate the `GET /maps` 2,750-query storm, and add a progressive 100% offline zero-dependency 2D Canvas PMTiles v3 MVT/raster map renderer.

### `[x]` PGM-707 — Server Security Middleware, True LRU `PackRegistry`, Concurrent Search, Streaming Routes & Base64 Field Sheets
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-701`, `PGM-703`, `PGM-706`
- **Scope**: Enforce zero-buffering CSRF protection, global CSP/`nosniff`, and optional `[server] admin_token` auth; upgrade `PackRegistry` to catalog all packs behind a bounded LRU `PackReader` pool + `SharedBlockCache`; offload sync I/O via `spawn_blocking`; stream `/upload` (with HTTP `206` `/uploads/{id}/raw`) and `/admin/sync/*`; inline base64 diagrams in field-sheet exports; add captive-portal probe redirects, `/admin` disk usage, and E-Ink/typography fixes.

### `[x]` PGM-708 — `pergamon build-vec` CLI Builder, Redacted `config show`, `pergamon-get` Ed25519 Flags & End-to-End Tests
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-701`, `PGM-705`, `PGM-707`
- **Scope**: Redact `admin_token` in `pergamon config show`, add `pergamon build-vec` CLI subcommand to generate verified `.perg-vec` sidecars against local `/v1/embeddings` servers, and wire `--public-key` and `--target-mount` flags into `pergamon-get` with end-to-end integration tests.

---

## Section 8 — Tiered Compression Profiles & Auto-Optimal `.perg` (`PERGZDB1`)

### `[x]` PGM-801 — Tiered Compression Profiles, LZMA2 Blocks, FTS5 Detail & `VACUUM`
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-701`
- **Scope**: Add `fast` (128 KiB Zstd L19, `detail=full`), `compact` (512 KiB Zstd L22, `detail=column`), and `archive` (2 MiB LZMA2/XZ L6, `detail=column`) compression profiles with `page_size=16K` and `VACUUM` finalization.

### `[x]` PGM-802 — Read-Only Zstd-Paged SQLite VFS Container (`PERGZDB1`)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-801`
- **Scope**: Implement 64 KiB Zstd-paged container format with a read-only SQLite VFS, bounded `<= 1 MiB` per-handle chunk LRU cache, and BLAKE3 integrity verification.

### `[x]` PGM-803 — Transparent `PERGZDB1` Support in `open_readonly`, `verify_pack` & `vec_sidecar`
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-802`
- **Scope**: Detect plain SQLite vs `PERGZDB1` transparently by magic bytes across pack readers, verifiers, and `.perg-vec` sidecars.

### `[x]` PGM-804 — Bounded-RAM In-Place Repacker
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-801`, `PGM-803`
- **Scope**: Re-compress existing `.perg` packs across compression profiles and FTS5 detail levels without rebuilding from raw upstream dumps.

### `[x]` PGM-805 — Server Discovery & Serving of Zstd-Paged Packs
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-803`
- **Scope**: Discover and serve both plain and Zstd-paged `.perg` (and legacy `.perg.zdb`) packs seamlessly in `PackRegistry`.

### `[x]` PGM-806 — `BuildOptions` Compression Helpers & Benchmark Docs
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-801`
- **Scope**: Wire compression profile and FTS5 detail helpers into `pergamon-build` and document profile trade-offs in `docs/BENCHMARKS.md`.

### `[x]` PGM-807 — CLI Compression Flags, `repack`, `pack-zdb` & `unpack-zdb`
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-804`, `PGM-806`
- **Scope**: Expose `--compression-profile`, `--fts-detail`, `--zdb`, `--no-zdb`, and repacking subcommands in `pergamon-cli`.

### `[x]` PGM-808 — `optimize_pack_in_place` Auto-ZDB Helper
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-802`
- **Scope**: Automatically wrap `.perg` packs in place when Zstd page compression saves `>= 10%` on disk, while keeping plain SQLite otherwise.

### `[x]` PGM-809 — Auto-Optimal `.perg` Default & `pergamon export-sqlite`
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-807`, `PGM-808`
- **Scope**: Make auto-optimal `.perg` the default for `pergamon build` and `pergamon repack`, and add `pergamon export-sqlite` for 50-year standalone `sqlite3` recovery.

### `[x]` PGM-810 — Bundle Recovery Tools & Update Pipeline/Benchmark Docs
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-809`
- **Scope**: Bundle `sqlite3`, `zstd`, and `xz-utils` in `deploy/appliance/cloud-init.yaml` and update `scripts/corpus_pipeline.py` and `docs/BENCHMARKS.md` for unified auto-optimal `.perg`.

---

## Section 9 — Pergamon Live USB (256 GB Bootable Stick & Hybrid Indexing)

Companion specification: [docs/LIVE_USB.md](./docs/LIVE_USB.md). Scope covers Phases 1–3 (lean x86_64 Live USB with UEFI Secure Boot + Legacy BIOS, local `cage` + `cog` kiosk, passive Ethernet/Avahi LAN serving, hardware auto-detection, hybrid per-pack indexing, and `pergamon-flash`). Raspberry Pi stays supported via Mode B (`LABEL=PERGAMON`).

### `[/]` PGM-901 — `deploy/live/` Lean Debian Live Image Builder (x86_64, UEFI + BIOS)
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-702`
- **Scope**: Create `deploy/live/` using stripped Debian stable `live-build` (`minbase`, `--apt-recommends false`, docs/man/locales pruned, high-compression Zstd-22/XZ squashfs + tmpfs overlay), 4-partition GPT layout (1 MiB BIOS boot, 512 MiB `PERG-EFI`, 2 GiB `PERG-SYS` for A/B slots, remainder `PERGAMON`), `cage` + `cog` (WPE WebKit) + minimal GStreamer video plugins, passive Ethernet DHCP (`systemd-networkd`) + `avahi-daemon` (no Wi-Fi hotspot or non-free Wi-Fi firmware), stock signed kernel/shim/GRUB, pinned Debian snapshot, and `release.yml` artifact publishing (`pergamon-live-<version>-x86_64.img.zst` with BLAKE3 + Ed25519 signature).
- **Acceptance Criteria**:
  - Image boots to the `cage` + `cog` kiosk in QEMU under both OVMF (UEFI) and SeaBIOS (BIOS) with networking disabled, rendering articles, PMTiles Canvas maps, SSE Keeper UI, and an H.264/AV1 video sample.
  - Image boots on at least three physical x86_64 machines from different vendors, including at least one with Secure Boot enabled.
  - Compressed image artifact is under 450 MiB and boots to a reachable library within 60 seconds on USB 3.0.

### `[x]` PGM-902 — Staged `setup-appliance.sh` & `cog`-First `kiosk-launch.sh`
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-702`
- **Scope**: Refactor `deploy/appliance/setup-appliance.sh` into three separable stages — (1) package install, (2) static configuration (users, units, script install), (3) per-device configuration (admin token, optional Pi hotspot, `pergamon.toml`) — so `deploy/live/` invokes stage 2 directly without duplicating scripts. Update `deploy/appliance/kiosk-launch.sh` to prefer `cog` inside `cage` when installed while keeping `chromium` as a fallback for existing Pi installs.
- **Acceptance Criteria**:
  - Existing Pi setup (`setup-appliance.sh --kiosk --hotspot`) behaves identically to today.
  - Live image build runs stage 2 with zero internet access and bakes no per-stick secrets.
  - `kiosk-launch.sh` launches `cog` cleanly on the live image and still launches `chromium` on Pi installs without `cog`.

### `[/]` PGM-903 — First-Boot Service, Cross-Mode Ownership & Power-Loss Safety
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-901`, `PGM-902`
- **Scope**: Add boot-time `fsck -p` on `LABEL=PERGAMON`, pinned `pergamon` UID/GID with recursive `data/` ownership fix-up on every mount (in both the live image and Pi unit), per-stick random 32-hex `admin_token` generation into `data/live/pergamon.toml` (`0640 root:pergamon`) with `/etc/pergamon/pergamon.toml` symlink, tmpfs machine-id regeneration (no SSH server), and a fixed `pi4` profile with matching memory limits until `PGM-904` lands.
- **Acceptance Criteria**:
  - Two sticks flashed from the same image generate distinct admin tokens, and no token appears in the published image.
  - Pulling power 20 times during normal use (reading, searching, note-taking) leaves a stick that boots cleanly and passes `pergamon verify`.
  - A note written in Mode A (booted Live USB) is editable in Mode B (Pi appliance), and vice versa.

### `[x]` PGM-904 — `--profile auto` (RAM/CPU Detection & Boot-Time Memory Drop-In)
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-903`
- **Scope**: Add `auto` to `HardwareProfile` parsing in `pergamon-core` (`< 768 MiB` → `pi-zero`, `< 2 GiB` → `pi3`, `< 6 GiB` → `pi4`, `< 12 GiB` → `pi5`, `>= 12 GiB` → `desktop`) with worker threads capped at detected CPU count, surface the resolved profile in startup logs and `pergamon config show`, add a boot-time systemd generator writing per-profile `MemoryHigh`/`MemoryMax` drop-ins, and switch the live image from fixed `pi4` to `--profile auto`.
- **Acceptance Criteria**:
  - Unit tests cover every RAM threshold, CPU cap, and fallback to `pi3` with a warning on detection failure.
  - Omitting `--profile` still defaults to `pi3` so existing deployments are unchanged.
  - On a booted 16 GB laptop, `pergamon serve --profile auto` resolves `desktop` and is not throttled by a 128M systemd cap.

### `[x]` PGM-905 — Keeper Tier Capping & Portable CPU-Only `llama-server` Sidecar
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-904`
- **Scope**: Resolve the effective Keeper tier as the minimum of (1) profile default tier, (2) RAM fit (`model.ram_mb <= MemTotal - 1536 MiB`), and (3) models present in `models/`. Bundle portable CPU-only `llama-server` binaries (no AVX2/AVX-512 requirement) for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` with a `pergamon-keeper.service` unit that stays dormant when tier 0 is selected.
- **Acceptance Criteria**:
  - A 16 GB machine with only the compact bundle (`Qwen2.5-1.5B` + BGE) runs tier 2, not tier 3.
  - A 2 GB machine boots with the Keeper UI hidden and no `llama-server` process running.
  - On a booted 8 GB laptop with the compact bundle, Keeper answers a cited question offline.

### `[x]` PGM-906 — Hybrid Per-Pack FTS5 Indexing (`--index-mode`)
- **Priority**: `P1` · **Size**: `L` · **Depends on**: `PGM-809`
- **Scope**: Add `--index-mode full|keywords|metadata` to `pergamon build` and `pergamon repack` (`full` default, `keywords` indexing title/redirects/categories/`h2`-`h3` headings/bolded terms/infobox values/metadata + deterministic Rust top-K high-IDF keywords, `metadata` indexing title/author/tags/chapter headings + top-K theme keywords). Wire hybrid per-pack defaults into `scripts/corpus_pipeline.py`'s `256gb` preset (`full` for Parts 1–4 Medicine/Manuals/Engineering/Computing, `keywords` for Part 7 Wikipedia & encyclopedias, `metadata` for Part 6 Project Gutenberg).
- **Acceptance Criteria**:
  - Benchmarks show `>= 25%` pack size reduction on Gutenberg and Wikipedia packs vs. `detail=column` full-body FTS5, with zero regression on Parts 1–4 exact-term recall (dosages, part numbers, RFCs).
  - `--index-mode full` remains the byte-compatible default for existing commands and packs.
  - `pergamon verify` and `pergamon repack --index-mode ...` pass cleanly across all three modes.

### `[/]` PGM-907 — Measure & Gate the `256gb` Preset
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-906`
- **Scope**: Run `--preset 256gb` end to end on real upstream dumps, record per-part sizes (both `compact` and hybrid `--index-mode`) in `docs/BENCHMARKS.md`, and add a pipeline preflight/final gate in `scripts/corpus_pipeline.py` that fails if the projected or built total exceeds the destination's usable capacity minus the 4 GiB `data/` reservation (~229 GiB on a 256 GB stick).
- **Acceptance Criteria**:
  - Measured per-part and total sizes are documented in `docs/BENCHMARKS.md`.
  - Built `256gb` preset fits cleanly within the ~229 GiB budget, leaving at least 4 GiB free for `data/` on a 256 GB stick.

### `[x]` PGM-908 — `pergamon-flash` (Partition, Install, Populate, Verify, Clone & A/B Update)
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-903`, `PGM-905`, `PGM-907`
- **Scope**: Implement `pergamon-flash` (and Mode C `bin/run.sh` + `README.txt` on `PERGAMON`) covering explicit device-path + typed model/size confirmation (refusing the running root disk), 4-partition GPT creation, OS image write, 3-architecture static binary copy, corpus population via `download_corpus.sh --preset 256gb --scratch <host-dir>` (enforcing host-disk scratch space check, never staging raw dumps on the stick), full `pergamon verify`, offline `--clone-from <stick>` (fresh `admin_token`, empty `data/` unless `--with-data`), and A/B OS-only update on `PERG-SYS`/`PERG-EFI`.
- **Acceptance Criteria**:
  - Refuses the system disk and any target device without explicit typed model/size confirmation.
  - A flashed stick works in Mode A (x86_64 boot), Mode B (Pi appliance), and Mode C (`bin/run.sh` on a Linux host, falling back to a home data dir when unprivileged).
  - Raw dumps are never staged on the stick; flasher aborts if the host scratch disk lacks free space.
  - An A/B OS update leaves every file on `PERGAMON` byte-identical and preserves the previous OS as a bootloader fallback entry.
  - A stick cloned via `--clone-from` boots and passes `pergamon verify` with zero internet at any step.

### Section 9 Manual Verification Follow-Ups (Hardware & Full-Corpus)
- `[ ]` **PGM-901 — Live Image Build & Multi-Vendor Boot Test**: Run `sudo deploy/live/build-live-image.sh` on a Debian/Ubuntu host with network access, confirm `pergamon-live-<version>-x86_64.img.zst` is `< 450 MiB`, boot-test in QEMU (OVMF UEFI + SeaBIOS legacy) with networking disabled, and verify boot on at least 3 physical x86_64 PCs (including at least 1 with Secure Boot enabled) reaching the library within 60s on USB 3.0.
- `[ ]` **PGM-903 — Power-Loss Endurance & Cross-Mode Note Edit Check**: Flash a physical USB stick, perform 20× power-pull tests during active reading/searching/note-taking, confirm clean boot + `pergamon verify`, and verify notes authored in Mode A (booted Live USB) are editable in Mode B (Pi appliance) and vice versa.
- `[ ]` **PGM-907 — Real Upstream `256gb` Corpus Measurement**: Run `scripts/download_corpus.sh --preset 256gb --dest <stick> --scratch <host-dir>` against real upstream dumps, confirm the final output fits within the ~229 GiB budget (leaving `>= 4 GiB` free for `data/`), and replace the *Pending manual full-corpus run* placeholders in [docs/BENCHMARKS.md](./docs/BENCHMARKS.md).
- `[ ]` **Release Signing Secret (Optional)**: Configure `PERGAMON_RELEASE_SIGNING_KEY` in GitHub repository secrets to enable automatic Ed25519 `.sig` publication in `.github/workflows/release.yml`.

---

## Section 10 — Cross-Platform Pergamon Imager & Option A Disk Layout

Companion specifications: [docs/IMAGER.md](./docs/IMAGER.md) and [docs/LIVE_USB.md](./docs/LIVE_USB.md#5-disk-layout). Replaces the manual `.toml` + terminal workflow for everyday users with a native-feeling Tauri v2 desktop utility (Windows, macOS, Linux) that flashes the 5-partition Option A layout (`PERGAMON` exFAT + `PERG-DATA` ext4) and streams resumable, BLAKE3-verified pack downloads directly onto the USB drive.

### `[x]` PGM-1001 — Option A 5-Partition Layout (`PERGAMON` exFAT + `PERG-DATA` ext4)
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-903`, `PGM-908`
- **Scope**: Update `deploy/live/`, `deploy/appliance/setup-appliance.sh`, `deploy/systemd/pergamon.service`, and `scripts/pergamon-flash` to support the 5-partition GPT layout: Partition 4 `PERGAMON` (`exFAT`, Microsoft Basic Data GUID) mounted at `/mnt/pergamon` with `uid=pergamon,gid=pergamon,umask=022`, and Partition 5 `PERG-DATA` (`ext4`, Linux Filesystem GUID `0FC63DAF-...`, sized `8/16/32 GiB` by drive class) auto-formatted on first boot if blank and mounted at `/mnt/pergamon/data`. Preserve full backwards compatibility with legacy single-partition `ext4` sticks.
- **Acceptance Criteria**:
  - Live OS and Raspberry Pi Mode B boot cleanly from an Option A stick, auto-format a blank `PERG-DATA` partition once on first boot, and persist SQLite WAL notes and `data/live/pergamon.toml` on `PERG-DATA`.
  - Legacy single-partition `ext4` `PERGAMON` sticks continue to mount and run unchanged.
  - Plugging an Option A stick into Windows 10/11 and macOS mounts `PERGAMON` natively (showing `README.txt` and `packs/`) and triggers zero *"Format this disk?"* prompts for `PERG-DATA`.

### `[x]` PGM-1002 — Scaffold `apps/pergamon-imager` (Tauri v2) & Native-Looking 3-Step Utility UI
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-606`
- **Scope**: Create `apps/pergamon-imager/` using Tauri v2 linked against `crates/pergamon-core`, with a compact (~720×520) native-feeling desktop utility UI: OS-native titlebar, system fonts, OS light/dark theme adaptation, no web chrome/text-selection/browser context menus, and the 3-step wizard (*1. Choose Vault + Customize sheet → 2. Choose USB Drive → 3. Create & Verify*). Load the curated pack/map/language/Keeper catalog with live drive-fit validation and plain-English copy (no `.toml` or `/dev/sdb` exposed in the main flow).
- **Acceptance Criteria**:
  - App compiles and launches cleanly on Linux, macOS, and Windows with a cohesive, native-feeling 3-step utility window.
  - Users can select 256 GB / 512 GB / 1 TB presets or open the *Customize* sheet to toggle regions, languages, knowledge packs, and Keeper tier with live size & headroom updates.
  - Verified catalog loading falls back cleanly to an embedded catalog when offline.

### `[ ]` PGM-1003 — Cross-Platform Removable Drive Discovery & Privileged Flash Helper
- **Priority**: `P0` · **Size**: `L` · **Depends on**: `PGM-1001`, `PGM-1002`
- **Scope**: Implement removable USB drive enumeration (model name, capacity, bus/interface, mount point) that strictly filters out internal/boot/system disks, plus a minimal privileged helper (`pergamon-imager-helper`) invoked via UAC (Windows), Authorization Services / admin prompt (macOS), or `pkexec` (Linux). The helper unmounts the target USB stick, writes `pergamon-live.img.zst` (Partitions 1–3) after verifying its BLAKE3 + Ed25519 signature, writes the Option A GPT entries for `PERGAMON` and unformatted `PERG-DATA`, formats `PERGAMON` as `exFAT`, and hands the mounted path back to the unprivileged Imager.
- **Acceptance Criteria**:
  - System/internal disks never appear in the UI drive picker and are hard-rejected by `pergamon-imager-helper` even if passed directly.
  - Flashing succeeds end-to-end on Windows 10/11, macOS, and Linux, producing a stick that boots on x86_64 UEFI/BIOS and mounts `PERGAMON` (`exFAT`) on the host OS immediately after flashing.
  - Elevation is requested at most once per flash and the helper exits as soon as `PERGAMON` is formatted and mounted.

### `[x]` PGM-1004 — Direct-to-USB Resumable Pack Downloader & Streaming BLAKE3 Verifier
- **Priority**: `P0` · **Size**: `M` · **Depends on**: `PGM-1003`, `PGM-605`
- **Scope**: Wire `crates/pergamon-core/src/downloader.rs` into the Tauri backend to stream selected `.perg` packs, `.perg-map` regions, `.gguf` models, per-arch binaries, and `README.txt` directly onto the mounted `PERGAMON` (`exFAT`) partition using `.part` temp files and HTTP/1.1 `Range` resume. Emit real-time progress events (phase, current pack, overall bytes, speed, ETA) to Step 3 with working **Pause / Resume / Cancel**, automatic HTTPS mirror failover (fast CDN/R2 mirrors → `archive.org` fallback), and streaming 64 KiB BLAKE3 verification before atomic rename.
- **Acceptance Criteria**:
  - A host with `< 10 GiB` free internal disk space can download and verify a multi-gigabyte vault straight onto a USB drive without staging packs on the internal SSD.
  - Pausing, closing the Imager, or disconnecting Wi-Fi mid-download resumes cleanly from the `.part` offset on restart with zero corrupted bytes.
  - Corrupted or tampered downloads fail BLAKE3 verification, retry the next mirror, and never promote into `packs/`.

### `[ ]` PGM-1005 — Optional Embedded BitTorrent + WebSeed P2P Accelerator
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-1004`
- **Scope**: Add an opt-in *"Use peer-to-peer (BitTorrent) for faster downloads"* toggle in the Imager backed by an embedded BitTorrent + HTTP WebSeed engine (evaluate pure-Rust `librqbit` vs. bundled `aria2c` sidecar). Default to HTTPS-only so corporate/school/hotel networks never block downloads; when P2P is enabled, combine peers with `archive.org`/CDN WebSeeds and verify final files with BLAKE3.
- **Acceptance Criteria**:
  - With P2P off (default), zero BitTorrent/DHT/tracker traffic is generated.
  - With P2P on, downloads complete seamlessly with 0 peers (via WebSeed) and accelerate when peers are present, pausing/resuming cleanly across restarts.

### `[ ]` PGM-1006 — Resume / Update Existing Stick & Offline Stick-to-Stick Cloning
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-1003`, `PGM-1004`
- **Scope**: Detect when a plugged-in USB stick already contains a `PERGAMON` vault so the user can **Resume an incomplete download**, **Add/Remove packs** (skipping already-verified files without re-flashing), or perform an **A/B OS update**. Add a guided **"Clone an existing stick (Offline)"** flow that duplicates a working Pergamon stick onto a second blank USB drive with zero internet access (copies OS partitions + `packs/`, `models/`, `bin/`, `README.txt`; leaves `PERG-DATA` blank unless the user explicitly opts in to copy personal notes).
- **Acceptance Criteria**:
  - Re-plugging an existing stick and adding one language pack downloads only that pack and leaves existing packs and `PERG-DATA` untouched.
  - Offline cloning duplicates a working stick onto a blank USB drive with networking disabled; the clone boots cleanly and generates a fresh `admin_token` on first boot.

### `[x]` PGM-1007 — Vault Code & `pergamon://` Deep-Link Handoff
- **Priority**: `P1` · **Size**: `S` · **Depends on**: `PGM-1002`
- **Scope**: Define a compact, URL-safe **Vault Code** format (encoding drive tier, regions, languages, pack selections, and Keeper tier) and register the `pergamon://` URL scheme in the Tauri v2 Imager. Update `web/build-your-ark` (when ready for launch) so the primary CTA is *"Download Pergamon Imager"* + *"Open in Pergamon Imager"* (`pergamon://`) + copyable Vault Code, moving `vault-manifest.toml` and CLI commands into an *"Advanced / CLI"* disclosure.
- **Acceptance Criteria**:
  - Clicking a `pergamon://` link or pasting a Vault Code into the Imager reproduces the exact region, language, pack, and Keeper selections configured on the website.
  - Malformed or unknown Vault Codes show a friendly error and fall back safely to the default 256 GB preset.

### `[ ]` PGM-1008 — Cross-Platform Packaging, Code Signing & Release Workflow
- **Priority**: `P1` · **Size**: `M` · **Depends on**: `PGM-1003`, `PGM-1004`
- **Scope**: Add a GitHub Actions release matrix building signed Pergamon Imager installers for Windows (`x86_64` NSIS `.exe` / `.msi`), macOS (universal `arm64` + `x86_64` `.dmg`), and Linux (`x86_64` `.AppImage` + `.deb` with polkit policy), publishing BLAKE3 checksums and Ed25519 signatures alongside `pergamon-live.img.zst`. Wire optional Authenticode (Windows) and Apple Developer ID + notarization (macOS) secrets.
- **Acceptance Criteria**:
  - Tagging a release builds and attaches Windows, macOS, and Linux Imager artifacts with verifiable checksums.
  - Installers launch cleanly on fresh Windows 11, macOS, and Ubuntu/Fedora installs without requiring manual runtime dependencies.

