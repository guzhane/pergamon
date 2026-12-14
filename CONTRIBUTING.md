# Contributing to Pergamon

Thanks for helping keep humanity's knowledge alive. This guide covers how to set up, what we check, and what we expect in a pull request. Please also read the [SPEC.md](./SPEC.md) for design principles and the [ROADMAP.md](./ROADMAP.md) for the current plan and ticket IDs (for example `PGM-002`).

## Toolchain

- **Rust**: a recent stable toolchain with **Rust Edition 2024** support (Rust 1.85 or newer).
- Install via [rustup](https://rustup.rs/), then confirm with `rustc --version` and `cargo --version`.
- Optional, for cross-compilation to Raspberry Pi targets (ARMv7 / AArch64), install the matching `rustup target` and `cargo-zigbuild` (see [.github/workflows/release.yml](./.github/workflows/release.yml)).

## Workspace layout

All crates live under `crates/` in a single Cargo workspace:

| Crate | Responsibility |
| --- | --- |
| `crates/pergamon-core` | `.perg` format, block decompression, BLAKE3 verification, shared types |
| `crates/pergamon-build` | Pack building (ingestion, OCR, diagrams, dictionary training, compression) |
| `crates/pergamon-server` | HTTP server, search, reader, E-Ink theme |
| `crates/pergamon-cli` | The unified `pergamon` binary that wires the other crates together |

Keep dependencies in the crate that needs them, and put workspace-wide dependency versions in the root `Cargo.toml`. Keep the Pi-facing runtime lean: anything that increases the server's resident memory or adds a runtime dependency needs a clear justification.

## Before you open a pull request

Run all of the following from the repository root. These are the same checks enforced by [.github/workflows/ci.yml](./.github/workflows/ci.yml):

```bash
# 1. Format the code
cargo fmt --all

# 2. Lint every target with warnings treated as errors
cargo clippy --workspace --all-targets -- -D warnings

# 3. Run the full test suite
cargo test --workspace
```

Notes:

- `cargo fmt --all` should leave no diff. Run it before committing rather than hand-formatting.
- Clippy warnings are errors. Fix the underlying issue rather than adding `#[allow(...)]`. If an allow is truly required, add a short comment explaining why.
- New behavior needs tests. Format and parsing code, in particular, should include tests for malformed input.

## Pull request expectations

- **Scope**: Keep a PR to one ticket or one logical change. Reference the ROADMAP ticket ID in the title or description, for example `PGM-002: AGPL-3.0 license and contributor docs`.
- **Description**: Explain what changed and why, and note anything a reviewer should check closely, such as format changes, memory impact, or new dependencies.
- **Format changes**: Any change to the `.perg` on-disk format or to the `pergamon.toml` schema must be called out explicitly and must update [SPEC.md](./SPEC.md).
- **Dependencies**: Justify every new crate. Prefer ones already in the workspace, and check their impact on binary size and idle RSS.
- **Small and reviewable**: Prefer several small PRs over one large one. Please avoid unrelated refactors in the same PR.
- **Green checks**: A PR is ready for review when `cargo fmt`, `cargo clippy ... -D warnings`, and `cargo test --workspace` all pass.
- **Content contributions**: Pergamon's official packs contain only cleanly licensed material (public domain, CC-BY, CC-BY-SA, ODbL, or compatible permissive licenses). Include source and license attribution for any content you propose.

## Licensing

Pergamon is licensed under the **GNU Affero General Public License v3.0** (AGPL-3.0). See [LICENSE](./LICENSE).

By submitting a contribution, you agree that it is licensed under AGPL-3.0, the same license as the project, and that you have the right to submit it. Do not submit code, text, images, or data that you cannot license under those terms.

Because AGPL-3.0 applies to network use, if you run a modified version of Pergamon as a service for others, you must offer those users the corresponding source of your modifications.
