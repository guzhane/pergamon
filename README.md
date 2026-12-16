# Pergamon

> **Humanity's last stronghold of information.** A self-contained, hyper-compressed, open-source web library that runs on a Raspberry Pi from a single drive and keeps working for decades without the internet.

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](./LICENSE)

Named after the ancient Library of Pergamon, Pergamon preserves the breadth of human knowledge (medicine, water & agriculture, pre-industrial craft, engineering, science, computing bootstraps, literature, law, languages, offline maps, and education) in a footprint small enough for anyone to carry. Plug a drive into a Raspberry Pi, open a browser on any device on the local network, and the library is there.

## Highlights

- **Unified `.perg` archive format**: SQLite metadata and contentless FTS5 full-text search, topic-sorted solid Zstd/LZMA2 blocks, automatic Zstd-paged container compression (`PERGZDB1`) when it saves >=10% on disk, and BLAKE3 content addressing for integrity and deduplication. Any `.perg` pack can always be exported back to a plain SQLite database (`pergamon export-sqlite`) for 50-year standalone recovery.
- **Frugal by design**: Targets a Raspberry Pi Zero 2W / Pi 3 with a core server footprint under 64 MB RSS (`--profile pi3` / `pi-zero`). Scales smoothly up to a Pi 4, Pi 5, mini PC, or homelab.
- **10 Civilization Pillars**: Unified federated search and taxonomy browsing across Wikipedia/OpenZIM, Project Gutenberg/EPUBs, Stack Exchange dumps, OCR'd survival/medical manuals, instructional video with searchable VTT transcripts, and offline PMTiles vector maps.
- **Zero-CDN archival UI**: Server-rendered HTML and CSS with **Archival Light**, **Night Study Dark**, and **E-Ink High Contrast** themes, printable single-file field sheets, and full functionality with JavaScript disabled.
- **Living library & sneakernet sync**: Optional local profiles, bookmarks, highlights, margin notes, single-file Pi-side uploads, and a revisioned local Markdown wiki—all exportable and conflict-safely mergeable between disconnected nodes over USB (`.perg-delta`).
- **Optional Library Keeper AI**: Tiered local RAG assistant (`tier0`–`tier4`) against any local OpenAI-compatible server (`llama-server` / `ollama`) with mandatory inline citations, safety banners, SSE streaming, no-JS fallback, and optional `.perg-vec` embedding sidecars. Completely hidden with zero overhead when disabled.
- **Turnkey deployment & distribution**: Hardened systemd + Avahi/mDNS (`pergamon.local`) units, dedicated Kiosk + off-grid `PERGAMON-LIBRARY` Wi-Fi Ark Hotspot recipes, Ed25519-signed catalogs (`pergamon publish`), resumable HTTP/BitTorrent downloader (`pergamon-get`), and a static Astro website ([`web/`](./web/)) featuring the **"Plan your vault"** configurator (`/plan`) backed by `web/src/data/catalog.json`.

## Quick start

Requirements: a stable Rust toolchain with **Rust Edition 2024** support (Rust 1.85+).

```bash
# 1. Build the unified `pergamon` and `pergamon-get` release binaries
cargo build --release --bin pergamon --bin pergamon-get

# 2. Build a .perg pack from any local folder of Markdown, HTML, or PDF manuals
./target/release/pergamon build folder \
  --input ./my-manuals \
  --output ./packs/my-manuals.perg \
  --pack-id my-manuals \
  --title "Local Field Manuals"

# 3. Verify BLAKE3 integrity of the pack
./target/release/pergamon verify ./packs/my-manuals.perg

# 4. Serve your packs (zero config file required; defaults to --profile pi3)
./target/release/pergamon serve --packs ./packs --data ./data
```

Then open `http://localhost:8080` (or `http://pergamon.local:8080` on your LAN).

> **Building a full corpus**: Official hosted `.perg` mirrors are not live yet—the bundled [Plan your vault configurator](./web/) (`/plan`, backed by `web/src/data/catalog.json`) currently ships with a sample preview catalog. In the meantime, you can build your own packs from open upstream dumps using `pergamon build` (`folder`, `gutenberg`, `wikipedia`, `manuals`, `stackexchange`, `video`, `maps`) or the automated [scripts/download_corpus.sh](./scripts/download_corpus.sh) pipeline.

