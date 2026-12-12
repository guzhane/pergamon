# Pergamon

> **Humanity's last stronghold of information.** A self-contained, hyper-compressed, open-source web library that runs on a Raspberry Pi from a single drive and keeps working for decades without the internet.

Named after the ancient Library of Pergamon, Pergamon preserves the breadth of human knowledge (science, medicine, pre-industrial craft, engineering, literature, law, languages, software bootstraps, maps, and education) in a footprint small enough for anyone to carry. Plug a drive into a Raspberry Pi, open a browser on any device on the local network, and the library is there.

## Highlights

- **`.perg` archive format**: SQLite metadata and full-text search, solid Zstd-compressed topic blocks, and BLAKE3 content addressing for integrity and deduplication. Any article decompresses in milliseconds.
- **Frugal by design**: Targets a Raspberry Pi 3 / Zero 2W with a core server footprint under 64–128 MB RSS. Scales up to a Pi 5, mini PC, or homelab.
- **10 Civilization Pillars**: A curated corpus organized into ten pillars, from core knowledge and crafts to medicine, STEM, and computing bootstraps.
- **E-Ink and zero-CDN UI**: Server-rendered HTML and CSS with no required JavaScript, no CDNs, and no cloud APIs. Readable on e-ink readers, old phones, and desktops.
- **Optional Library Keeper AI**: Tiered local language models, from pure full-text search on the smallest hardware up to a multi-passage research assistant on larger machines. Runs against a local OpenAI-compatible server, and the core binary stays dependency-free.
- **Sneakernet sync**: Communities can write local articles and notes and exchange them between disconnected Pergamon nodes on a USB stick.
- **Verifiable packs**: Every pack carries BLAKE3 hashes, so corruption and tampering are detectable (`pergamon verify`).

## Workspace layout

Pergamon is a Cargo workspace that ships as one static binary.

| Crate | Purpose |
| --- | --- |
| `pergamon-core` | The `.perg` format, block decompression, BLAKE3 verification, and shared types |
| `pergamon-build` | Pack building: ingestion, OCR, diagram conversion, dictionary training, and compression (desktop-side) |
| `pergamon-server` | The Axum HTTP server, search, reader, and E-Ink theme |
| `pergamon-cli` | The unified `pergamon` command-line binary |

The full design lives in [SPEC.md](./SPEC.md), and the phased plan lives in [ROADMAP.md](./ROADMAP.md).

## Quick start

Requirements: a recent stable Rust toolchain with Rust Edition 2024 support.

```bash
# Build the release binary
cargo build --release

# Inspect the effective configuration (defaults work with zero config file)
./target/release/pergamon config show

# Serve packs from a directory
./target/release/pergamon serve --packs ./packs --data ./data
```

Then open `http://pergamon.local:8080` or `http://<pi-address>:8080` from any device on the same network.

> **Status:** Pergamon is in early development. The workspace, commands, and flags above describe the target interface from [SPEC.md](./SPEC.md) and [ROADMAP.md](./ROADMAP.md) and may change as milestones land.

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](./CONTRIBUTING.md) before opening a pull request.

## License

Pergamon is free software licensed under the [GNU Affero General Public License v3.0](./LICENSE) (AGPL-3.0). If you run a modified version of Pergamon as a network service, you must make your modified source available to its users. This keeps the library and every derivative of it open and available to humanity.

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](./LICENSE)
