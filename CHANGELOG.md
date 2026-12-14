# Changelog

All notable changes to Pergamon will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- **Unified page layout & navigation (PGM-310)**: The top bar and every page now share one outer width (`--page-max`), the global search box is centred, and the primary nav is trimmed to Library / Field Notes / Maps (+ Keeper) with Upload and System moved into the menu. Every non-home page uses the same header + actions pattern, with breadcrumbs kept only on nested pages such as a note's history (the scattered "Back to Library" buttons are gone), and single-column list and form pages cap their line length. The Library Keeper chat page and all Field Notes pages now use the same sidebar and page shell as Maps, Search, and the reader; Field Notes gains a sidebar listing recently updated notes.

### Fixed
- **Top bar on phones**: Below 720px the nav links no longer overflow and squeeze the search box to nothing; they collapse into a labelled "Menu" button that works without JavaScript.
- **Stale styles after upgrade**: The stylesheet URL now carries a hash of the stylesheet, so any CSS change reaches browsers immediately instead of after a day-old cached copy expires.
- **Missing active nav state** on the Maps and field-note history pages.
- **Mixed typefaces**: Reading text (library documents, field notes, uploads, Keeper answers) and printed field sheets used a serif font while the rest of the app was sans-serif; the whole app now uses one sans-serif family.

### Added
- **Unified `.perg` archival format & compression engine**: SQLite v1 schema (`application_id = "PERG"`), topic-sorted solid Zstd/LZMA2 blocks, domain Zstd dictionary training, contentless FTS5 search, BLAKE3 content-addressed blobs and chunk integrity (`pergamon verify`), tiered compression profiles (`fast`, `compact`, `archive`), automatic random-access 64 KiB Zstd-paged SQLite VFS container (`PERGZDB1`), in-place repacker (`pergamon repack`), and 50-year recovery export (`pergamon export-sqlite`).
- **Pack builders (`pergamon build`)**: `folder` (Markdown/HTML/PDF), `gutenberg` (EPUB/HTML), `wikipedia` (native OpenZIM & MediaWiki XML dumps), `manuals` (OCR + FlateDecode PDFs + diagrams), `stackexchange` (streaming XML dumps), `video` (curated MP4 + searchable VTT transcripts), and `maps` (PMTiles v3 + offline gazetteer), plus `scripts/download_corpus.sh` for building a full Stronghold corpus.
- **Low-RAM web server (`pergamon serve`)**: Axum HTTP server with hardware profiles (`pi-zero`, `pi3`, `pi4`, `pi5`, `desktop`), bounded LRU pack pool and shared block cache, federated FTS5 search, 10 Civilization Pillars taxonomy browser, Emergency Quick-Access strip, Light/Dark/E-Ink themes, printable single-file field sheets, HTTP Range video streaming with synced VTT transcripts, and a zero-dependency 2D Canvas offline PMTiles v3 map viewer.
- **Living library & sneakernet sync**: Optional local profiles with Argon2id PINs, bookmarks, reading lists, reading progress, text highlights and margin notes, revisioned local Markdown wiki indexed into unified search, streaming Pi-side uploads, and framed conflict-safe `.perg-delta` USB sync (`pergamon sync export|import`).
- **Optional Library Keeper AI**: Tiered (`tier0`–`tier4`) OpenAI-compatible local sidecar client (`llama-server` / `ollama`), grounded RAG with mandatory inline citations and safety banners, SSE streaming with no-JS E-Ink fallback, offline GGUF model registry, and optional quantized `.perg-vec` semantic sidecars (`pergamon build-vec`).
- **Deployment & distribution**: Hardened systemd + Avahi/mDNS (`pergamon.local`) units, turnkey Raspberry Pi Kiosk + off-grid `PERGAMON-LIBRARY` Ark Hotspot recipes (`deploy/appliance/`), Ed25519-signed catalog publisher (`pergamon publish`), resumable HTTP/BitTorrent downloader (`pergamon-get`), static "Build Your Ark" web configurator (`web/build-your-ark/`), offline benchmark harness (`scripts/benchmark_corpus.sh`), and CI/release workflows for `x86_64`, `aarch64`, and `armv7` static musl binaries.