## CLI overview

| Command | Purpose |
| --- | --- |
| `pergamon serve` | Start the HTTP server (`--profile pi-zero\|pi3\|pi4\|pi5\|desktop`, `--packs`, `--data`, `--config`) |
| `pergamon build <builder>` | Build `.perg` packs from `folder`, `gutenberg`, `wikipedia` (ZIM/XML), `manuals`, `stackexchange`, `video`, or `maps` |
| `pergamon verify <path>` | Verify BLAKE3 integrity of `.perg` blocks, blobs, tables, and companion `.media/` or `.perg-map` files |
| `pergamon repack` | Re-compress existing `.perg` packs across `fast`, `compact`, and `archive` profiles without rebuilding from raw dumps |
| `pergamon export-sqlite` | Export any `.perg` pack (plain or Zstd-paged) to a standard SQLite database for standalone `sqlite3` recovery |
| `pergamon build-vec` | Generate optional quantized `.perg-vec` semantic search sidecars via a local `/v1/embeddings` endpoint |
| `pergamon sync export\|import` | Export and conflict-safely merge `.perg-delta` sneakernet USB bundles |
| `pergamon publish` | Generate Ed25519-signed `catalog.toml` manifests and `.torrent` files with HTTP WebSeeds |
| `pergamon config show` | Print the resolved configuration (with `server.admin_token` automatically redacted) |
| `pergamon-get` | Resumable HTTP/BitTorrent downloader with BLAKE3 and Ed25519 manifest verification |

## Workspace layout

Pergamon is a Cargo workspace that builds static, self-contained binaries with bundled SQLite3 (FTS5).

| Crate | Purpose |
| --- | --- |
| [`crates/pergamon-core`](./crates/pergamon-core) | `.perg` format, solid-block Zstd/LZMA2 codec, Zstd-paged SQLite VFS, BLAKE3 verification, `library.db`, sync, publisher, and downloader |
| [`crates/pergamon-build`](./crates/pergamon-build) | Pack builders: HTML distillation, media-tier filtering, OCR/manuals, Gutenberg, Wikipedia/OpenZIM, Stack Exchange, video, and maps |
| [`crates/pergamon-server`](./crates/pergamon-server) | Axum HTTP server, federated FTS5 search, E-Ink archival reader, local wiki, offline PMTiles canvas map viewer, and Library Keeper AI |
| [`crates/pergamon-cli`](./crates/pergamon-cli) | The `pergamon` and `pergamon-get` command-line binaries |

## Documentation

- [SPEC.md](./SPEC.md) — Full architecture, `.perg` format specification, and design principles
- [ROADMAP.md](./ROADMAP.md) — Phased implementation plan and completed tickets (`PGM-001`–`PGM-810`)
- [docs/DEPLOYMENT.md](./docs/DEPLOYMENT.md) — Raspberry Pi & Linux systemd, Avahi/mDNS, reverse proxy, and Keeper sidecar deployment guide
- [docs/BENCHMARKS.md](./docs/BENCHMARKS.md) — Offline benchmark harness, compression profiles, and Pi 3 resource verification
- [deploy/appliance/](./deploy/appliance) — Turnkey Raspberry Pi Kiosk & off-grid Ark Hotspot setup scripts and `cloud-init.yaml`
- [pergamon.example.toml](./pergamon.example.toml) — Documented configuration reference
- [SECURITY.md](./SECURITY.md) — Security model and vulnerability reporting
- [CHANGELOG.md](./CHANGELOG.md) — Release notes

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](./CONTRIBUTING.md) before opening a pull request.

## License

Pergamon is free software licensed under the [GNU Affero General Public License v3.0](./LICENSE) (AGPL-3.0). If you run a modified version of Pergamon as a network service, you must make your modified source available to its users. This keeps the library and every derivative of it open and available to humanity.
