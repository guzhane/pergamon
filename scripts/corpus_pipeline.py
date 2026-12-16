#!/usr/bin/env python3
"""
Pergamon Full-Stronghold Multi-Part Corpus Downloader & Pack Builder.

Downloads real open-access / public-domain upstream datasets across all 10
Civilization Pillars, offline PMTiles v3 maps + GeoNames gazetteer, and
Tier 1-4 Library Keeper GGUF models in 8 sequential, disk-safe parts.

Key design guarantees for desktop build hosts:
  1. Part-by-part execution (`--part 1`, `--part 2`, `--part 1-3`, `--part all`)
     so you control exactly how much you download and process in each session.
  2. Immediate raw scratch cleanup: after each individual `.perg` pack is built
     and passes `pergamon verify` (BLAKE3 integrity check), its raw archives and
     extracted staging files are deleted before the next pack begins.
  3. Idempotent & resumable: partial HTTP downloads resume via `curl -C -` on
     `.part` files, and any `.perg` pack or `.gguf` model that already exists
     and verifies cleanly on `--dest` is skipped automatically.
  4. Bounded RAM & disk streaming for massive dumps: Full English Wikipedia
     (~25 GiB `.xml.bz2`, ~7M articles), Project Gutenberg (~10.8 GiB
     `txt-files.tar.zip`, 75k+ books), Wiktionary, and Mathematics Stack Exchange
     are streamed into bounded shards without ever unpacking 95+ GiB to disk or
     buffering 7M documents in RAM at once.
"""

from __future__ import annotations

import argparse
import csv
import gzip
import hashlib
import html
import io
import json
import os
import platform
import posixpath
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
import zipfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Iterable, Iterator

USER_AGENT = "PergamonStrongholdBuilder/1.0 (+https://github.com/guzhane/pergamon)"


# ---------------------------------------------------------------------------
# Part Metadata Catalog (8 Parts covering all 10 Pillars + Maps + Keeper AI)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class PartSpec:
    num: int
    slug: str
    title: str
    pillars: str
    est_scratch: str
    est_final: str
    summary: str


PARTS: list[PartSpec] = [
    PartSpec(
        num=1,
        slug="medicine-agriculture",
        title="Medicine (WikiMed/MDWiki/Hesperian), Water, Food & Agriculture",
        pillars="Pillars 1 & 2",
        est_scratch="~6-10 GiB peak",
        est_final="~6-10 GiB .perg",
        summary=(
            "Illustrated WikiMed & MDWiki ZIMs (with clinical diagrams & diagnostic photos), "
            "Hesperian medical/dental/midwifery guides, FM 3-05.70/21-76 survival, NWSS, CD3WD, "
            "USDA Canning, Gardenology plant ID ZIM, Survivor Library, plus Health/Homestead Q&A."
        ),
    ),
    PartSpec(
        num=2,
        slug="shelter-energy-engineering",
        title="Shelter, Appropedia, Energypedia, iFixit Repair & Engineering",
        pillars="Pillars 3, 4 & 5",
        est_scratch="~8-12 GiB peak",
        est_final="~8-14 GiB .perg",
        summary=(
            "Illustrated Appropedia, Energypedia & iFixit repair ZIMs (with blueprints, schematics "
            "& step-by-step repair photos), Ashley Book of Knots, Survivor Library craft/engineering "
            "manuals, plus Electronics, Ham Radio, DIY, Woodworking, Mechanics & Bicycles Q&A."
        ),
    ),
    PartSpec(
        num=3,
        slug="sciences-textbooks",
        title="Pure & Applied Sciences & OpenStax University Textbooks",
        pillars="Pillars 6 & 9",
        est_scratch="~10-16 GiB peak",
        est_final="~8-12 GiB .perg",
        summary=(
            "All live English OpenStax university & K-12 STEM/humanities textbooks via official "
            "OpenStax API (Physics, Chemistry, Biology, Calculus, Anatomy, Astronomy, CS, etc.), "
            "plus Physics, Chemistry, Earth Science, Astronomy & sharded Mathematics Q&A."
        ),
    ),
    PartSpec(
        num=4,
        slug="computing-bootstrap",
        title="Computing Bootstraps, Compilers, Kernel Docs, Man Pages, RFCs & Unix Q&A",
        pillars="Pillar 7",
        est_scratch="~8-12 GiB peak",
        est_final="~6-10 GiB .perg",
        summary=(
            "Collapse OS & Dusk OS full trees, TinyCC self-hosting compiler sources, Linux LTS "
            "Documentation/, Linux man-pages, GNU/POSIX toolchain docs (GCC, Binutils, glibc, "
            "Make, Bash, Coreutils, BusyBox, SQLite), IETF RFC archive, plus Unix/ServerFault/SuperUser Q&A."
        ),
    ),
    PartSpec(
        num=5,
        slug="wikimedia-culture-video",
        title="Illustrated Wikibooks/Wikivoyage, Wiktionary, Culture Q&A & STEM/Survival Videos",
        pillars="Pillars 8 & 9",
        est_scratch="~25-30 GiB peak",
        est_final="~18-26 GiB .perg+.media",
        summary=(
            "Illustrated Wikibooks & Wikivoyage ZIMs, Simple Wikipedia, Wikiversity, sharded "
            "Wiktionary, History/Law/Philosophy/Music Q&A, plus ffmpeg-compressed 480p videos "
            "with WebVTT transcripts: CrashCourse STEM, LRN Self-Reliance, Quick Guides Medicine & Biology."
        ),
    ),
    PartSpec(
        num=6,
        slug="gutenberg-library",
        title="Project Gutenberg World Library (75,000+ Classic Books)",
        pillars="Pillar 8",
        est_scratch="~14-18 GiB peak",
        est_final="~19-22 GiB .perg",
        summary=(
            "Streams Project Gutenberg's official bulk text archive + pg_catalog metadata "
            "directly into 4 balanced multi-chapter HTML .perg packs without 40+ GiB raw extraction."
        ),
    ),
    PartSpec(
        num=7,
        slug="wikipedia-full",
        title="Full English Wikipedia WITH Important Images & Diagrams (~7M Articles)",
        pillars="Pillar 9",
        est_scratch="~125-145 GiB peak",
        est_final="~55-85 GiB .perg",
        summary=(
            "Downloads Kiwix wikipedia_en_all_maxi (~119 GiB) and streams directly via native "
            "`pergamon build zim` into ~450k-article shards keeping all diagrams, SVGs, formulas "
            "& essential photos while dropping decorative portraits/UI chrome (or --wiki-source xml)."
        ),
    ),
    PartSpec(
        num=8,
        slug="maps-models-finalize",
        title="Offline PMTiles Maps, Global Gazetteer, Keeper AI Models & Library Config",
        pillars="Pillar 10 + Keeper AI",
        est_scratch="~2-5 GiB temp",
        est_final="~14-34 GiB maps+models",
        summary=(
            "GeoNames 237k-place global gazetteer + Protomaps OpenStreetMap PMTiles v3 world "
            "basemap (plus optional street-level regional cutout), Tier 1-4 GGUF Keeper & "
            "embedding models with BLAKE3 sidecars, ready-to-serve pergamon.toml, and full verify."
        ),
    ),
    PartSpec(
        num=9,
        slug="khan-academy-video",
        title="Full Khan Academy Compressed 480p Video Library + WebVTT Transcripts",
        pillars="Pillar 9 (Full Video)",
        est_scratch="~175-185 GiB peak",
        est_final="~40-65 GiB .perg+.media",
        summary=(
            "Downloads Kiwix khanacademy_en_all (~168 GiB), streams videos & WebVTT transcripts "
            "out one-by-one, transcodes via ffmpeg to compact 480p H.264/AV1 + mono 28-32kbps "
            "audio into sharded video packs, and refreshes pergamon.toml."
        ),
    ),
]


# ---------------------------------------------------------------------------
# Logging & Shell Utilities
# ---------------------------------------------------------------------------


def log(msg: str) -> None:
    ts = time.strftime("%H:%M:%S")
    print(f"[{ts}] {msg}", flush=True)


def banner(title: str) -> None:
    line = "=" * 78
    print(f"\n{line}\n  {title}\n{line}", flush=True)


def fmt_bytes(num_bytes: int | float) -> str:
    b = float(num_bytes)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if abs(b) < 1024.0 or unit == "TiB":
            return f"{b:.2f} {unit}" if unit != "B" else f"{int(b)} B"
        b /= 1024.0
    return f"{b:.2f} TiB"


def dir_size_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    if path.is_file():
        return path.stat().st_size
    total = 0
    for root, _, files in os.walk(path):
        for fname in files:
            try:
                total += os.path.getsize(os.path.join(root, fname))
            except OSError:
                pass
    return total


# ---------------------------------------------------------------------------
# Hybrid Indexing & 256 GB Preset Budget Gates (PGM-906 / PGM-907)
# ---------------------------------------------------------------------------

DATA_RESERVATION_GIB: float = 4.0
DEFAULT_256GB_BUDGET_GIB: float = 229.0

PART_ESTIMATED_GIB_COMPACT: dict[int, float] = {
    1: 9.0,
    2: 12.0,
    3: 11.0,
    4: 9.0,
    5: 24.0,
    6: 21.0,
    7: 42.0,
    8: 3.0,
}

PART_ESTIMATED_GIB_HYBRID: dict[int, float] = {
    1: 9.0,
    2: 12.0,
    3: 11.0,
    4: 9.0,
    5: 24.0,
    6: 15.0,
    7: 28.0,
    8: 3.0,
}


def resolve_part_index_mode(part_num: int, index_mode: str) -> str:
    """Resolve effective FTS5 `--index-mode` for a corpus part."""
    if index_mode != "auto":
        return index_mode
    if part_num in (1, 2, 3, 4):
        return "full"
    if part_num == 6:
        return "metadata"
    if part_num == 7:
        return "keywords"
    return "full"


def _compute_effective_cap_gib(
    dest_dir: Path,
    budget_gib: float,
    disk_total_bytes: int | None,
    data_reserve_gib: float,
) -> tuple[float, float | None]:
    """Return `(effective_cap_gib, disk_cap_gib_or_none)`."""
    if disk_total_bytes is None and dest_dir.exists():
        disk_total_bytes = shutil.disk_usage(dest_dir).total
    if disk_total_bytes is not None:
        disk_cap_gib = (disk_total_bytes / (1024 ** 3)) - data_reserve_gib
        return min(budget_gib, disk_cap_gib), disk_cap_gib
    return budget_gib, None


def check_budget_preflight(
    dest_dir: Path,
    parts: list[int],
    budget_gib: float,
    index_mode: str,
    disk_total_bytes: int | None = None,
    data_reserve_gib: float = DATA_RESERVATION_GIB,
) -> tuple[bool, str]:
    """Estimate projected GiB across `parts` and verify against the effective cap."""
    effective_cap_gib, disk_cap_gib = _compute_effective_cap_gib(
        dest_dir, budget_gib, disk_total_bytes, data_reserve_gib
    )
    lines: list[str] = ["Preflight budget check:"]
    projected_total_gib = 0.0
    for pnum in parts:
        part_mode = resolve_part_index_mode(pnum, index_mode)
        table = PART_ESTIMATED_GIB_HYBRID if part_mode != "full" else PART_ESTIMATED_GIB_COMPACT
        est_gib = table.get(pnum, 55.0 if pnum == 9 else 0.0)
        projected_total_gib += est_gib
        lines.append(f"  - Part {pnum} (index={part_mode}): {est_gib:.2f} GiB")

    ok = projected_total_gib <= effective_cap_gib
    status = "PASS" if ok else "FAIL (over budget)"
    cap_note = (
        f"effective_cap={effective_cap_gib:.2f} GiB "
        f"(budget={budget_gib:.2f} GiB"
        + (f", disk_minus_reserve={disk_cap_gib:.2f} GiB" if disk_cap_gib is not None else "")
        + ")"
    )
    lines.append(f"  Projected total: {projected_total_gib:.2f} GiB | {cap_note} -> {status}")
    return ok, "\n".join(lines)


def check_budget_final(
    dest_dir: Path,
    budget_gib: float,
    disk_total_bytes: int | None = None,
    data_reserve_gib: float = DATA_RESERVATION_GIB,
) -> tuple[bool, str]:
    """Measure actual bytes in `dest_dir/packs` and `dest_dir/models` against effective cap."""
    effective_cap_gib, disk_cap_gib = _compute_effective_cap_gib(
        dest_dir, budget_gib, disk_total_bytes, data_reserve_gib
    )
    packs_bytes = dir_size_bytes(dest_dir / "packs")
    models_bytes = dir_size_bytes(dest_dir / "models")
    total_bytes = packs_bytes + models_bytes
    actual_gib = total_bytes / (1024 ** 3)
    ok = actual_gib <= effective_cap_gib
    status = "PASS" if ok else "FAIL (over budget)"
    cap_note = (
        f"effective_cap={effective_cap_gib:.2f} GiB "
        f"(budget={budget_gib:.2f} GiB"
        + (f", disk_minus_reserve={disk_cap_gib:.2f} GiB" if disk_cap_gib is not None else "")
        + ")"
    )
    report = "\n".join(
        [
            "Final budget check:",
            f"  - packs/:  {packs_bytes / (1024 ** 3):.2f} GiB ({fmt_bytes(packs_bytes)})",
            f"  - models/: {models_bytes / (1024 ** 3):.2f} GiB ({fmt_bytes(models_bytes)})",
            f"  Actual total: {actual_gib:.2f} GiB | {cap_note} -> {status}",
        ]
    )
    return ok, report


def find_7z_extractor() -> tuple[str, str] | None:
    """Returns `(kind, binary_path)` for extracting `.7z` archives."""
    for candidate in ("7z", "7zz", "7za"):
        found = shutil.which(candidate)
        if found:
            return ("7z", found)
    bsdtar = shutil.which("bsdtar")
    if bsdtar:
        return ("bsdtar", bsdtar)
    return None


def http_get_json(
    url: str,
    timeout: int = 30,
    retries: int = 4,
    ctx: "PipelineContext | None" = None,
) -> dict | list:
    if ctx is not None:
        ctx.assert_online(f"HTTP GET {url}")
    last_err: Exception | None = None
    for attempt in range(1, retries + 1):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return json.loads(resp.read().decode("utf-8", "replace"))
        except Exception as exc:
            last_err = exc
            if attempt < retries:
                wait = attempt * 3
                log(f"  JSON fetch retry {attempt}/{retries} for {url} ({exc}); sleeping {wait}s...")
                time.sleep(wait)
    raise RuntimeError(f"Failed to fetch JSON from {url}: {last_err}")


def check_url_head(url: str, timeout: int = 15) -> tuple[bool, str]:
    req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            cl = resp.headers.get("Content-Length")
            size_str = fmt_bytes(int(cl)) if cl and cl.isdigit() else "stream"
            return (200 <= resp.status < 400, f"HTTP {resp.status} ({size_str})")
    except urllib.error.HTTPError as exc:
        if exc.code in (403, 405):
            # Some servers disallow HEAD; test a 1-byte Range GET.
            req_get = urllib.request.Request(
                url, headers={"User-Agent": USER_AGENT, "Range": "bytes=0-0"}
            )
            try:
                with urllib.request.urlopen(req_get, timeout=timeout) as resp2:
                    return (200 <= resp2.status < 400, f"HTTP {resp2.status}")
            except Exception as exc2:
                return (False, str(exc2))
        return (False, f"HTTP {exc.code}: {exc.reason}")
    except Exception as exc:
        return (False, str(exc))


# ---------------------------------------------------------------------------
# Pipeline Context & Atomic Pack Installation
# ---------------------------------------------------------------------------


class PipelineContext:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.download_only: bool = bool(getattr(args, "download_only", False))
        self.process_only: bool = bool(getattr(args, "process_only", False))
        self.dest_dir = Path(args.dest).expanduser().resolve()
        self.packs_dir = self.dest_dir / "packs"
        self.data_dir = self.dest_dir / "data"
        self.models_dir = self.dest_dir / "models"
        self.scratch_dir = (
            Path(args.scratch).expanduser().resolve()
            if args.scratch
            else (self.dest_dir / ".scratch")
        )
        if getattr(args, "cache", None):
            self.cache_dir = Path(args.cache).expanduser().resolve()
            self.explicit_cache = True
        elif self.download_only or self.process_only:
            self.cache_dir = (self.dest_dir / ".cache").resolve()
            self.explicit_cache = False
        else:
            self.cache_dir = (self.scratch_dir / "_raw_cache").resolve()
            self.explicit_cache = False
        self.pergamon_bin = Path(args.pergamon_bin).expanduser().resolve()
        self.dry_run: bool = args.dry_run
        self.check_urls: bool = args.check_urls
        self.keep_raw: bool = args.keep_raw
        self.media_tier: str = args.media_tier
        self.zstd_level: int = args.zstd_level
        self.compression_profile: str = args.compression_profile
        self.index_mode: str = args.index_mode
        self.budget_gib: float | None = args.budget_gib
        self.skip_budget_check: bool = bool(args.skip_budget_check)
        self.current_part: int | None = None
        self.lang: str = args.lang.strip().lower()
        self.country: str | None = args.country.strip().upper() if args.country else None
        self.profile: str = args.profile
        self.survivor_limit: int = args.survivor_limit
        self.wiki_shard_docs: int = args.wiki_shard_docs
        self.wiki_source: str = args.wiki_source
        self.gutenberg_shard_docs: int = args.gutenberg_shard_docs
        self.keeper_models: str = args.keeper_models
        self.world_map_maxzoom: int = args.world_map_maxzoom
        self.map_bbox: str | None = args.map_bbox
        if not self.map_bbox and self.country:
            entry = COUNTRY_BBOXES.get(self.country)
            if entry is None:
                supported = ", ".join(sorted(COUNTRY_BBOXES))
                raise ValueError(
                    f"Unknown --country '{self.country}'. Supported codes: {supported} "
                    f"(or pass --map-bbox W,S,E,N directly)."
                )
            self.map_bbox = entry[1]
        self.video_codec: str = args.video_codec
        self.skip_transcode: bool = args.skip_transcode
        self.videos_per_pack: int = args.videos_per_pack

    def assert_online(self, action: str) -> None:
        if self.process_only:
            raise RuntimeError(
                f"Offline mode (--process-only): cannot perform network action ({action}). "
                f"Run --download-only for this part first and transfer --cache ({self.cache_dir}) to this host."
            )

    def ensure_dirs(self) -> None:
        if self.dry_run:
            return
        if self.download_only:
            self.cache_dir.mkdir(parents=True, exist_ok=True)
            return
        for d in (
            self.dest_dir,
            self.packs_dir,
            self.data_dir,
            self.models_dir,
            self.scratch_dir,
            self.cache_dir,
        ):
            d.mkdir(parents=True, exist_ok=True)

    def pack_path(self, pack_id: str) -> Path:
        return self.packs_dir / f"{pack_id}.perg"

    def is_pack_ready(self, pack_id: str) -> bool:
        if self.download_only:
            return False
        target = self.pack_path(pack_id)
        if not target.is_file():
            return False
        if not self.pergamon_bin.is_file():
            return target.stat().st_size > 0
        res = subprocess.run(
            [str(self.pergamon_bin), "verify", str(target)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return res.returncode == 0

    def verify_pack_file(self, perg_file: Path) -> None:
        log(f"  [Verify] pergamon verify {perg_file.name}")
        subprocess.run([str(self.pergamon_bin), "verify", str(perg_file)], check=True)

    def download_file(
        self, url: str | list[str], dest_path: Path, label: str | None = None
    ) -> Path:
        """Resumable download using `<dest_path>.part` and `curl -C -`, with mirror fallback."""
        urls = [url] if isinstance(url, str) else list(url)
        desc = label or dest_path.name
        if self.dry_run:
            if self.process_only:
                status = "PRESENT" if (dest_path.is_file() and dest_path.stat().st_size > 0) else "MISSING"
                log(f"  [Dry-Run Cache {status}] {desc}: {dest_path}")
                return dest_path
            if self.check_urls:
                last_detail = "no URLs provided"
                for candidate_url in urls:
                    ok, detail = check_url_head(candidate_url)
                    if ok:
                        log(f"  [Dry-Run URL OK] {desc}: {candidate_url} -> {detail}")
                        return dest_path
                    last_detail = f"{candidate_url} ({detail})"
                log(f"  [Dry-Run URL FAIL] {desc}: {last_detail}")
                raise RuntimeError(f"URL check failed for {desc}: {last_detail}")
            else:
                log(f"  [Dry-Run Download] {desc}: {urls[0]} -> {dest_path}")
            return dest_path

        if dest_path.is_file() and dest_path.stat().st_size > 0:
            log(f"  [Cached] {desc} ({fmt_bytes(dest_path.stat().st_size)})")
            return dest_path

        if self.process_only:
            raise RuntimeError(
                f"Offline mode (--process-only): missing cached raw file for {desc}.\n"
                f"  Expected at: {dest_path}\n"
                f"  Run --download-only for this part first and copy --cache ({self.cache_dir}) to this host."
            )

        dest_path.parent.mkdir(parents=True, exist_ok=True)
        part_path = dest_path.with_name(dest_path.name + ".part")

        for candidate_url in urls:
            for attempt in range(1, 4):
                resume_args = (
                    ["-C", "-"] if part_path.is_file() and part_path.stat().st_size > 0 else []
                )
                if resume_args:
                    log(
                        f"  [Resume Download] {desc} from "
                        f"{fmt_bytes(part_path.stat().st_size)} ({candidate_url})"
                    )
                else:
                    log(f"  [Download] {desc} <- {candidate_url}")

                cmd = [
                    "curl",
                    "-fL",
                    "--retry",
                    "4",
                    "--retry-delay",
                    "3",
                    "--connect-timeout",
                    "20",
                    "-A",
                    USER_AGENT,
                    *resume_args,
                    "-o",
                    str(part_path),
                    candidate_url,
                ]
                res = subprocess.run(cmd)
                if res.returncode == 0 and part_path.is_file() and part_path.stat().st_size > 0:
                    os.replace(part_path, dest_path)
                    log(f"  [Downloaded] {desc} ({fmt_bytes(dest_path.stat().st_size)})")
                    return dest_path

                # Exit code 33 / HTTP 416 means server rejected Range resume; restart fresh once.
                if res.returncode == 33 and part_path.exists():
                    log(f"  [Info] Range resume unsupported for {desc}; restarting clean download...")
                    part_path.unlink(missing_ok=True)
                    continue

                if attempt < 3:
                    wait = attempt * 4
                    log(
                        f"  [Retry {attempt}/3] Download failed (exit {res.returncode}); "
                        f"waiting {wait}s..."
                    )
                    time.sleep(wait)
            log(f"  [Mirror Fallback] Trying next mirror for {desc} (if available)...")
            part_path.unlink(missing_ok=True)

        raise RuntimeError(f"Failed to download {desc} from {urls}")

    def build_and_install_pack(
        self,
        *,
        builder: str,
        input_path: Path,
        pack_id: str,
        title: str,
        description: str,
        source_url: str,
        license_id: str,
        taxonomies: list[str],
        language: str = "en",
        media_tier: str | None = None,
        extra_args: list[str] | None = None,
        part_num: int | None = None,
    ) -> None:
        """Builds a `.perg` pack in scratch, verifies BLAKE3 integrity, and installs atomically."""
        if self.download_only:
            return
        tier = media_tier or self.media_tier
        effective_part = part_num if part_num is not None else (self.current_part or 0)
        part_index_mode = resolve_part_index_mode(effective_part, self.index_mode)
        final_perg = self.pack_path(pack_id)

        if self.dry_run:
            tax_flags = " ".join(f"--taxonomy {t}" for t in taxonomies)
            log(
                f"  [Dry-Run Build] pergamon build {builder} --pack-id {pack_id} "
                f"--title {title!r} --media-tier {tier} {tax_flags} -> {final_perg}"
            )
            return

        build_out_dir = self.scratch_dir / "_build_out" / pack_id
        shutil.rmtree(build_out_dir, ignore_errors=True)
        build_out_dir.mkdir(parents=True, exist_ok=True)
        staged_perg = build_out_dir / f"{pack_id}.perg"

        cmd = [
            str(self.pergamon_bin),
            "build",
            builder,
            "--input",
            str(input_path),
            "--output",
            str(staged_perg),
            "--pack-id",
            pack_id,
            "--title",
            title,
            "--description",
            description,
            "--source-url",
            source_url,
            "--license",
            license_id,
            "--language",
            language,
            "--media-tier",
            tier,
            "--compression-profile",
            self.compression_profile,
            "--level",
            str(self.zstd_level),
        ]
        for tax in taxonomies:
            cmd.extend(["--taxonomy", tax])
        if part_index_mode != "full":
            cmd.extend(["--index-mode", part_index_mode])
        if extra_args:
            cmd.extend(extra_args)

        log(
            f"  [Build] {pack_id}.perg ({builder}, profile={self.compression_profile}, "
            f"level={self.zstd_level}, tier={tier}, index={part_index_mode})..."
        )
        subprocess.run(cmd, check=True)

        # Verify in staging before installing into packs/
        self.verify_pack_file(staged_perg)

        self.packs_dir.mkdir(parents=True, exist_ok=True)

        # Move optional companion `.media/` directory or `.perg-map` file first
        staged_media = build_out_dir / f"{pack_id}.media"
        if staged_media.is_dir():
            final_media = self.packs_dir / f"{pack_id}.media"
            shutil.rmtree(final_media, ignore_errors=True)
            shutil.move(str(staged_media), str(final_media))

        staged_map = build_out_dir / f"{pack_id}.perg-map"
        if staged_map.is_file():
            final_map = self.packs_dir / f"{pack_id}.perg-map"
            tmp_map = self.packs_dir / f".tmp-{pack_id}.perg-map"
            shutil.move(str(staged_map), str(tmp_map))
            os.replace(tmp_map, final_map)

        tmp_dest = self.packs_dir / f".tmp-{pack_id}.perg"
        shutil.move(str(staged_perg), str(tmp_dest))
        os.replace(tmp_dest, final_perg)
        shutil.rmtree(build_out_dir, ignore_errors=True)
        log(f"  [Installed] {final_perg} ({fmt_bytes(final_perg.stat().st_size)})")

    def cleanup_work_dir(self, work_dir: Path) -> None:
        if self.dry_run or self.download_only or self.keep_raw:
            return
        if work_dir.exists():
            freed = dir_size_bytes(work_dir)
            shutil.rmtree(work_dir, ignore_errors=True)
            log(f"  [Cleanup] Removed temporary scratch {work_dir.name} (freed {fmt_bytes(freed)})")

    def cleanup_cache_path(self, cache_path: Path) -> None:
        """Removes a cached raw file/folder after its pack has been built & verified."""
        if self.dry_run or self.download_only or self.keep_raw:
            return
        if not cache_path.exists():
            return
        freed = dir_size_bytes(cache_path)
        if cache_path.is_dir():
            shutil.rmtree(cache_path, ignore_errors=True)
        else:
            cache_path.unlink(missing_ok=True)
        log(f"  [Cache Cleanup] Removed processed raw source {cache_path.name} (freed {fmt_bytes(freed)})")


# ---------------------------------------------------------------------------
# Reusable Ingest Helpers (EPUB, PDF -> Markdown, StackExchange, Wikimedia)
# ---------------------------------------------------------------------------


def slugify_simple(text: str) -> str:
    s = re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")
    return s[:96] or "doc"


def unpack_epub_to_manual_dir(epub_path: Path, out_dir: Path, fallback_title: str) -> bool:
    """
    Extracts an EPUB's spine chapters (in reading order) and diagram images into
    `out_dir/index.html` + sibling image files so `pergamon build manuals` indexes
    it as a cohesive `DocType::Manual` with full TOC and embedded illustrations.
    """
    try:
        with zipfile.ZipFile(epub_path, "r") as zf:
            names = set(zf.namelist())
            opf_path = None
            if "META-INF/container.xml" in names:
                root = ET.fromstring(zf.read("META-INF/container.xml"))
                for elem in root.iter():
                    if elem.tag.endswith("rootfile") and elem.attrib.get("full-path"):
                        opf_path = elem.attrib["full-path"]
                        break
            if not opf_path:
                for n in names:
                    if n.lower().endswith(".opf"):
                        opf_path = n
                        break
            if not opf_path or opf_path not in names:
                return False

            opf_dir = posixpath.dirname(opf_path)
            opf_root = ET.fromstring(zf.read(opf_path))

            title = fallback_title
            author = ""
            for elem in opf_root.iter():
                tag_local = elem.tag.split("}")[-1].lower()
                if tag_local == "title" and (elem.text or "").strip():
                    title = elem.text.strip()
                elif tag_local == "creator" and (elem.text or "").strip() and not author:
                    author = elem.text.strip()

            manifest: dict[str, tuple[str, str]] = {}
            spine_ids: list[str] = []
            for elem in opf_root.iter():
                tag_local = elem.tag.split("}")[-1].lower()
                if tag_local == "item":
                    item_id = elem.attrib.get("id", "")
                    href = elem.attrib.get("href", "")
                    mtype = elem.attrib.get("media-type", "")
                    if item_id and href:
                        manifest[item_id] = (href, mtype)
                elif tag_local == "itemref":
                    idref = elem.attrib.get("idref", "")
                    if idref:
                        spine_ids.append(idref)

            out_dir.mkdir(parents=True, exist_ok=True)

            # Extract image assets under `diagrams/` so Pergamon's media classifier
            # retains technical drawings & illustrations, recompressing bulky rasters to WebP
            image_exts = (".svg", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp")
            magick_bin = shutil.which("magick") or shutil.which("convert")
            diagrams_root = (out_dir / "diagrams").resolve()
            recompressed_map: dict[str, str] = {}
            for _, (href, mtype) in manifest.items():
                clean_href = urllib.parse.unquote(href.split("#")[0])
                zip_entry = posixpath.normpath(posixpath.join(opf_dir, clean_href)) if opf_dir else clean_href
                if zip_entry in names and (
                    mtype.startswith("image/") or clean_href.lower().endswith(image_exts)
                ):
                    target_asset = (diagrams_root / clean_href).resolve()
                    if target_asset.is_relative_to(diagrams_root):
                        target_asset.parent.mkdir(parents=True, exist_ok=True)
                        raw_img = zf.read(zip_entry)
                        target_asset.write_bytes(raw_img)
                        ext_l = target_asset.suffix.lower()
                        if (
                            magick_bin
                            and len(raw_img) > 120 * 1024
                            and ext_l in (".png", ".jpg", ".jpeg", ".bmp", ".tif", ".tiff")
                        ):
                            webp_target = target_asset.with_suffix(".webp")
                            res = subprocess.run(
                                [
                                    magick_bin,
                                    str(target_asset),
                                    "-auto-orient",
                                    "-resize",
                                    "1024x1024>",
                                    "-strip",
                                    "-quality",
                                    "76",
                                    str(webp_target),
                                ],
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL,
                            )
                            if (
                                res.returncode == 0
                                and webp_target.is_file()
                                and 0 < webp_target.stat().st_size < len(raw_img)
                            ):
                                target_asset.unlink(missing_ok=True)
                                new_href = str(Path(clean_href).with_suffix(".webp")).replace("\\", "/")
                                recompressed_map[posixpath.normpath(clean_href)] = posixpath.normpath(new_href)
                            else:
                                webp_target.unlink(missing_ok=True)

            # Concatenate spine XHTML bodies while rewriting relative img src paths into `diagrams/`
            body_parts: list[str] = []
            for idref in spine_ids:
                if idref not in manifest:
                    continue
                href, _ = manifest[idref]
                clean_href = urllib.parse.unquote(href.split("#")[0])
                zip_entry = posixpath.normpath(posixpath.join(opf_dir, clean_href)) if opf_dir else clean_href
                if zip_entry not in names:
                    continue
                raw_html = zf.read(zip_entry).decode("utf-8", "replace")
                chap_dir = posixpath.dirname(clean_href)

                body_match = re.search(r"<body[^>]*>(.*)</body>", raw_html, re.S | re.I)
                fragment = body_match.group(1) if body_match else raw_html

                def _rewrite_src(m: re.Match[str], _cdir: str = chap_dir) -> str:
                    attr, quote, val = m.group(1), m.group(2), m.group(3)
                    if val.startswith(("http://", "https://", "data:", "#", "/")):
                        return m.group(0)
                    rel = posixpath.normpath(posixpath.join(_cdir, val)) if _cdir else posixpath.normpath(val)
                    rel = recompressed_map.get(rel, rel)
                    return f"{attr}={quote}diagrams/{rel}{quote}"

                fragment = re.sub(
                    r'\b(src)\s*=\s*(["\'])([^"\']+)\2', _rewrite_src, fragment, flags=re.I
                )
                body_parts.append(f"<section>\n{fragment}\n</section>")

            if not body_parts:
                return False

            author_meta = f'<meta name="author" content="{html.escape(author)}">' if author else ""
            combined = (
                "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n"
                f"<meta charset=\"utf-8\">\n<title>{html.escape(title)}</title>\n{author_meta}\n"
                "</head>\n<body>\n"
                f"<h1>{html.escape(title)}</h1>\n"
                + "\n".join(body_parts)
                + "\n</body>\n</html>\n"
            )
            (out_dir / "index.html").write_text(combined, encoding="utf-8")
            return True
    except Exception as exc:
        log(f"  [Warn] EPUB unpack failed for {epub_path.name}: {exc}")
        return False


def convert_pdf_to_markdown_or_keep(
    pdf_path: Path, out_md_path: Path, title: str, delete_pdf: bool = True
) -> bool:
    """
    Uses `pdftotext` (poppler) to extract embedded UTF-8 text from compressed PDFs
    in milliseconds, formatting clean Markdown and optionally deleting the bulky PDF.
    If the PDF is a raw un-OCR'd image scan (< 120 chars), leaves the PDF in place
    for `pergamon build manuals` OCR fallback when `tesseract` is installed.
    """
    pdftotext = shutil.which("pdftotext")
    if not pdftotext:
        return False

    try:
        res = subprocess.run(
            [pdftotext, "-enc", "UTF-8", str(pdf_path), "-"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=240,
            check=False,
        )
        raw_text = res.stdout.decode("utf-8", "replace")
    except Exception as exc:
        log(f"  [Warn] pdftotext failed on {pdf_path.name}: {exc}")
        return False

    non_ws = len(re.sub(r"\s+", "", raw_text))
    if non_ws < 120:
        # Sparse / scanned image PDF: leave for manuals.rs OCR if tesseract exists
        return False

    pages = raw_text.split("\x0c")
    md_chunks = [f"# {title}\n"]
    for idx, page in enumerate(pages, start=1):
        cleaned = re.sub(r"[ \t]+\n", "\n", page)
        cleaned = re.sub(r"\n{3,}", "\n\n", cleaned).strip()
        if not cleaned:
            continue
        if len(pages) > 12 and (idx == 1 or idx % 10 == 0):
            md_chunks.append(f"\n## Section (Page {idx})\n")
        md_chunks.append(cleaned)

    out_md_path.parent.mkdir(parents=True, exist_ok=True)
    out_md_path.write_text("\n\n".join(md_chunks) + "\n", encoding="utf-8")
    if delete_pdf:
        pdf_path.unlink(missing_ok=True)
    return True


def stage_cached_pdf(cache_pdf: Path, out_dir: Path, stem: str, title: str) -> None:
    """
    Extracts text from a cached PDF directly into `out_dir/<stem>.md` without touching
    the cached source file; falls back to copying the PDF into `out_dir/` if scanned.
    """
    out_md = out_dir / f"{stem}.md"
    out_pdf = out_dir / f"{stem}.pdf"
    if out_md.is_file() or out_pdf.is_file():
        return
    if not convert_pdf_to_markdown_or_keep(cache_pdf, out_md, title, delete_pdf=False):
        out_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(str(cache_pdf), str(out_pdf))


def extract_7z_posts_comments(archive_7z: Path, out_dir: Path) -> None:
    """Extracts ONLY `Posts.xml` and `Comments.xml` from a Stack Exchange `.7z` dump."""
    extractor = find_7z_extractor()
    if not extractor:
        raise RuntimeError(
            "No .7z extractor found! Install `bsdtar` (libarchive) or `7z` (p7zip-full)."
        )
    kind, binary = extractor
    out_dir.mkdir(parents=True, exist_ok=True)

    # List archive members first to see exact casing of Posts.xml / Comments.xml
    if kind == "bsdtar":
        listing = subprocess.run(
            [binary, "-tf", str(archive_7z)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        ).stdout.splitlines()
        wanted = []
        for raw_member in listing:
            member = raw_member.strip()
            if not member or member.startswith(("-", "/")):
                continue
            if ".." in PurePosixPath(member).parts or ".." in Path(member).parts:
                continue
            if os.path.basename(member).lower() in ("posts.xml", "comments.xml"):
                wanted.append(member)
        if not wanted:
            raise RuntimeError(f"Posts.xml not found inside {archive_7z}")
        subprocess.run([binary, "-xf", str(archive_7z), "-C", str(out_dir), "--", *wanted], check=True)
    else:
        subprocess.run(
            [binary, "e", "-y", f"-o{out_dir}", str(archive_7z), "Posts.xml", "Comments.xml", "posts.xml", "comments.xml"],
            stdout=subprocess.DEVNULL,
            check=True,
        )


def build_merged_stackexchange_pack(
    ctx: PipelineContext,
    *,
    pack_id: str,
    title: str,
    description: str,
    taxonomies: list[str],
    sites: list[tuple[str, str]],
    max_questions_per_shard: int = 450_000,
) -> None:
    """
    Downloads one or more Stack Exchange `.7z` archives, extracts only `Posts.xml`
    and `Comments.xml`, deletes each `.7z` immediately, offsets Post/Comment IDs
    across sites so IDs never collide, and builds verified `.perg` pack(s).
    """
    single_ready = ctx.is_pack_ready(pack_id)
    shard1_ready = ctx.is_pack_ready(f"{pack_id}-01")
    if not ctx.download_only and (
        single_ready or (len(sites) == 1 and shard1_ready and _all_existing_shards_ready(ctx, pack_id))
    ):
        log(f"  [Skip] {pack_id} already built and verified.")
        return

    se_cache_dir = ctx.cache_dir / "stackexchange"
    work_dir = ctx.scratch_dir / f"se_{pack_id}"
    if ctx.dry_run:
        for site_tag, archive_name in sites:
            url = f"https://archive.org/download/stackexchange/{archive_name}"
            ctx.download_file(url, se_cache_dir / archive_name, label=f"SE {site_tag} ({archive_name})")
        ctx.build_and_install_pack(
            builder="stackexchange",
            input_path=work_dir / "merged",
            pack_id=pack_id,
            title=title,
            description=description,
            source_url="https://archive.org/details/stackexchange",
            license_id="CC-BY-SA-4.0",
            taxonomies=taxonomies,
        )
        return

    cached_archives: list[tuple[int, str, Path]] = []
    for idx, (site_tag, archive_name) in enumerate(sites, start=1):
        url = f"https://archive.org/download/stackexchange/{archive_name}"
        archive_path = se_cache_dir / archive_name
        ctx.download_file(url, archive_path, label=f"StackExchange {site_tag}")
        cached_archives.append((idx, site_tag, archive_path))

    if ctx.download_only:
        return

    shutil.rmtree(work_dir, ignore_errors=True)
    work_dir.mkdir(parents=True, exist_ok=True)

    try:
        site_dirs: list[tuple[int, str, Path]] = []
        for idx, site_tag, archive_path in cached_archives:
            sdir = work_dir / f"site_{idx}_{site_tag}"
            log(f"  [Extract] {archive_path.name} -> Posts.xml & Comments.xml")
            extract_7z_posts_comments(archive_path, sdir)
            site_dirs.append((idx, site_tag, sdir))

        if len(site_dirs) == 1:
            # Check question count first to decide if sharding is needed (e.g., Mathematics SE)
            _, site_tag, sdir = site_dirs[0]
            posts_xml = _find_ci_file(sdir, "posts.xml")
            if not posts_xml:
                raise RuntimeError(f"Missing Posts.xml in {sdir}")
            q_count = _count_se_questions(posts_xml)
            log(f"  [Info] {pack_id}: {q_count:,} questions in Posts.xml")

            if q_count <= max_questions_per_shard:
                ctx.build_and_install_pack(
                    builder="stackexchange",
                    input_path=sdir,
                    pack_id=pack_id,
                    title=title,
                    description=description,
                    source_url=f"https://archive.org/download/stackexchange/{sites[0][1]}",
                    license_id="CC-BY-SA-4.0",
                    taxonomies=taxonomies,
                )
            else:
                _build_sharded_se_site(
                    ctx,
                    sdir=sdir,
                    base_pack_id=pack_id,
                    base_title=title,
                    description=description,
                    source_url=f"https://archive.org/download/stackexchange/{sites[0][1]}",
                    taxonomies=taxonomies,
                    max_questions_per_shard=max_questions_per_shard,
                    total_questions=q_count,
                )
        else:
            merged_dir = work_dir / "merged"
            merged_dir.mkdir(parents=True, exist_ok=True)
            _merge_se_sites(site_dirs, merged_dir)
            for _, _, sdir in site_dirs:
                shutil.rmtree(sdir, ignore_errors=True)

            ctx.build_and_install_pack(
                builder="stackexchange",
                input_path=merged_dir,
                pack_id=pack_id,
                title=title,
                description=description,
                source_url="https://archive.org/details/stackexchange",
                license_id="CC-BY-SA-4.0",
                taxonomies=taxonomies,
            )

        for _, _, archive_path in cached_archives:
            ctx.cleanup_cache_path(archive_path)
    finally:
        ctx.cleanup_work_dir(work_dir)


def _all_existing_shards_ready(ctx: PipelineContext, base_pack_id: str) -> bool:
    shards = sorted(ctx.packs_dir.glob(f"{base_pack_id}-[0-9][0-9].perg"))
    if not shards:
        return False
    return all(ctx.is_pack_ready(p.stem) for p in shards)


def _find_ci_file(directory: Path, lower_name: str) -> Path | None:
    for entry in directory.rglob("*"):
        if entry.is_file() and entry.name.lower() == lower_name:
            return entry
    return None


def _write_xml_row(out_f: io.TextIOBase, attrib: dict[str, str]) -> None:
    parts = ["  <row"]
    for k, v in attrib.items():
        escaped = (
            v.replace("&", "&amp;")
            .replace("<", "&lt;")
            .replace(">", "&gt;")
            .replace('"', "&quot;")
            .replace("\r", "&#13;")
            .replace("\n", "&#10;")
        )
        parts.append(f' {k}="{escaped}"')
    parts.append(" />\n")
    out_f.write("".join(parts))


def _merge_se_sites(site_dirs: list[tuple[int, str, Path]], merged_dir: Path) -> None:
    """Streams and merges multiple Stack Exchange dumps with non-overlapping 64-bit ID offsets."""
    merged_posts = merged_dir / "Posts.xml"
    merged_comments = merged_dir / "Comments.xml"
    log(f"  [Merge] Combining {len(site_dirs)} Stack Exchange dumps into {merged_dir.name}...")

    with open(merged_posts, "w", encoding="utf-8") as pf:
        pf.write('<?xml version="1.0" encoding="utf-8"?>\n<posts>\n')
        for idx, site_tag, sdir in site_dirs:
            offset = idx * 1_000_000_000
            posts_file = _find_ci_file(sdir, "posts.xml")
            if not posts_file:
                continue
            for _, elem in ET.iterparse(str(posts_file), events=("end",)):
                if elem.tag == "row":
                    attr = dict(elem.attrib)
                    for id_key in ("Id", "ParentId", "AcceptedAnswerId"):
                        raw_val = attr.get(id_key)
                        if raw_val and raw_val.lstrip("-").isdigit():
                            attr[id_key] = str(int(raw_val) + offset)
                    if attr.get("PostTypeId") == "1":
                        existing_tags = attr.get("Tags", "")
                        if f"<{site_tag}>" not in existing_tags:
                            attr["Tags"] = f"<{site_tag}>{existing_tags}"
                    _write_xml_row(pf, attr)
                elem.clear()
        pf.write("</posts>\n")

    with open(merged_comments, "w", encoding="utf-8") as cf:
        cf.write('<?xml version="1.0" encoding="utf-8"?>\n<comments>\n')
        for idx, _, sdir in site_dirs:
            offset = idx * 1_000_000_000
            comments_file = _find_ci_file(sdir, "comments.xml")
            if not comments_file:
                continue
            for _, elem in ET.iterparse(str(comments_file), events=("end",)):
                if elem.tag == "row":
                    attr = dict(elem.attrib)
                    for id_key in ("Id", "PostId"):
                        raw_val = attr.get(id_key)
                        if raw_val and raw_val.lstrip("-").isdigit():
                            attr[id_key] = str(int(raw_val) + offset)
                    _write_xml_row(cf, attr)
                elem.clear()
        cf.write("</comments>\n")


def _count_se_questions(posts_xml: Path) -> int:
    count = 0
    for _, elem in ET.iterparse(str(posts_xml), events=("end",)):
        if elem.tag == "row" and elem.attrib.get("PostTypeId") == "1":
            count += 1
        elem.clear()
    return count


def _build_sharded_se_site(
    ctx: PipelineContext,
    *,
    sdir: Path,
    base_pack_id: str,
    base_title: str,
    description: str,
    source_url: str,
    taxonomies: list[str],
    max_questions_per_shard: int,
    total_questions: int,
) -> None:
    """Shards a massive Stack Exchange site (like Math SE) into RAM-safe `.perg` volumes."""
    posts_xml = _find_ci_file(sdir, "posts.xml")
    comments_xml = _find_ci_file(sdir, "comments.xml")
    assert posts_xml is not None

    num_shards = max(1, (total_questions + max_questions_per_shard - 1) // max_questions_per_shard)
    log(f"  [Shard] Splitting {base_pack_id} ({total_questions:,} questions) into {num_shards} volumes")

    # Map question_id -> shard_idx (0..num_shards-1)
    q_to_shard: dict[int, int] = {}
    q_seen = 0
    for _, elem in ET.iterparse(str(posts_xml), events=("end",)):
        if elem.tag == "row" and elem.attrib.get("PostTypeId") == "1":
            qid_str = elem.attrib.get("Id", "")
            if qid_str.isdigit():
                q_to_shard[int(qid_str)] = min(num_shards - 1, q_seen // max_questions_per_shard)
                q_seen += 1
        elem.clear()

    for shard_idx in range(num_shards):
        vol_num = shard_idx + 1
        shard_pack_id = f"{base_pack_id}-{vol_num:02d}"
        if ctx.is_pack_ready(shard_pack_id):
            log(f"  [Skip] {shard_pack_id}.perg already verified.")
            continue

        shard_dir = sdir / f"shard_{vol_num:02d}"
        shard_dir.mkdir(parents=True, exist_ok=True)
        shard_posts = shard_dir / "Posts.xml"
        kept_post_ids: set[int] = set()

        with open(shard_posts, "w", encoding="utf-8") as pf:
            pf.write('<?xml version="1.0" encoding="utf-8"?>\n<posts>\n')
            for _, elem in ET.iterparse(str(posts_xml), events=("end",)):
                if elem.tag == "row":
                    ptype = elem.attrib.get("PostTypeId")
                    pid_s = elem.attrib.get("Id", "")
                    if ptype == "1" and pid_s.isdigit():
                        pid = int(pid_s)
                        if q_to_shard.get(pid) == shard_idx:
                            kept_post_ids.add(pid)
                            _write_xml_row(pf, elem.attrib)
                    elif ptype == "2":
                        parent_s = elem.attrib.get("ParentId", "")
                        if parent_s.isdigit() and q_to_shard.get(int(parent_s)) == shard_idx:
                            if pid_s.isdigit():
                                kept_post_ids.add(int(pid_s))
                            _write_xml_row(pf, elem.attrib)
                elem.clear()
            pf.write("</posts>\n")

        if comments_xml and kept_post_ids:
            shard_comments = shard_dir / "Comments.xml"
            with open(shard_comments, "w", encoding="utf-8") as cf:
                cf.write('<?xml version="1.0" encoding="utf-8"?>\n<comments>\n')
                for _, elem in ET.iterparse(str(comments_xml), events=("end",)):
                    if elem.tag == "row":
                        post_s = elem.attrib.get("PostId", "")
                        if post_s.isdigit() and int(post_s) in kept_post_ids:
                            _write_xml_row(cf, elem.attrib)
                    elem.clear()
                cf.write("</comments>\n")

        kept_post_ids.clear()
        ctx.build_and_install_pack(
            builder="stackexchange",
            input_path=shard_dir,
            pack_id=shard_pack_id,
            title=f"{base_title} (Vol. {vol_num}/{num_shards})",
            description=description,
            source_url=source_url,
            license_id="CC-BY-SA-4.0",
            taxonomies=taxonomies,
        )
        shutil.rmtree(shard_dir, ignore_errors=True)


def build_wikimedia_dump_sharded(
    ctx: PipelineContext,
    *,
    dump_url: str,
    base_pack_id: str,
    base_title: str,
    description: str,
    taxonomies: list[str],
    shard_docs: int,
    expected_single_pack: bool = False,
    language: str = "en",
) -> None:
    """
    Downloads a Wikimedia `.xml.bz2` dump and streams mainspace (`<ns>0</ns>`),
    non-redirect `<page>...</page>` blocks through `bzip2 -dc` into bounded XML
    shards so neither RAM nor scratch disk blows up on multi-million-article dumps.
    """
    if not ctx.download_only:
        if expected_single_pack and ctx.is_pack_ready(base_pack_id):
            log(f"  [Skip] {base_pack_id}.perg already built and verified.")
            return

        # For multi-shard dumps, check a completion marker alongside verified shard packs
        done_marker = ctx.packs_dir / f".{base_pack_id}.complete"
        if not expected_single_pack and done_marker.is_file() and _all_existing_shards_ready(ctx, base_pack_id):
            log(f"  [Skip] All shards of {base_pack_id} already built and verified.")
            return
    else:
        done_marker = ctx.packs_dir / f".{base_pack_id}.complete"

    work_dir = ctx.scratch_dir / f"wiki_{base_pack_id}"
    bz2_name = os.path.basename(urllib.parse.urlparse(dump_url).path)
    bz2_path = ctx.cache_dir / "wikimedia" / bz2_name

    if ctx.dry_run:
        ctx.download_file(dump_url, bz2_path, label=base_title)
        target_id = base_pack_id if expected_single_pack else f"{base_pack_id}-01"
        ctx.build_and_install_pack(
            builder="wikipedia",
            input_path=work_dir / "shard.xml",
            pack_id=target_id,
            title=base_title,
            description=description,
            source_url=dump_url,
            license_id="CC-BY-SA-4.0",
            taxonomies=taxonomies,
        )
        return

    ctx.download_file(dump_url, bz2_path, label=base_title)
    if ctx.download_only:
        return

    work_dir.mkdir(parents=True, exist_ok=True)
    try:
        log(f"  [Stream] Decompressing & filtering mainspace articles from {bz2_name}...")

        proc = subprocess.Popen(
            ["bzip2", "-dc", str(bz2_path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        assert proc.stdout is not None

        shard_num = 1
        docs_in_shard = 0
        shard_xml_path: Path | None = None
        shard_f: io.TextIOBase | None = None
        skipping_existing_shard = False

        def _shard_pack_id(n: int, is_only_shard: bool) -> str:
            if expected_single_pack and is_only_shard:
                return base_pack_id
            return f"{base_pack_id}-{n:02d}"

        def _open_shard(n: int) -> None:
            nonlocal shard_xml_path, shard_f, skipping_existing_shard
            candidate_multi_id = f"{base_pack_id}-{n:02d}"
            if not expected_single_pack and ctx.is_pack_ready(candidate_multi_id):
                log(f"  [Fast-Forward] {candidate_multi_id}.perg already verified; skipping {shard_docs:,} articles...")
                skipping_existing_shard = True
                shard_xml_path = None
                shard_f = None
                return
            skipping_existing_shard = False
            shard_xml_path = work_dir / f"shard_{n:02d}.xml"
            shard_f = open(shard_xml_path, "w", encoding="utf-8")
            shard_f.write(
                '<?xml version="1.0" encoding="UTF-8"?>\n'
                '<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.11/" version="0.11" xml:lang="en">\n'
            )

        def _flush_shard(n: int, count: int, is_eof: bool) -> None:
            nonlocal shard_xml_path, shard_f
            if skipping_existing_shard:
                return
            if shard_f is not None:
                shard_f.write("</mediawiki>\n")
                shard_f.close()
                shard_f = None
            if count == 0 or shard_xml_path is None:
                if shard_xml_path:
                    shard_xml_path.unlink(missing_ok=True)
                return

            is_only = (n == 1 and is_eof)
            pid = _shard_pack_id(n, is_only)
            ptitle = base_title if (expected_single_pack and is_only) else f"{base_title} (Vol. {n:02d})"
            ctx.build_and_install_pack(
                builder="wikipedia",
                input_path=shard_xml_path,
                pack_id=pid,
                title=ptitle,
                description=description,
                source_url=dump_url,
                license_id="CC-BY-SA-4.0",
                taxonomies=taxonomies,
                language=language,
            )
            shard_xml_path.unlink(missing_ok=True)
            shard_xml_path = None

        _open_shard(shard_num)

        in_page = False
        page_lines: list[str] = []
        is_ns0 = False
        is_redirect = False

        for raw_line in io.TextIOWrapper(proc.stdout, encoding="utf-8", errors="replace"):
            if not in_page:
                if "<page>" in raw_line or "<page " in raw_line:
                    in_page = True
                    page_lines = [raw_line]
                    is_ns0 = False
                    is_redirect = False
            else:
                page_lines.append(raw_line)
                if "<ns>0</ns>" in raw_line:
                    is_ns0 = True
                elif "<redirect " in raw_line or "<redirect/>" in raw_line:
                    is_redirect = True
                elif "</page>" in raw_line:
                    in_page = False
                    if is_ns0 and not is_redirect:
                        if shard_f is not None:
                            shard_f.writelines(page_lines)
                        docs_in_shard += 1
                        if docs_in_shard >= shard_docs:
                            _flush_shard(shard_num, docs_in_shard, is_eof=False)
                            shard_num += 1
                            docs_in_shard = 0
                            _open_shard(shard_num)
                    page_lines = []

        if shard_f is not None and docs_in_shard == 0:
            shard_f.close()
            shard_f = None
            if shard_xml_path:
                shard_xml_path.unlink(missing_ok=True)
        elif docs_in_shard > 0:
            _flush_shard(shard_num, docs_in_shard, is_eof=True)

        ret = proc.wait()
        if ret != 0:
            raise RuntimeError(f"bzip2 -dc failed with code {ret}")

        if not expected_single_pack:
            done_marker.write_text(f"shards={shard_num}\n", encoding="utf-8")
        ctx.cleanup_cache_path(bz2_path)
    finally:
        ctx.cleanup_work_dir(work_dir)


# ---------------------------------------------------------------------------
# Kiwix OpenZIM Auto-Resolver, Native ZIM Builder & 480p Video ZIM Transcoder
# ---------------------------------------------------------------------------

_KIWIX_DIR_CACHE: dict[str, list[str]] = {}


def resolve_latest_kiwix_zim(
    dir_url: str,
    prefix: str,
    fallback_filename: str,
    ctx: PipelineContext | None = None,
) -> str:
    """Finds the latest `<prefix>*.zim` on a Kiwix index page, falling back to `fallback_filename`."""
    if ctx is not None:
        ctx.assert_online(f"resolve Kiwix ZIM index {dir_url}")
    base = dir_url.rstrip("/") + "/"
    if base not in _KIWIX_DIR_CACHE:
        try:
            req = urllib.request.Request(base, headers={"User-Agent": USER_AGENT})
            html_text = urllib.request.urlopen(req, timeout=20).read().decode("utf-8", "ignore")
            _KIWIX_DIR_CACHE[base] = re.findall(r'href="([^"]+\.zim)"', html_text)
        except Exception as exc:
            log(f"  [Warn] Could not list {base} ({exc}); using pinned {fallback_filename}")
            _KIWIX_DIR_CACHE[base] = []

    matches = sorted(
        z for z in _KIWIX_DIR_CACHE[base]
        if z.startswith(prefix) and not z.endswith("_nopic.zim") and "_nopic_" not in z
    )
    chosen = matches[-1] if matches else fallback_filename
    return base + chosen


def _prepare_kiwix_zim_source(
    ctx: PipelineContext,
    *,
    pack_id: str,
    dir_url: str,
    prefix: str,
    fallback_filename: str,
) -> tuple[Path, str, str, Path]:
    """
    Resolves `(zim_cache_dir, zim_url, zim_name, zim_path)` while respecting
    `--process-only` (100% offline cache lookup) and preserving in-progress `.part`
    or completed ZIM filenames across Kiwix monthly rollovers via `source.json`.
    """
    zim_cache_dir = ctx.cache_dir / "kiwix" / pack_id
    meta_path = zim_cache_dir / "source.json"

    if ctx.process_only:
        if meta_path.is_file():
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
            zim_name = str(meta.get("filename") or fallback_filename)
            zim_url = str(meta.get("url") or (dir_url.rstrip("/") + "/" + zim_name))
            candidate = zim_cache_dir / zim_name
            if candidate.is_file() and candidate.stat().st_size > 0:
                return (zim_cache_dir, zim_url, zim_name, candidate)

        # Fallback: accept any matching `.zim` placed in the cache folder
        for search_dir, pattern in (
            (zim_cache_dir, "*.zim"),
            (ctx.cache_dir / "kiwix", f"{prefix}*.zim"),
            (ctx.cache_dir, f"{prefix}*.zim"),
        ):
            if search_dir.is_dir():
                found = sorted(p for p in search_dir.glob(pattern) if p.is_file() and p.stat().st_size > 0)
                if found:
                    chosen = found[-1]
                    return (
                        zim_cache_dir,
                        dir_url.rstrip("/") + "/" + chosen.name,
                        chosen.name,
                        chosen,
                    )

        expected = zim_cache_dir / fallback_filename
        if ctx.dry_run:
            return (zim_cache_dir, dir_url.rstrip("/") + "/" + fallback_filename, fallback_filename, expected)
        raise RuntimeError(
            f"Offline mode (--process-only): missing cached Kiwix ZIM for '{pack_id}'.\n"
            f"  Expected inside: {zim_cache_dir}\n"
            f"  Run --download-only for this part first and copy --cache ({ctx.cache_dir}) to this host."
        )

    # Online / download-only / combined mode: reuse an already-cached or resuming `.part` ZIM first
    if not ctx.dry_run and meta_path.is_file():
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
            prev_name = str(meta.get("filename") or "")
            prev_url = str(meta.get("url") or "")
            if prev_name and prev_url:
                prev_path = zim_cache_dir / prev_name
                prev_part = zim_cache_dir / (prev_name + ".part")
                if (prev_path.is_file() and prev_path.stat().st_size > 0) or (
                    prev_part.is_file() and prev_part.stat().st_size > 0
                ):
                    return (zim_cache_dir, prev_url, prev_name, prev_path)
        except Exception:
            pass

    zim_url = resolve_latest_kiwix_zim(dir_url, prefix, fallback_filename, ctx=ctx)
    zim_name = os.path.basename(urllib.parse.urlparse(zim_url).path)
    zim_path = zim_cache_dir / zim_name
    if not ctx.dry_run:
        zim_cache_dir.mkdir(parents=True, exist_ok=True)
        meta_path.write_text(
            json.dumps({"url": zim_url, "filename": zim_name}, indent=2) + "\n",
            encoding="utf-8",
        )
    return (zim_cache_dir, zim_url, zim_name, zim_path)


def build_kiwix_zim_pack(
    ctx: PipelineContext,
    *,
    dir_url: str,
    prefix: str,
    fallback_filename: str,
    pack_id: str,
    title: str,
    description: str,
    license_id: str,
    taxonomies: list[str],
    shard_docs: int | None = None,
    media_tier: str | None = None,
    language: str = "en",
) -> None:
    """
    Downloads a Kiwix `_maxi_` OpenZIM archive (with diagrams & images), runs
    native `pergamon build zim` (with Stage 2 Media Discipline and optional sharding),
    verifies every output `.perg`, and deletes the raw `.zim` immediately.
    """
    tier = media_tier or ctx.media_tier
    done_marker = ctx.packs_dir / f".{pack_id}.complete"

    if not ctx.download_only:
        if shard_docs is None:
            if ctx.is_pack_ready(pack_id):
                log(f"  [Skip] {pack_id}.perg already built and verified.")
                return
        else:
            if done_marker.is_file() and (
                ctx.is_pack_ready(pack_id) or _all_existing_shards_ready(ctx, pack_id)
            ):
                log(f"  [Skip] All volumes of {pack_id} already built and verified.")
                return

    zim_cache_dir, zim_url, zim_name, zim_path = _prepare_kiwix_zim_source(
        ctx,
        pack_id=pack_id,
        dir_url=dir_url,
        prefix=prefix,
        fallback_filename=fallback_filename,
    )

    if ctx.dry_run:
        ctx.download_file(zim_url, zim_path, label=f"{title} ({zim_name})")
        extra = [f"--shard-docs {shard_docs}", "--resume"] if shard_docs else []
        ctx.build_and_install_pack(
            builder="zim",
            input_path=zim_path,
            pack_id=pack_id,
            title=title,
            description=description,
            source_url=zim_url,
            license_id=license_id,
            taxonomies=taxonomies,
            language=language,
            media_tier=tier,
            extra_args=extra,
        )
        return

    ctx.download_file(zim_url, zim_path, label=f"{title} ({zim_name})")
    if ctx.download_only:
        return

    if shard_docs is None:
        ctx.build_and_install_pack(
            builder="zim",
            input_path=zim_path,
            pack_id=pack_id,
            title=title,
            description=description,
            source_url=zim_url,
            license_id=license_id,
            taxonomies=taxonomies,
            language=language,
            media_tier=tier,
        )
    else:
        # For sharded multi-GB ZIMs (like 119 GiB Wikipedia MAXI), write directly to
        # packs/ with --resume so an interrupted multi-hour run skips completed shards!
        ctx.packs_dir.mkdir(parents=True, exist_ok=True)
        base_out = ctx.packs_dir / f"{pack_id}.perg"
        cmd = [
            str(ctx.pergamon_bin),
            "build",
            "zim",
            "--input",
            str(zim_path),
            "--output",
            str(base_out),
            "--pack-id",
            pack_id,
            "--title",
            title,
            "--description",
            description,
            "--source-url",
            zim_url,
            "--license",
            license_id,
            "--language",
            language,
            "--media-tier",
            tier,
            "--compression-profile",
            ctx.compression_profile,
            "--level",
            str(ctx.zstd_level),
            "--shard-docs",
            str(shard_docs),
            "--resume",
        ]
        for tax in taxonomies:
            cmd.extend(["--taxonomy", tax])
        part_index_mode = resolve_part_index_mode(ctx.current_part or 0, ctx.index_mode)
        if part_index_mode != "full":
            cmd.extend(["--index-mode", part_index_mode])

        log(
            f"  [Build ZIM Sharded] {zim_name} -> {pack_id}-*.perg "
            f"(profile={ctx.compression_profile}, tier={tier}, shard_docs={shard_docs:,}, "
            f"level={ctx.zstd_level}, index={part_index_mode})..."
        )
        subprocess.run(cmd, check=True)

        # Verify every produced shard
        built = sorted(ctx.packs_dir.glob(f"{pack_id}-[0-9][0-9].perg"))
        if not built and base_out.is_file():
            built = [base_out]
        if not built:
            raise RuntimeError(f"pergamon build zim produced no .perg packs for {pack_id}")
        for pf in built:
            ctx.verify_pack_file(pf)
        done_marker.write_text(f"packs={len(built)}\n", encoding="utf-8")

    # Delete cached ZIM only after all output pack(s) pass BLAKE3 verification
    if zim_path.parent == zim_cache_dir:
        ctx.cleanup_cache_path(zim_cache_dir)
    else:
        ctx.cleanup_cache_path(zim_path)


class _SimpleZimReader:
    """Minimal pure-Python OpenZIM v5/v6 direct-seek blob reader for video & subtitle ZIMs."""

    def __init__(self, path: Path) -> None:
        self.path = path
        self.fp = open(path, "rb")
        self.file_len = path.stat().st_size
        hdr = self.fp.read(80)
        magic, self.major, self.minor = struct.unpack_from("<IHH", hdr, 0)
        if magic != 0x044D495A:
            raise RuntimeError(f"Not a valid OpenZIM archive: {path}")
        (
            self.article_count,
            self.cluster_count,
            self.url_ptr_pos,
            self.title_ptr_pos,
            self.cluster_ptr_pos,
            self.mime_list_pos,
        ) = struct.unpack_from("<IIQQQQ", hdr, 24)

        self.fp.seek(self.mime_list_pos)
        raw_mimes = self.fp.read(65536).split(b"\x00\x00", 1)[0]
        self.mimes = [m.decode("ascii", "ignore").split(";", 1)[0].strip().lower() for m in raw_mimes.split(b"\x00") if m]

        self.fp.seek(self.cluster_ptr_pos)
        raw_c = self.fp.read(self.cluster_count * 8)
        self.cluster_offsets = list(struct.unpack(f"<{self.cluster_count}Q", raw_c))
        order = sorted(range(self.cluster_count), key=lambda i: self.cluster_offsets[i])
        self.cluster_ends = [self.file_len] * self.cluster_count
        for pos, idx in enumerate(order):
            cur = self.cluster_offsets[idx]
            for nxt in order[pos + 1:]:
                if self.cluster_offsets[nxt] > cur:
                    self.cluster_ends[idx] = self.cluster_offsets[nxt]
                    break
        self._cache: dict[int, tuple[bool, bytes]] = {}

    def close(self) -> None:
        self.fp.close()

    def iter_entries(self) -> Iterator[tuple[str, str, int, int, str, str]]:
        """Yields `(mime, ns, cluster, blob, url, title)` for content entries."""
        with open(self.path, "rb") as ptr_f:
            ptr_f.seek(self.url_ptr_pos)
            batch = 32768
            rem = self.article_count
            while rem > 0:
                n = min(rem, batch)
                ptrs = struct.unpack(f"<{n}Q", ptr_f.read(n * 8))
                rem -= n
                for off in ptrs:
                    self.fp.seek(off)
                    head = self.fp.read(16)
                    if len(head) < 16:
                        continue
                    midx = struct.unpack_from("<H", head, 0)[0]
                    if midx >= 0xFFFD or midx >= len(self.mimes):
                        continue
                    ns = chr(head[3])
                    cluster, blob = struct.unpack_from("<II", head, 8)
                    tail = self.fp.read(512)
                    parts = tail.split(b"\x00")
                    url = parts[0].decode("utf-8", "replace")
                    title = parts[1].decode("utf-8", "replace") if len(parts) > 1 else ""
                    yield (self.mimes[midx], ns, cluster, blob, url, title)

    def read_blob(self, cluster: int, blob: int) -> bytes:
        if cluster in self._cache:
            ext, payload = self._cache[cluster]
            return self._slice_blob(payload, ext, blob)

        start = self.cluster_offsets[cluster]
        end = self.cluster_ends[cluster]
        self.fp.seek(start)
        info = self.fp.read(1)[0]
        comp = info & 0x0F
        ext = bool(info & 0x10)
        off_sz = 8 if ext else 4
        fmt = "<QQ" if ext else "<II"

        # Zero-RAM direct seek for uncompressed video clusters!
        if comp in (0, 1):
            self.fp.seek(start + 1 + blob * off_sz)
            b_start, b_end = struct.unpack(fmt, self.fp.read(off_sz * 2))
            self.fp.seek(start + 1 + b_start)
            return self.fp.read(b_end - b_start)

        comp_bytes = self.fp.read(end - (start + 1))
        if comp == 5:
            payload = subprocess.run(
                ["zstd", "-dc"], input=comp_bytes, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True
            ).stdout
        elif comp == 4:
            payload = subprocess.run(
                ["xz", "-dc"], input=comp_bytes, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=True
            ).stdout
        else:
            raise RuntimeError(f"Unsupported ZIM cluster compression {comp}")

        if len(payload) <= 16 * 1024 * 1024:
            if len(self._cache) >= 8:
                self._cache.pop(next(iter(self._cache)))
            self._cache[cluster] = (ext, payload)
        return self._slice_blob(payload, ext, blob)

    @staticmethod
    def _slice_blob(payload: bytes, ext: bool, blob: int) -> bytes:
        off_sz = 8 if ext else 4
        fmt = "<QQ" if ext else "<II"
        b_start, b_end = struct.unpack_from(fmt, payload, blob * off_sz)
        return payload[b_start:b_end]


def _transcode_video_480p(
    raw_video_path: Path, out_stem: Path, codec: str, skip_transcode: bool
) -> Path:
    """
    Compresses an instructional video to 480p H.264/AV1 + mono 28-32kbps audio per SPEC.md.
    If the transcoded output isn't smaller (e.g. Kiwix already ships a tiny 360p VP9 stream),
    keeps the smaller original file so every video is strictly as compact as possible.
    """
    ffmpeg_bin = shutil.which("ffmpeg")
    orig_size = raw_video_path.stat().st_size
    if skip_transcode or not ffmpeg_bin:
        final_ext = raw_video_path.suffix.lower()
        if final_ext not in (".mp4", ".webm"):
            final_ext = ".webm"
        dest = out_stem.with_suffix(final_ext)
        shutil.move(str(raw_video_path), str(dest))
        return dest

    if codec == "av1":
        out_path = out_stem.with_suffix(".webm")
        cmd = [
            ffmpeg_bin, "-y", "-hide_banner", "-loglevel", "error",
            "-i", str(raw_video_path),
            "-vf", "scale=-2:'min(480,ih)'",
            "-c:v", "libsvtav1", "-crf", "36", "-preset", "8",
            "-c:a", "libopus", "-ac", "1", "-b:a", "28k",
            str(out_path),
        ]
    else:
        out_path = out_stem.with_suffix(".mp4")
        cmd = [
            ffmpeg_bin, "-y", "-hide_banner", "-loglevel", "error",
            "-i", str(raw_video_path),
            "-vf", "scale=-2:'min(480,ih)'",
            "-c:v", "libx264", "-crf", "28", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-ac", "1", "-b:a", "32k",
            "-movflags", "+faststart",
            str(out_path),
        ]

    res = subprocess.run(cmd)
    if res.returncode == 0 and out_path.is_file() and 0 < out_path.stat().st_size < orig_size:
        raw_video_path.unlink(missing_ok=True)
        return out_path

    # Original was already smaller or transcode failed -> keep original directly
    out_path.unlink(missing_ok=True)
    orig_ext = raw_video_path.suffix.lower()
    if orig_ext not in (".mp4", ".webm"):
        orig_ext = ".webm"
    fallback = out_stem.with_suffix(orig_ext)
    shutil.move(str(raw_video_path), str(fallback))
    return fallback


def extract_video_zim_and_build_packs(
    ctx: PipelineContext,
    *,
    dir_url: str,
    prefix: str,
    fallback_filename: str,
    base_pack_id: str,
    base_title: str,
    description: str,
    author: str,
    license_id: str,
    taxonomies: list[str],
    videos_per_pack: int = 300,
    max_videos: int | None = None,
) -> None:
    """
    Streams videos + WebVTT subtitles + JSON metadata out of a Kiwix video ZIM
    (supports both `youtube2zim` and `kolibri2zim` / Khan Academy layouts),
    transcodes each video to 480p + mono 28-32kbps audio via `ffmpeg`, packs into
    BLAKE3-verified `.perg` + `.media/` volumes, and deletes raw files immediately.
    """
    done_marker = ctx.packs_dir / f".{base_pack_id}.complete"
    if not ctx.download_only and done_marker.is_file() and (
        ctx.is_pack_ready(base_pack_id) or _all_existing_shards_ready(ctx, base_pack_id)
    ):
        log(f"  [Skip] All video packs for {base_pack_id} already built and verified.")
        return

    zim_cache_dir, zim_url, zim_name, zim_path = _prepare_kiwix_zim_source(
        ctx,
        pack_id=base_pack_id,
        dir_url=dir_url,
        prefix=prefix,
        fallback_filename=fallback_filename,
    )
    work_dir = ctx.scratch_dir / f"vidzim_{base_pack_id}"

    if ctx.dry_run:
        ctx.download_file(zim_url, zim_path, label=f"{base_title} ({zim_name})")
        ctx.build_and_install_pack(
            builder="video",
            input_path=work_dir / "batch_01",
            pack_id=base_pack_id,
            title=base_title,
            description=description,
            source_url=zim_url,
            license_id=license_id,
            taxonomies=taxonomies,
            media_tier="full",
        )
        return

    ctx.download_file(zim_url, zim_path, label=f"{base_title} ({zim_name})")
    if ctx.download_only:
        return

    work_dir.mkdir(parents=True, exist_ok=True)
    try:
        log(f"  [Video ZIM] Scanning {zim_name} for videos, WebVTT subtitles & metadata...")
        zr = _SimpleZimReader(zim_path)
        try:
            videos: list[tuple[int, int, str, str, str]] = []  # (cluster, blob, url, title, mime)
            vtt_by_dir: dict[str, tuple[int, int, str]] = {}
            vtt_by_url: dict[str, tuple[int, int, str]] = {}
            json_entries: list[tuple[int, int, str]] = []

            for mime, ns, cluster, blob, url, title in zr.iter_entries():
                if ns in ("X", "M"):
                    continue
                url_l = url.lower()
                if mime.startswith("video/") or url_l.endswith((".mp4", ".webm")):
                    videos.append((cluster, blob, url, title, mime))
                elif url_l.endswith((".vtt", ".srt")):
                    parent = posixpath.dirname(url)
                    # Prefer English subtitles when multiple languages exist
                    if parent not in vtt_by_dir or ".en." in url_l or "/en." in url_l or url_l.endswith("en.vtt"):
                        vtt_by_dir[parent] = (cluster, blob, url)
                    vtt_by_url[url] = (cluster, blob, url)
                    vtt_by_url[os.path.basename(url)] = (cluster, blob, url)
                elif mime == "application/json" and ("videos/" in url_l or url_l.endswith(".json")):
                    json_entries.append((cluster, blob, url))

            # Build metadata lookup (youtube2zim `videos/*.json` and kolibri2zim node JSONs)
            meta_by_id: dict[str, dict[str, str]] = {}
            for cluster, blob, jurl in json_entries[:50000]:
                try:
                    raw = zr.read_blob(cluster, blob)
                    if len(raw) > 512 * 1024:
                        continue
                    obj = json.loads(raw.decode("utf-8", "ignore"))
                    if not isinstance(obj, dict):
                        continue
                    vtitle = str(obj.get("title") or "").strip()
                    vdesc = str(obj.get("description") or "").strip()
                    if not vtitle:
                        continue
                    rec = {"title": vtitle, "description": vdesc}
                    # youtube2zim fields: id, videoPath
                    for key in ("id", "videoPath"):
                        val = obj.get(key)
                        if isinstance(val, str) and val:
                            meta_by_id[val] = rec
                            meta_by_id[posixpath.dirname(val)] = rec
                    # kolibri2zim (Khan Academy) files list
                    files_list = obj.get("files")
                    if isinstance(files_list, list):
                        v_url_ref = None
                        vtt_ref = None
                        for fitem in files_list:
                            if not isinstance(fitem, dict):
                                continue
                            surl = str(fitem.get("storage_url") or fitem.get("filename") or "")
                            if surl.lower().endswith((".webm", ".mp4")):
                                v_url_ref = surl
                            elif surl.lower().endswith(".vtt"):
                                vtt_ref = surl
                        if v_url_ref:
                            if vtt_ref:
                                rec["vtt_ref"] = vtt_ref
                            meta_by_id[v_url_ref] = rec
                            meta_by_id[os.path.basename(v_url_ref)] = rec
                except Exception:
                    continue

            if max_videos is not None:
                videos = videos[:max_videos]

            total_vids = len(videos)
            log(f"  [Video ZIM] Found {total_vids:,} video(s) in {zim_name} (codec={ctx.video_codec}).")
            if total_vids == 0:
                return

            num_vols = max(1, (total_vids + videos_per_pack - 1) // videos_per_pack)
            for vol_idx in range(num_vols):
                vol = vol_idx + 1
                pid = base_pack_id if num_vols == 1 else f"{base_pack_id}-{vol:02d}"
                ptitle = base_title if num_vols == 1 else f"{base_title} (Vol. {vol:02d}/{num_vols:02d})"

                if ctx.is_pack_ready(pid):
                    log(f"  [Skip] {pid}.perg already built and verified.")
                    continue

                chunk = videos[vol_idx * videos_per_pack : (vol_idx + 1) * videos_per_pack]
                batch_dir = work_dir / f"batch_{vol:02d}"
                shutil.rmtree(batch_dir, ignore_errors=True)
                batch_dir.mkdir(parents=True, exist_ok=True)
                seen_stems: set[str] = set()

                for i, (cluster, blob, vurl, ztitle, vmime) in enumerate(chunk, start=1):
                    parent = posixpath.dirname(vurl)
                    bname = os.path.basename(vurl)
                    vid_id = os.path.basename(parent) if bname.startswith("video.") else Path(bname).stem
                    meta_rec = (
                        meta_by_id.get(vurl)
                        or meta_by_id.get(bname)
                        or meta_by_id.get(parent)
                        or meta_by_id.get(vid_id)
                        or {}
                    )
                    vtitle = meta_rec.get("title") or ztitle or vid_id.replace("_", " ").replace("-", " ").title()
                    vdesc = meta_rec.get("description") or vtitle
                    vdesc_clean = re.sub(r"\s+", " ", re.sub(r"<[^>]+>", " ", vdesc)).strip()

                    base_stem = slugify_simple(vtitle)[:64]
                    stem = base_stem
                    suffix_n = 2
                    while stem in seen_stems:
                        stem = f"{base_stem}-{suffix_n}"
                        suffix_n += 1
                    seen_stems.add(stem)

                    raw_ext = ".mp4" if "mp4" in vmime or vurl.lower().endswith(".mp4") else ".webm"
                    raw_tmp = work_dir / f"_raw_{vol}_{i}{raw_ext}"
                    try:
                        raw_tmp.write_bytes(zr.read_blob(cluster, blob))
                        final_vid = _transcode_video_480p(
                            raw_tmp, batch_dir / stem, ctx.video_codec, ctx.skip_transcode
                        )
                        if i == 1 or i % 25 == 0 or i == len(chunk):
                            log(
                                f"  [Video {vol}/{num_vols} · {i}/{len(chunk)}] "
                                f"{vtitle[:50]} -> {final_vid.name} ({fmt_bytes(final_vid.stat().st_size)})"
                            )
                    except Exception as exc:
                        log(f"  [Warn] Skipping video {vurl}: {exc}")
                        raw_tmp.unlink(missing_ok=True)
                        continue

                    # Resolve matching WebVTT subtitle
                    vtt_text = None
                    vtt_key = meta_rec.get("vtt_ref")
                    vtt_loc = (
                        (vtt_by_url.get(vtt_key) or vtt_by_url.get(os.path.basename(vtt_key)))
                        if vtt_key
                        else None
                    ) or vtt_by_dir.get(parent) or vtt_by_url.get(str(Path(vurl).with_suffix(".vtt")))
                    if vtt_loc:
                        try:
                            raw_sub = zr.read_blob(vtt_loc[0], vtt_loc[1]).decode("utf-8", "replace")
                            if vtt_loc[2].lower().endswith(".srt"):
                                vtt_text = "WEBVTT\n\n" + re.sub(r"(\d{2}:\d{2}:\d{2}),(\d{3})", r"\1.\2", raw_sub)
                            else:
                                vtt_text = raw_sub
                        except Exception:
                            vtt_text = None
                    if not vtt_text or len(vtt_text.strip()) < 10:
                        vtt_text = f"WEBVTT\n\n00:00:00.000 --> 00:00:30.000\n{vtitle}. {vdesc_clean}\n"
                    (batch_dir / f"{stem}.vtt").write_text(vtt_text, encoding="utf-8")

                    sidecar = {
                        "title": vtitle,
                        "author": author,
                        "summary": vdesc_clean[:400],
                        "taxonomy": taxonomies,
                        "language": "en",
                    }
                    (batch_dir / f"{stem}.json").write_text(json.dumps(sidecar, indent=2), encoding="utf-8")

                ctx.build_and_install_pack(
                    builder="video",
                    input_path=batch_dir,
                    pack_id=pid,
                    title=ptitle,
                    description=description,
                    source_url=zim_url,
                    license_id=license_id,
                    taxonomies=taxonomies,
                    media_tier="full",
                )
                shutil.rmtree(batch_dir, ignore_errors=True)

            done_marker.write_text(f"videos={total_vids}\n", encoding="utf-8")
        finally:
            zr.close()
        if zim_path.parent == zim_cache_dir:
            ctx.cleanup_cache_path(zim_cache_dir)
        else:
            ctx.cleanup_cache_path(zim_path)
    finally:
        ctx.cleanup_work_dir(work_dir)


# ---------------------------------------------------------------------------
# Archive.org Curated Survivor Library & CD3WD Helpers
# ---------------------------------------------------------------------------

_SURVIVOR_CACHE: list[dict] | None = None


def get_survivor_library_files(ctx: PipelineContext) -> list[dict]:
    """Fetches and caches the file list of `SurvivorLibrary-com-Collection-2026`."""
    global _SURVIVOR_CACHE
    if _SURVIVOR_CACHE is not None:
        return _SURVIVOR_CACHE

    cache_file = ctx.cache_dir / "survivor_library_index.json"
    if not ctx.dry_run and cache_file.is_file() and cache_file.stat().st_size > 1024:
        _SURVIVOR_CACHE = json.loads(cache_file.read_text(encoding="utf-8"))
        return _SURVIVOR_CACHE

    ctx.assert_online(f"fetch Survivor Library index (missing {cache_file})")
    log("  [Catalog] Fetching Survivor Library file index from Archive.org...")
    data = http_get_json(
        "https://archive.org/metadata/SurvivorLibrary-com-Collection-2026/files",
        timeout=45,
        ctx=ctx,
    )
    assert isinstance(data, dict)
    pdfs = [
        {"name": f["name"], "size": int(f.get("size") or 0)}
        for f in data.get("result", [])
        if isinstance(f, dict)
        and str(f.get("name", "")).lower().endswith(".pdf")
        and not str(f.get("name", "")).lower().endswith("_text.pdf")
    ]
    if not ctx.dry_run:
        cache_file.parent.mkdir(parents=True, exist_ok=True)
        cache_file.write_text(json.dumps(pdfs), encoding="utf-8")
    _SURVIVOR_CACHE = pdfs
    return pdfs


def download_survivor_library_categories(
    ctx: PipelineContext,
    categories: list[str],
    staging_dir: Path,
    limit: int,
    cache_group: str,
) -> int:
    """
    Downloads practical `.pdf` manuals matching `categories` from Survivor Library
    into `ctx.cache_dir / "survivor" / cache_group` (prioritizing standalone handbooks
    over multi-volume magazine runs). When processing (not `--download-only`), converts
    each cached PDF via `pdftotext` into `staging_dir` without modifying the cache.
    """
    group_cache = ctx.cache_dir / "survivor" / cache_group
    manifest_path = group_cache / "manifest.json"

    if ctx.dry_run:
        if ctx.process_only:
            status = "PRESENT" if group_cache.is_dir() else "MISSING"
            log(f"  [Dry-Run Cache {status}] Survivor Library ({cache_group}): {group_cache}")
        else:
            log(
                f"  [Dry-Run] Would fetch Survivor Library PDFs from {categories} "
                f"(limit={'unlimited' if limit == 0 else limit}) -> {group_cache}"
            )
        return 0

    if ctx.process_only:
        entries: list[dict[str, str]] = []
        if manifest_path.is_file():
            entries = json.loads(manifest_path.read_text(encoding="utf-8"))
        elif group_cache.is_dir():
            for pdf in sorted(group_cache.rglob("*.pdf")):
                rel = pdf.relative_to(group_cache)
                sub_folder = rel.parent.as_posix() if rel.parent != Path(".") else "manuals"
                stem = pdf.stem
                entries.append(
                    {
                        "rel_path": rel.as_posix(),
                        "sub_folder": sub_folder,
                        "stem": stem,
                        "title": stem.replace("_", " ").replace("-", " ").title(),
                    }
                )
        else:
            raise RuntimeError(
                f"Offline mode (--process-only): missing Survivor Library cache for '{cache_group}'.\n"
                f"  Expected at: {group_cache}\n"
                f"  Run --download-only for this part first and copy --cache ({ctx.cache_dir}) to this host."
            )

        log(f"  [Survivor Library Offline] Extracting {len(entries)} cached PDF(s) from {cache_group}...")
        ingested = 0
        for item in entries:
            pdf_path = group_cache / item["rel_path"]
            if not pdf_path.is_file():
                continue
            stage_cached_pdf(pdf_path, staging_dir / item["sub_folder"], item["stem"], item["title"])
            ingested += 1
        return ingested

    all_pdfs = get_survivor_library_files(ctx)
    cat_prefixes = tuple(c.rstrip("/") + "/" for c in categories)
    matched = [f for f in all_pdfs if f["name"].startswith(cat_prefixes)]

    # Prioritize standalone books over multi-decade journal volumes (`_vol_14_`) and keep < 80 MiB scans first
    def _sort_key(item: dict) -> tuple[int, int, str]:
        name_l = item["name"].lower()
        is_serial = 1 if ("_vol_" in name_l or "journal" in name_l or "magazine" in name_l) else 0
        oversized = 1 if item["size"] > 80 * 1024 * 1024 else 0
        return (is_serial, oversized, item["name"])

    matched.sort(key=_sort_key)
    if limit > 0:
        matched = matched[:limit]

    log(f"  [Survivor Library] Downloading {len(matched)} manuals across {', '.join(categories)}...")
    group_cache.mkdir(parents=True, exist_ok=True)
    manifest_entries: list[dict[str, str]] = []
    ingested = 0
    for idx, item in enumerate(matched, start=1):
        rel_name = item["name"]
        url = "https://archive.org/download/SurvivorLibrary-com-Collection-2026/" + urllib.parse.quote(rel_name)
        sub_parts = Path(rel_name).parts
        sub_folder = slugify_simple("-".join(sub_parts[:-1])) if len(sub_parts) > 1 else "manuals"
        stem = Path(rel_name).stem
        title = stem.replace("_", " ").replace("-", " ").title()
        rel_local = f"{sub_folder}/{stem}.pdf"
        cache_pdf = group_cache / rel_local

        try:
            ctx.download_file(url, cache_pdf, label=f"SL [{idx}/{len(matched)}] {stem[:48]}")
            manifest_entries.append(
                {"rel_path": rel_local, "sub_folder": sub_folder, "stem": stem, "title": title}
            )
            if not ctx.download_only:
                stage_cached_pdf(cache_pdf, staging_dir / sub_folder, stem, title)
            ingested += 1
        except Exception as exc:
            log(f"  [Warn] Skipping {rel_name}: {exc}")
            cache_pdf.unlink(missing_ok=True)

    manifest_path.write_text(json.dumps(manifest_entries, indent=2) + "\n", encoding="utf-8")
    return ingested


# ---------------------------------------------------------------------------
# PART 1: Medicine, Trauma, Water, Food & Agriculture (Pillars 1 & 2)
# ---------------------------------------------------------------------------


def run_part_1(ctx: PipelineContext) -> None:
    banner("PART 1 / 9 — Medicine (WikiMed/MDWiki/Hesperian), Water, Food & Agriculture (Pillars 1 & 2)")

    # 1A-0. Illustrated WikiMed & MDWiki Clinical Reference ZIMs (with diagrams & diagnostic photos)
    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/wikipedia/",
        prefix="wikipedia_en_medicine_maxi_",
        fallback_filename="wikipedia_en_medicine_maxi_2026-10.zim",
        pack_id="wikimed-clinical",
        title="WikiMed Clinical Medicine, Anatomy & Pharmacology (Illustrated)",
        description="Complete English Wikipedia Medicine portal with clinical diagrams, anatomy plates & diagnostic imagery.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["medicine", "medicine/first-aid", "medicine/infectious-disease", "medicine/pharmacology"],
    )

    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="mdwiki_en_all_maxi_",
        fallback_filename="mdwiki_en_all_maxi_2025-11.zim",
        pack_id="mdwiki-medical",
        title="MDWiki Clinical Reference & Emergency Medicine (Illustrated)",
        description="MDWiki clinical healthcare encyclopedia with medical illustrations and treatment protocols.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["medicine", "medicine/first-aid", "medicine/pharmacology"],
    )

    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="gardenology.org_en_all_",
        fallback_filename="gardenology.org_en_all_2026-09.zim",
        pack_id="gardenology-botany",
        title="Gardenology Field Botany, Herbs & Edible Plants (Illustrated)",
        description="Edible, medicinal, and garden plant identification guide with botanical photography.",
        license_id="CC-BY-SA-3.0",
        taxonomies=["agriculture", "agriculture/crops", "agriculture/foraging", "medicine/botany"],
    )

    # 1A. Hesperian Medical, Dental, Midwifery & Core Survival Manuals
    pack1 = "medical-hesperian-survival"
    if ctx.is_pack_ready(pack1):
        log(f"  [Skip] {pack1}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack1
        staging = work / "staging"
        manual_cache = ctx.cache_dir / "manuals" / pack1
        direct_manuals = [
            (
                "Where There Is No Doctor (David Werner)",
                "where-there-is-no-doctor",
                "https://archive.org/download/WhereThereIsNoDoctor-English-DavidWerner/14.DavidWerner-WhereThereIsNoDoctor.epub",
                ".epub",
            ),
            (
                "Where There Is No Dentist (Murray Dickson)",
                "where-there-is-no-dentist",
                "https://archive.org/download/Where_There_is_No_Dentist_Murray_Dickson/Where_There_is_No_Dentist_Murray_Dickson.epub",
                ".epub",
            ),
            (
                "A Book for Midwives (Susan Klein)",
                "a-book-for-midwives",
                "https://archive.org/download/ABookForMidwives/26.SusanKlien-ABookForMidwives.epub",
                ".epub",
            ),
            (
                "US Army Survival Manual FM 3-05.70 (2002)",
                "fm-3-05-70-survival",
                "https://archive.org/download/fm-3-05.70-survival-2002/FM%203-05.70%20Survival%20%202002.pdf",
                ".pdf",
            ),
            (
                "US Army Survival Field Manual FM 21-76",
                "fm-21-76-survival",
                "https://archive.org/download/FM21-76Survival1957/FM21-76Survival1957.pdf",
                ".pdf",
            ),
            (
                "Nuclear War Survival Skills (Cresson Kearny)",
                "nuclear-war-survival-skills",
                "https://archive.org/download/NuclearWarSurvivalSkills_201405/nwss.epub",
                ".epub",
            ),
        ]
        try:
            for m_title, slug, url, ext in direct_manuals:
                dl_path = manual_cache / f"{slug}{ext}"
                ctx.download_file(url, dl_path, label=m_title)
                if not ctx.dry_run and not ctx.download_only:
                    if ext == ".epub":
                        unpack_epub_to_manual_dir(dl_path, staging / slug, m_title)
                    elif ext == ".pdf":
                        stage_cached_pdf(dl_path, staging / slug, slug, m_title)

            download_survivor_library_categories(
                ctx,
                ["02_Medical_Health"],
                staging / "survivor_medical",
                ctx.survivor_limit,
                cache_group="part1_medical",
            )

            if not ctx.download_only:
                ctx.build_and_install_pack(
                    builder="manuals",
                    input_path=staging,
                    pack_id=pack1,
                    title="Medicine, Trauma, Midwifery, Dentistry & Field Survival Manuals",
                    description=(
                        "Where There Is No Doctor, Where There Is No Dentist, A Book for Midwives, "
                        "FM 3-05.70 / FM 21-76 Survival, Nuclear War Survival Skills, and historical medical/botany manuals."
                    ),
                    source_url="https://archive.org/details/WhereThereIsNoDoctor-English-DavidWerner",
                    license_id="CC-BY-NC-4.0 / Public Domain",
                    taxonomies=["medicine", "medicine/first-aid", "medicine/midwifery", "medicine/sanitation"],
                )
                ctx.cleanup_cache_path(manual_cache)
                ctx.cleanup_cache_path(ctx.cache_dir / "survivor" / "part1_medical")
        finally:
            ctx.cleanup_work_dir(work)

    # 1B. Health & Biology Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-medical-biology",
        title="Medical Sciences, Health & Biology Q&A Archive",
        description="Curated Health / Medical Sciences and Biology Stack Exchange Q&A.",
        taxonomies=["medicine", "medicine/pharmacology", "science/biology"],
        sites=[
            ("health", "health.stackexchange.com.7z"),
            ("biology", "biology.stackexchange.com.7z"),
        ],
    )

    # 1C. CD3WD Water/Sanitation/Agriculture + USDA Canning + Survivor Library Agriculture
    pack_ag = "agriculture-cd3wd-usda"
    if ctx.is_pack_ready(pack_ag):
        log(f"  [Skip] {pack_ag}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack_ag
        staging = work / "staging"
        manual_cache = ctx.cache_dir / "manuals" / pack_ag
        cd3wd_cache = ctx.cache_dir / "cd3wd"
        cd3wd_manifest = cd3wd_cache / "manifest.json"
        try:
            usda_url = "https://archive.org/download/usda-guide-home-canning/USDA-Complete-Guide-to-Home-Canning-2015-revision.epub"
            usda_dl = manual_cache / "usda-home-canning.epub"
            ctx.download_file(usda_url, usda_dl, label="USDA Complete Guide to Home Canning")
            if not ctx.dry_run and not ctx.download_only:
                unpack_epub_to_manual_dir(
                    usda_dl, staging / "usda-home-canning", "USDA Complete Guide to Home Canning (2015)"
                )

            # Fetch / load Archive.org's CD3WD12 PDF manual list
            if ctx.dry_run:
                if ctx.process_only:
                    st = "PRESENT" if cd3wd_cache.is_dir() else "MISSING"
                    log(f"  [Dry-Run Cache {st}] CD3WD manuals: {cd3wd_cache}")
                else:
                    log(f"  [Dry-Run] Would fetch CD3WD12 PDFs -> {cd3wd_cache}")
            elif ctx.process_only:
                cd3wd_files_dir = cd3wd_cache / "files"
                if cd3wd_manifest.is_file():
                    cd3wd_entries = json.loads(cd3wd_manifest.read_text(encoding="utf-8"))
                elif cd3wd_files_dir.is_dir():
                    cd3wd_entries = [
                        {"filename": p.name, "stem": p.stem}
                        for p in sorted(cd3wd_files_dir.glob("*.pdf"))
                    ]
                else:
                    raise RuntimeError(
                        f"Offline mode (--process-only): missing CD3WD cache at {cd3wd_cache}.\n"
                        f"  Run --download-only --part 1 first and copy --cache ({ctx.cache_dir}) to this host."
                    )
                log(f"  [CD3WD Offline] Extracting {len(cd3wd_entries)} cached CD3WD manual(s)...")
                for entry in cd3wd_entries:
                    pdf_p = cd3wd_files_dir / entry["filename"]
                    if pdf_p.is_file():
                        stem = entry["stem"]
                        stage_cached_pdf(pdf_p, staging / "cd3wd", stem, stem.replace("_", " ").title())
            else:
                if cd3wd_manifest.is_file():
                    cd3wd_entries = json.loads(cd3wd_manifest.read_text(encoding="utf-8"))
                    cd3wd_pdfs = [e["rel_name"] for e in cd3wd_entries if "rel_name" in e]
                else:
                    log("  [CD3WD] Fetching CD3WD Disk 1 & 2 manual list from Archive.org...")
                    cd3wd_meta = http_get_json("https://archive.org/metadata/CD3WD12", timeout=30, ctx=ctx)
                    assert isinstance(cd3wd_meta, dict)
                    cd3wd_pdfs = [
                        f["name"]
                        for f in cd3wd_meta.get("files", [])
                        if str(f.get("name", "")).lower().endswith(".pdf")
                        and not str(f.get("name", "")).lower().endswith("_text.pdf")
                    ]
                log(f"  [CD3WD] Downloading {len(cd3wd_pdfs)} CD3WD appropriate-tech manuals...")
                cd3wd_files_dir = cd3wd_cache / "files"
                cd3wd_files_dir.mkdir(parents=True, exist_ok=True)
                saved_entries: list[dict[str, str]] = []
                for idx, rel_name in enumerate(cd3wd_pdfs, start=1):
                    stem = Path(rel_name).stem.strip("_")
                    fname = f"{stem}.pdf"
                    cache_pdf = cd3wd_files_dir / fname
                    url = "https://archive.org/download/CD3WD12/" + urllib.parse.quote(rel_name)
                    try:
                        ctx.download_file(url, cache_pdf, label=f"CD3WD [{idx}/{len(cd3wd_pdfs)}] {stem[:42]}")
                        saved_entries.append({"rel_name": rel_name, "filename": fname, "stem": stem})
                        if not ctx.download_only:
                            stage_cached_pdf(cache_pdf, staging / "cd3wd", stem, stem.replace("_", " ").title())
                    except Exception as exc:
                        log(f"  [Warn] Skipping CD3WD file {rel_name}: {exc}")
                        cache_pdf.unlink(missing_ok=True)
                cd3wd_manifest.write_text(json.dumps(saved_entries, indent=2) + "\n", encoding="utf-8")

            download_survivor_library_categories(
                ctx,
                ["01_Agriculture_Food"],
                staging / "survivor_agriculture",
                ctx.survivor_limit,
                cache_group="part1_agriculture",
            )

            if not ctx.download_only:
                ctx.build_and_install_pack(
                    builder="manuals",
                    input_path=staging,
                    pack_id=pack_ag,
                    title="CD3WD Water & Agriculture, USDA Preservation & Homestead Manuals",
                    description=(
                        "CD3WD VITA/ITDG/FAO water, sanitation & sustainable agriculture manuals, "
                        "USDA Complete Guide to Home Canning, and Survivor Library food/farming handbooks."
                    ),
                    source_url="https://archive.org/details/CD3WD12",
                    license_id="Public Domain / Open Educational",
                    taxonomies=["agriculture", "agriculture/water", "agriculture/crops", "agriculture/preservation"],
                )
                ctx.cleanup_cache_path(manual_cache)
                ctx.cleanup_cache_path(cd3wd_cache)
                ctx.cleanup_cache_path(ctx.cache_dir / "survivor" / "part1_agriculture")
        finally:
            ctx.cleanup_work_dir(work)

    # 1D. Gardening, Sustainable Living, Cooking & Great Outdoors Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-agriculture-homestead",
        title="Gardening, Sustainable Living, Food Preservation & Outdoors Q&A",
        description="Gardening & Landscaping, Sustainable Living, Cooking, and Great Outdoors Stack Exchange Q&A.",
        taxonomies=["agriculture", "agriculture/crops", "agriculture/preservation", "agriculture/foraging"],
        sites=[
            ("gardening", "gardening.stackexchange.com.7z"),
            ("sustainability", "sustainability.stackexchange.com.7z"),
            ("cooking", "cooking.stackexchange.com.7z"),
            ("outdoors", "outdoors.stackexchange.com.7z"),
        ],
    )


# ---------------------------------------------------------------------------
# PART 2: Shelter, Craft, Energy, Electronics & Engineering (Pillars 3, 4 & 5)
# ---------------------------------------------------------------------------


def run_part_2(ctx: PipelineContext) -> None:
    banner("PART 2 / 9 — Shelter, Appropedia, Energypedia, iFixit Repair & Engineering (Pillars 3-5)")

    # 2A-0. Illustrated Appropriate Tech, Off-Grid Energy & Open Hardware Repair ZIMs
    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="appropedia_en_all_maxi_",
        fallback_filename="appropedia_en_all_maxi_2026-02.zim",
        pack_id="appropedia-appropriate-tech",
        title="Appropedia Appropriate Technology, Shelter & Water Blueprints (Illustrated)",
        description="Appropedia open-source blueprints for earthbag/timber shelter, rocket stoves, biosand filters & solar.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["shelter", "agriculture/water", "energy/solar-wind"],
    )

    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="energypedia_en_all_maxi_",
        fallback_filename="energypedia_en_all_maxi_2026-06.zim",
        pack_id="energypedia-offgrid",
        title="Energypedia Off-Grid Solar, Biogas & Micro-Hydro Engineering (Illustrated)",
        description="Off-grid renewable energy, micro-hydro, biogas digesters, solar PV, and clean cookstove schematics.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["energy", "energy/solar-wind", "energy/batteries"],
    )

    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/ifixit/",
        prefix="ifixit_en_all_",
        fallback_filename="ifixit_en_all_2025-12.zim",
        pack_id="ifixit-repair-guides",
        title="iFixit Open Hardware, Appliance & Electronics Repair Guides (Illustrated)",
        description="Step-by-step repair and disassembly manuals with technical repair photos.",
        license_id="CC-BY-NC-SA-3.0",
        taxonomies=["energy/repair", "engineering/tools", "computing/hardware"],
    )

    # 2A. Shelter, Knots, Construction, Metallurgy & Artisan Crafts
    pack_craft = "shelter-craft-artisan"
    if ctx.is_pack_ready(pack_craft):
        log(f"  [Skip] {pack_craft}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack_craft
        staging = work / "staging"
        manual_cache = ctx.cache_dir / "manuals" / pack_craft
        try:
            knots_url = "https://archive.org/download/TheAshleyBookOfKnots/the%20ashley%20book%20of%20knots.pdf"
            knots_pdf = manual_cache / "the-ashley-book-of-knots.pdf"
            ctx.download_file(knots_url, knots_pdf, label="The Ashley Book of Knots")
            if not ctx.dry_run and not ctx.download_only:
                stage_cached_pdf(
                    knots_pdf,
                    staging / "ashley-knots",
                    "the-ashley-book-of-knots",
                    "The Ashley Book of Knots",
                )

            download_survivor_library_categories(
                ctx,
                ["04_Construction_Building", "05_Crafts_Manufacturing", "08_Resources_Materials"],
                staging / "survivor_craft",
                ctx.survivor_limit,
                cache_group="part2_craft",
            )

            if not ctx.download_only:
                ctx.build_and_install_pack(
                    builder="manuals",
                    input_path=staging,
                    pack_id=pack_craft,
                    title="Shelter, Construction, Metallurgy, Rigging & Pre-Industrial Craft Manuals",
                    description=(
                        "Carpentry, masonry, plumbing, blacksmithing, foundry, glassmaking, soap, "
                        "textiles, raw materials, and The Ashley Book of Knots."
                    ),
                    source_url="https://archive.org/details/SurvivorLibrary-com-Collection-2026",
                    license_id="Public Domain",
                    taxonomies=["shelter", "shelter/carpentry", "shelter/masonry", "shelter/metallurgy", "shelter/textiles"],
                )
                ctx.cleanup_cache_path(manual_cache)
                ctx.cleanup_cache_path(ctx.cache_dir / "survivor" / "part2_craft")
        finally:
            ctx.cleanup_work_dir(work)

    # 2B. Mechanical, Steam, Machine Shop & Civil Engineering Field Manuals
    pack_eng = "engineering-mechanical-manuals"
    if ctx.is_pack_ready(pack_eng):
        log(f"  [Skip] {pack_eng}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack_eng
        staging = work / "staging"
        manual_cache = ctx.cache_dir / "manuals" / pack_eng
        try:
            mfg_url = "https://assets.openstax.org/oscms-prodcms/media/documents/Additive_Manufacturing_Essentials_-_WEB.pdf"
            mfg_pdf = manual_cache / "additive-manufacturing-essentials.pdf"
            ctx.download_file(mfg_url, mfg_pdf, label="OpenStax Additive Manufacturing Essentials")
            if not ctx.dry_run and not ctx.download_only:
                stage_cached_pdf(
                    mfg_pdf,
                    staging / "openstax-mfg",
                    "additive-manufacturing-essentials",
                    "OpenStax Additive Manufacturing Essentials",
                )

            download_survivor_library_categories(
                ctx,
                ["03_Engineering_Technical", "06_Transportation", "Steam Engines"],
                staging / "survivor_engineering",
                ctx.survivor_limit,
                cache_group="part2_engineering",
            )

            if not ctx.download_only:
                ctx.build_and_install_pack(
                    builder="manuals",
                    input_path=staging,
                    pack_id=pack_eng,
                    title="Mechanical, Machine Shop, Steam, Hydraulics & Civil Engineering Manuals",
                    description=(
                        "Machine tools, lathes, steam & internal combustion engines, pumps, hydraulics, "
                        "transportation, electrical machinery, and manufacturing manuals."
                    ),
                    source_url="https://archive.org/details/SurvivorLibrary-com-Collection-2026",
                    license_id="Public Domain / CC-BY-4.0",
                    taxonomies=["engineering", "engineering/tools", "engineering/engines", "engineering/hydraulics", "engineering/structures"],
                )
                ctx.cleanup_cache_path(manual_cache)
                ctx.cleanup_cache_path(ctx.cache_dir / "survivor" / "part2_engineering")
        finally:
            ctx.cleanup_work_dir(work)

    # 2C. Electronics, Amateur Radio, DIY Home Improvement & Woodworking Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-ee-diy",
        title="Electrical Engineering, Amateur Radio, Home Improvement & Woodworking Q&A",
        description="Electronics, Ham Radio, DIY Home Construction/Plumbing/Wiring, and Woodworking Q&A.",
        taxonomies=["energy", "energy/electronics", "energy/radio", "energy/repair", "shelter/carpentry"],
        sites=[
            ("electronics", "electronics.stackexchange.com.7z"),
            ("ham", "ham.stackexchange.com.7z"),
            ("diy", "diy.stackexchange.com.7z"),
            ("woodworking", "woodworking.stackexchange.com.7z"),
        ],
    )

    # 2D. Engineering, Mechanics, Bicycles & Aviation Repair Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-engineering-repair",
        title="Mechanical Engineering, Engines, Bicycles & Aviation Repair Q&A",
        description="Engineering, Motor Vehicle Maintenance & Repair, Bicycles, and Aviation Stack Exchange Q&A.",
        taxonomies=["engineering", "engineering/engines", "engineering/tools", "energy/repair"],
        sites=[
            ("engineering", "engineering.stackexchange.com.7z"),
            ("mechanics", "mechanics.stackexchange.com.7z"),
            ("bicycles", "bicycles.stackexchange.com.7z"),
            ("aviation", "aviation.stackexchange.com.7z"),
        ],
    )


# ---------------------------------------------------------------------------
# PART 3: Pure & Applied Sciences + OpenStax Textbooks (Pillars 6 & 9)
# ---------------------------------------------------------------------------


def run_part_3(ctx: PipelineContext) -> None:
    banner("PART 3 / 9 — Pure & Applied Sciences & OpenStax University Textbooks (Pillars 6 & 9)")

    # 3A. All Live English OpenStax University & High-School Textbooks
    pack_os = "openstax-university-textbooks"
    if ctx.is_pack_ready(pack_os):
        log(f"  [Skip] {pack_os}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack_os
        staging = work / "staging"
        openstax_cache = ctx.cache_dir / "openstax"
        openstax_pdfs_dir = openstax_cache / "pdfs"
        openstax_manifest = openstax_cache / "manifest.json"
        try:
            if ctx.process_only:
                if ctx.dry_run:
                    st = "PRESENT" if openstax_cache.is_dir() else "MISSING"
                    log(f"  [Dry-Run Cache {st}] OpenStax textbooks: {openstax_cache}")
                else:
                    if openstax_manifest.is_file():
                        os_entries = json.loads(openstax_manifest.read_text(encoding="utf-8"))
                    elif openstax_pdfs_dir.is_dir():
                        os_entries = [
                            {
                                "title": p.stem.replace("-", " ").title(),
                                "slug": p.stem,
                            }
                            for p in sorted(openstax_pdfs_dir.glob("*.pdf"))
                        ]
                    else:
                        raise RuntimeError(
                            f"Offline mode (--process-only): missing OpenStax cache at {openstax_cache}.\n"
                            f"  Run --download-only --part 3 first and copy --cache ({ctx.cache_dir}) to this host."
                        )
                    log(f"  [OpenStax Offline] Extracting {len(os_entries)} cached OpenStax textbook(s)...")
                    for entry in os_entries:
                        slug = entry["slug"]
                        cache_pdf = openstax_pdfs_dir / f"{slug}.pdf"
                        if cache_pdf.is_file():
                            stage_cached_pdf(cache_pdf, staging, slug, f"OpenStax: {entry['title']}")
            else:
                if not ctx.dry_run and openstax_manifest.is_file():
                    saved = json.loads(openstax_manifest.read_text(encoding="utf-8"))
                    books = [(e["title"], e["pdf_url"]) for e in saved if e.get("pdf_url")]
                else:
                    books = _discover_live_english_openstax_books(ctx)
                log(f"  [OpenStax] Discovered {len(books)} live English OpenStax textbooks.")
                manifest_entries: list[dict[str, str]] = []
                for idx, (b_title, pdf_url) in enumerate(books, start=1):
                    slug = slugify_simple(b_title)
                    cache_pdf = openstax_pdfs_dir / f"{slug}.pdf"
                    try:
                        ctx.download_file(pdf_url, cache_pdf, label=f"OpenStax [{idx}/{len(books)}] {b_title}")
                        manifest_entries.append({"title": b_title, "slug": slug, "pdf_url": pdf_url})
                        if not ctx.dry_run and not ctx.download_only:
                            stage_cached_pdf(cache_pdf, staging, slug, f"OpenStax: {b_title}")
                    except Exception as exc:
                        log(f"  [Warn] Skipping OpenStax book {b_title}: {exc}")
                        if not ctx.dry_run:
                            cache_pdf.unlink(missing_ok=True)
                if not ctx.dry_run:
                    openstax_cache.mkdir(parents=True, exist_ok=True)
                    openstax_manifest.write_text(json.dumps(manifest_entries, indent=2) + "\n", encoding="utf-8")

            download_survivor_library_categories(
                ctx,
                ["07_Science_Mathematics"],
                staging / "survivor_science",
                min(ctx.survivor_limit, 150) if ctx.survivor_limit > 0 else 0,
                cache_group="part3_science",
            )

            if not ctx.download_only:
                ctx.build_and_install_pack(
                    builder="manuals",
                    input_path=staging,
                    pack_id=pack_os,
                    title="OpenStax University & High-School STEM & Humanities Textbooks",
                    description=(
                        "Complete live English OpenStax textbook collection: Physics, Chemistry, Organic Chemistry, "
                        "Biology, Microbiology, Anatomy & Physiology, Astronomy, Calculus 1-3, Algebra, Statistics, "
                        "Computer Science, Nursing/Pharmacology, History, Economics, Government & Philosophy."
                    ),
                    source_url="https://openstax.org/subjects",
                    license_id="CC-BY-4.0",
                    taxonomies=["science", "education", "education/textbooks"],
                )
                ctx.cleanup_cache_path(openstax_cache)
                ctx.cleanup_cache_path(ctx.cache_dir / "survivor" / "part3_science")
        finally:
            ctx.cleanup_work_dir(work)

    # 3B. Physics, Chemistry, Earth Science & Astronomy Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-natural-sciences",
        title="Physics, Chemistry, Earth Science & Astronomy Q&A Archive",
        description="Physics, Chemistry, Earth Science, and Astronomy Stack Exchange Q&A.",
        taxonomies=["science", "science/physics", "science/chemistry", "science/earth", "science/astronomy"],
        sites=[
            ("physics", "physics.stackexchange.com.7z"),
            ("chemistry", "chemistry.stackexchange.com.7z"),
            ("earthscience", "earthscience.stackexchange.com.7z"),
            ("astronomy", "astronomy.stackexchange.com.7z"),
        ],
    )

    # 3C. Mathematics Stack Exchange (automatically sharded into RAM-safe ~450k-question volumes)
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-mathematics",
        title="Mathematics Stack Exchange Research & Problem-Solving Q&A",
        description="Complete Mathematics Stack Exchange Q&A archive.",
        taxonomies=["science", "science/mathematics", "education"],
        sites=[("math", "math.stackexchange.com.7z")],
        max_questions_per_shard=450_000,
    )


def _discover_live_english_openstax_books(ctx: PipelineContext) -> list[tuple[str, str]]:
    """Queries OpenStax's public Wagtail CMS API for all live English textbook PDFs."""
    ctx.assert_online("query OpenStax CMS API")
    books: list[tuple[str, str]] = []
    seen_urls: set[str] = set()
    offset = 0
    limit = 20
    while True:
        listing_url = f"https://openstax.org/apps/cms/api/v2/pages/?type=books.Book&limit={limit}&offset={offset}"
        data = http_get_json(listing_url, timeout=25, ctx=ctx)
        assert isinstance(data, dict)
        items = data.get("items", [])
        if not items:
            break
        for item in items:
            detail_url = item.get("meta", {}).get("detail_url")
            if not detail_url:
                continue
            try:
                detail = http_get_json(detail_url, timeout=25, ctx=ctx)
                assert isinstance(detail, dict)
            except Exception:
                continue
            locale = detail.get("meta", {}).get("locale", "")
            state = detail.get("book_state", "")
            pdf_url = detail.get("low_resolution_pdf_url") or detail.get("high_resolution_pdf_url") or detail.get("pdf_url")
            title = (detail.get("title") or item.get("title") or "").strip()
            if locale == "en" and state == "live" and pdf_url and pdf_url not in seen_urls:
                seen_urls.add(pdf_url)
                books.append((title, pdf_url))
        offset += len(items)
        total = int(data.get("meta", {}).get("total_count") or 0)
        if offset >= total:
            break
    books.sort(key=lambda x: x[0])
    return books


# ---------------------------------------------------------------------------
# PART 4: Computing & Software Bootstraps, RFCs & Systems Q&A (Pillar 7)
# ---------------------------------------------------------------------------


def run_part_4(ctx: PipelineContext) -> None:
    banner("PART 4 / 9 — Computing Bootstraps, Compilers, Man Pages, RFCs & Unix Q&A (Pillar 7)")

    pack_boot = "bootstrap-os-compilers"
    if ctx.is_pack_ready(pack_boot):
        log(f"  [Skip] {pack_boot}.perg already built and verified.")
    else:
        work = ctx.scratch_dir / pack_boot
        staging = work / "staging"
        tarballs: list[tuple[str, str, str | list[str], str]] = [
            ("Collapse OS (Z80/8086/6502 Forth Bootstrap OS)", "collapseos.tar.gz", "https://git.sr.ht/~vdupras/collapseos/archive/master.tar.gz", "full_source"),
            ("Dusk OS (32-bit Forth/C Post-Collapse OS)", "duskos.tar.gz", "https://git.sr.ht/~vdupras/duskos/archive/master.tar.gz", "full_source"),
            (
                "TinyCC 0.9.27 (Self-Hosting Small C Compiler)",
                "tcc-0.9.27.tar.bz2",
                [
                    "https://download-mirror.savannah.gnu.org/releases/tinycc/tcc-0.9.27.tar.bz2",
                    "https://repo.or.cz/tinycc.git/snapshot/release_0_9_27.tar.gz",
                    "https://download.savannah.gnu.org/releases/tinycc/tcc-0.9.27.tar.bz2",
                ],
                "full_source",
            ),
            ("SQLite 3.47.0 Amalgamation & Docs", "sqlite-autoconf-3470000.tar.gz", "https://www.sqlite.org/2024/sqlite-autoconf-3470000.tar.gz", "full_source"),
            (
                "GNU Make 4.4.1 Source & Manual",
                "make-4.4.1.tar.gz",
                ["https://ftpmirror.gnu.org/gnu/make/make-4.4.1.tar.gz", "https://ftp.gnu.org/gnu/make/make-4.4.1.tar.gz"],
                "full_source",
            ),
            ("BusyBox 1.36.1 POSIX Userland", "busybox-1.36.1.tar.bz2", "https://busybox.net/downloads/busybox-1.36.1.tar.bz2", "docs_and_headers"),
            (
                "GNU Bash 5.2.37 Shell",
                "bash-5.2.37.tar.gz",
                ["https://ftpmirror.gnu.org/gnu/bash/bash-5.2.37.tar.gz", "https://ftp.gnu.org/gnu/bash/bash-5.2.37.tar.gz"],
                "docs_and_headers",
            ),
            (
                "GNU Coreutils 9.5",
                "coreutils-9.5.tar.xz",
                ["https://ftpmirror.gnu.org/gnu/coreutils/coreutils-9.5.tar.xz", "https://ftp.gnu.org/gnu/coreutils/coreutils-9.5.tar.xz"],
                "docs_and_headers",
            ),
            (
                "GNU Binutils 2.43 Assembler & Linker Docs",
                "binutils-2.43.tar.xz",
                ["https://ftpmirror.gnu.org/gnu/binutils/binutils-2.43.tar.xz", "https://ftp.gnu.org/gnu/binutils/binutils-2.43.tar.xz"],
                "docs_only",
            ),
            (
                "GCC 14.2.0 Compiler Internals & Manuals",
                "gcc-14.2.0.tar.xz",
                ["https://ftpmirror.gnu.org/gnu/gcc/gcc-14.2.0/gcc-14.2.0.tar.xz", "https://ftp.gnu.org/gnu/gcc/gcc-14.2.0/gcc-14.2.0.tar.xz"],
                "docs_only",
            ),
            (
                "GNU C Library (glibc 2.40) Manual",
                "glibc-2.40.tar.xz",
                ["https://ftpmirror.gnu.org/gnu/glibc/glibc-2.40.tar.xz", "https://ftp.gnu.org/gnu/glibc/glibc-2.40.tar.xz"],
                "docs_only",
            ),
            ("Linux LTS 6.12.1 Kernel Documentation", "linux-6.12.1.tar.xz", "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.1.tar.xz", "linux_docs"),
            ("Linux man-pages 6.9.1 (man1-man8)", "man-pages-6.9.1.tar.xz", "https://mirrors.edge.kernel.org/pub/linux/docs/man-pages/man-pages-6.9.1.tar.xz", "man_pages"),
        ]

        boot_cache = ctx.cache_dir / "bootstrap"
        tar_cache = boot_cache / "tarballs"
        rfc_cache = boot_cache / "rfcs"
        try:
            cached_tarballs: list[tuple[str, str, Path, str]] = []
            for label, fname, url, mode in tarballs:
                arc_path = tar_cache / fname
                ctx.download_file(url, arc_path, label=label)
                cached_tarballs.append((label, fname, arc_path, mode))

            # Sync complete IETF RFC text archive via official RFC Editor rsync into cache
            if ctx.dry_run:
                if ctx.process_only:
                    st = "PRESENT" if rfc_cache.is_dir() else "MISSING"
                    log(f"  [Dry-Run Cache {st}] IETF RFC archive: {rfc_cache}")
                else:
                    log(f"  [Dry-Run] rsync -az rsync.rfc-editor.org::rfcs-text-only -> {rfc_cache}")
            elif ctx.process_only:
                if not rfc_cache.is_dir() or not list(rfc_cache.glob("rfc*.txt")):
                    raise RuntimeError(
                        f"Offline mode (--process-only): missing cached IETF RFCs at {rfc_cache}.\n"
                        f"  Run --download-only --part 4 first and copy --cache ({ctx.cache_dir}) to this host."
                    )
            else:
                existing_rfcs = len(list(rfc_cache.glob("rfc*.txt"))) if rfc_cache.is_dir() else 0
                if existing_rfcs > 20:
                    log(f"  [Cached] IETF RFC archive ({existing_rfcs:,} files in {rfc_cache})")
                else:
                    _fetch_ietf_rfcs(ctx, rfc_cache)

            if not ctx.download_only:
                if not ctx.dry_run:
                    for label, fname, arc_path, mode in cached_tarballs:
                        _ingest_bootstrap_tarball(
                            arc_path, staging / slugify_simple(fname.split(".")[0]), label, mode
                        )
                    rfc_stage = staging / "ietf-rfcs"
                    shutil.rmtree(rfc_stage, ignore_errors=True)
                    shutil.copytree(rfc_cache, rfc_stage)

                ctx.build_and_install_pack(
                    builder="folder",
                    input_path=staging,
                    pack_id=pack_boot,
                    title="Collapse OS, Dusk OS, TCC, Linux Kernel Docs, POSIX Man Pages, GNU Manuals & IETF RFCs",
                    description=(
                        "Complete source & docs for Collapse OS, Dusk OS, TinyCC, SQLite, GNU Make; "
                        "Linux 6.12 Documentation/, Linux man-pages 6.9, GCC/Binutils/glibc/Bash/Coreutils/BusyBox "
                        "manuals, and the IETF RFC protocol specification archive."
                    ),
                    source_url="https://www.kernel.org/",
                    license_id="GPL-2.0 / MIT / BSD / IETF",
                    taxonomies=["computing", "computing/systems", "computing/compilers", "computing/networking", "computing/hardware"],
                )
                ctx.cleanup_cache_path(boot_cache)
        finally:
            ctx.cleanup_work_dir(work)

    # 4B. Unix & Linux, Server Fault & Retrocomputing Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-unix-serverfault",
        title="Unix & Linux, Server Fault & Retrocomputing Systems Q&A",
        description="Unix & Linux administration, Server Fault networking/storage, and Retrocomputing hardware/ISA Q&A.",
        taxonomies=["computing", "computing/systems", "computing/networking", "computing/hardware"],
        sites=[
            ("unix", "unix.stackexchange.com.7z"),
            ("serverfault", "serverfault.com.7z"),
            ("retrocomputing", "retrocomputing.stackexchange.com.7z"),
        ],
    )

    # 4C. Super User & Ask Ubuntu Troubleshooting Q&A (sharded if > 450k questions)
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-superuser",
        title="Super User Hardware, OS & Networking Troubleshooting Q&A",
        description="Super User computer hardware, OS, shell, and networking troubleshooting archive.",
        taxonomies=["computing", "computing/systems", "computing/hardware"],
        sites=[("superuser", "superuser.com.7z")],
        max_questions_per_shard=450_000,
    )


def _ingest_bootstrap_tarball(arc_path: Path, out_dir: Path, project_title: str, mode: str) -> None:
    """
    Streams a bootstrap source/doc tarball and writes `.md` / `.txt` / `.html` files
    so `pergamon build folder` indexes code, `.texi` manuals, and `man1..man8` pages cleanly.
    """
    log(f"  [Ingest Bootstrap] {project_title} ({mode})...")
    out_dir.mkdir(parents=True, exist_ok=True)
    groff_bin = shutil.which("groff")

    code_exts = {
        ".c", ".h", ".s", ".S", ".asm", ".fs", ".fth", ".4th", ".forth",
        ".sh", ".mk", ".py", ".awk",
    }
    doc_exts = {".md", ".rst", ".txt", ".html", ".htm", ".texi"}

    out_root = out_dir.resolve()
    with tarfile.open(arc_path, mode="r:*") as tf:
        for member in tf:
            if not member.isfile() or member.size == 0 or member.size > 4 * 1024 * 1024:
                continue
            member_posix = PurePosixPath(member.name)
            if member_posix.is_absolute() or ".." in member_posix.parts:
                continue
            parts = member_posix.parts
            rel_inside = "/".join(parts[1:]) if len(parts) > 1 else member.name
            rel_lower = rel_inside.lower()
            ext = Path(rel_inside).suffix.lower()
            bname = Path(rel_inside).name

            keep_as_doc = False
            keep_as_code = False
            keep_as_man = False

            if mode == "linux_docs":
                if not rel_inside.startswith("Documentation/"):
                    continue
                if ext in (".rst", ".txt", ".md", ".svg"):
                    keep_as_doc = True
            elif mode == "man_pages":
                if re.search(r"(^|/)man[1-8]/[^/]+\.[1-8][a-z]*$", rel_lower):
                    keep_as_man = True
            elif mode == "docs_only":
                if ext in doc_exts or bname.upper().startswith(("README", "NEWS", "INSTALL", "ARCH")):
                    if "testsuite/" not in rel_lower and "test/" not in rel_lower:
                        keep_as_doc = True
            elif mode == "docs_and_headers":
                if ext in doc_exts or bname.upper().startswith(("README", "INSTALL", "TODO")):
                    keep_as_doc = True
                elif ext == ".h" and ("include/" in rel_lower or len(parts) <= 3):
                    keep_as_code = True
            elif mode == "full_source":
                if "test/" in rel_lower or "tests/" in rel_lower:
                    continue
                if ext in doc_exts or bname.upper().startswith(("README", "DESIGN", "ARCH", "BOOT", "LICENSE")):
                    keep_as_doc = True
                elif ext in code_exts or bname in ("Makefile", "configure"):
                    keep_as_code = True

            if not (keep_as_doc or keep_as_code or keep_as_man):
                continue

            fobj = tf.extractfile(member)
            if fobj is None:
                continue
            raw_bytes = fobj.read()
            text = raw_bytes.decode("utf-8", "replace")

            safe_rel = re.sub(r"[^A-Za-z0-9._/-]+", "_", rel_inside).strip("/")
            if not safe_rel:
                continue
            safe_posix = PurePosixPath(safe_rel)
            if safe_posix.is_absolute() or ".." in safe_posix.parts:
                continue
            if keep_as_man or keep_as_code or ext not in (".md", ".html", ".htm", ".txt", ".svg"):
                dest_rel = f"{safe_rel}.md"
            else:
                dest_rel = safe_rel
            dest = (out_root / dest_rel).resolve()
            if not dest.is_relative_to(out_root):
                continue
            dest.parent.mkdir(parents=True, exist_ok=True)
            if keep_as_man:
                rendered = _render_manpage(raw_bytes, text, groff_bin)
                dest.write_text(
                    f"# Linux Manual Page: {bname}\n\n```text\n{rendered}\n```\n",
                    encoding="utf-8",
                )
            elif keep_as_code:
                lang = ext.lstrip(".") or "text"
                dest.write_text(
                    f"# {project_title} — `{rel_inside}`\n\n```{lang}\n{text}\n```\n",
                    encoding="utf-8",
                )
            else:
                if ext == ".svg":
                    dest.write_bytes(raw_bytes)
                elif ext in (".rst", ".texi") or not ext:
                    dest.write_text(f"# {project_title} — {rel_inside}\n\n{text}\n", encoding="utf-8")
                else:
                    dest.write_text(text, encoding="utf-8")


def _render_manpage(raw_bytes: bytes, fallback_text: str, groff_bin: str | None) -> str:
    if groff_bin:
        try:
            res = subprocess.run(
                [groff_bin, "-mandoc", "-Tutf8", "-P-cbou"],
                input=raw_bytes,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )
            if res.returncode == 0 and res.stdout:
                cleaned = re.sub(r".\x08", "", res.stdout.decode("utf-8", "replace"))
                if len(cleaned.strip()) > 40:
                    return cleaned.strip()
        except Exception:
            pass
    # Pure-Python fallback stripping basic troff comment lines
    lines = [ln for ln in fallback_text.splitlines() if not ln.startswith('.\\"')]
    return "\n".join(lines).strip()


def _fetch_ietf_rfcs(ctx: PipelineContext, rfc_out_dir: Path) -> None:
    ctx.assert_online("sync IETF RFC archive")
    rfc_out_dir.mkdir(parents=True, exist_ok=True)
    rsync_bin = shutil.which("rsync")
    if rsync_bin:
        log("  [RFCs] Syncing IETF RFC text archive via rsync.rfc-editor.org::rfcs-text-only...")
        res = subprocess.run(
            [
                rsync_bin,
                "-az",
                "--timeout=45",
                "--include=rfc[0-9]*.txt",
                "--include=rfc-index.txt",
                "--exclude=*",
                "rsync.rfc-editor.org::rfcs-text-only",
                str(rfc_out_dir) + "/",
            ]
        )
        txt_count = len(list(rfc_out_dir.glob("rfc*.txt")))
        if res.returncode == 0 and txt_count > 100:
            log(f"  [RFCs] Synced {txt_count:,} RFC specification documents via rsync.")
            return
        log("  [Warn] rsync port 873 unavailable or blocked; falling back to core protocol RFCs over HTTPS...")

    # HTTPS fallback for foundational Internet & POSIX bootstrap RFCs if port 873 is firewalled
    core_rfcs = [
        (768, "UDP"), (791, "IPv4"), (792, "ICMP"), (793, "TCP"), (826, "ARP"),
        (959, "FTP"), (1034, "DNS-Concepts"), (1035, "DNS-Implementation"),
        (1950, "ZLIB"), (1951, "DEFLATE"), (1952, "GZIP"), (2131, "DHCP"),
        (2616, "HTTP-1.1-Classic"), (3629, "UTF-8"), (3986, "URI"), (4251, "SSH-Arch"),
        (5321, "SMTP"), (5322, "Internet-Message-Format"), (6455, "WebSocket"),
        (6762, "mDNS"), (6763, "DNS-SD"), (7159, "JSON"), (8200, "IPv6"),
        (8446, "TLS-1.3"), (8478, "Zstandard"), (9110, "HTTP-Semantics"),
        (9112, "HTTP-1.1"), (9293, "TCP-Updated"),
    ]
    for num, slug in core_rfcs:
        url = f"https://www.rfc-editor.org/rfc/rfc{num}.txt"
        dest = rfc_out_dir / f"rfc{num}-{slug}.txt"
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                dest.write_bytes(resp.read())
        except Exception as exc:
            log(f"  [Warn] Could not fetch RFC {num}: {exc}")


# ---------------------------------------------------------------------------
# PART 5: Pocket Wikipedia, Sister Wikimedia, Wiktionary, Culture & Videos
# ---------------------------------------------------------------------------


def run_part_5(ctx: PipelineContext) -> None:
    banner("PART 5 / 9 — Illustrated Wikibooks/Wikivoyage, Wiktionary, Culture Q&A & STEM/Survival Videos")

    lang = ctx.lang
    lang_upper = lang.upper()

    # 5A. Simple English Wikipedia (Single Pack; included when lang == en)
    if lang == "en":
        build_wikimedia_dump_sharded(
            ctx,
            dump_url="https://dumps.wikimedia.org/simplewiki/latest/simplewiki-latest-pages-articles.xml.bz2",
            base_pack_id="wikipedia-simple",
            base_title="Simple English Wikipedia",
            description="Complete Simple English Wikipedia distilled for rapid reading and youth education.",
            taxonomies=["education", "education/reference"],
            shard_docs=1_000_000,
            expected_single_pack=True,
            language="en",
        )

    # 5B. Illustrated Wikibooks ZIM (with textbook diagrams & figures)
    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/wikibooks/",
        prefix=f"wikibooks_{lang}_all_maxi_",
        fallback_filename=f"wikibooks_{lang}_all_maxi_2026-10.zim",
        pack_id=f"wikibooks-{lang}",
        title=f"Wikibooks ({lang_upper}) Open Textbooks & Handbooks (Illustrated)",
        description=f"Complete {lang_upper} Wikibooks open textbooks, engineering guides, and cookbooks with diagrams.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["education", "education/textbooks"],
        language=lang,
    )

    # 5C. Illustrated Wikivoyage ZIM (with regional & city maps)
    build_kiwix_zim_pack(
        ctx,
        dir_url="https://download.kiwix.org/zim/wikivoyage/",
        prefix=f"wikivoyage_{lang}_all_maxi_",
        fallback_filename=f"wikivoyage_{lang}_all_maxi_2026-12.zim",
        pack_id=f"wikivoyage-{lang}",
        title=f"Wikivoyage ({lang_upper}) World Geography & Regional Field Guide (Illustrated)",
        description=f"Complete {lang_upper} Wikivoyage world cities, regions, transport, and regional maps.",
        license_id="CC-BY-SA-4.0",
        taxonomies=["local", "education/reference"],
        language=lang,
    )

    # 5D. Wikiversity (Open Courses & Curricula; English only if no dump for other lang)
    if lang == "en":
        build_wikimedia_dump_sharded(
            ctx,
            dump_url="https://dumps.wikimedia.org/enwikiversity/latest/enwikiversity-latest-pages-articles.xml.bz2",
            base_pack_id="wikiversity-en",
            base_title="English Wikiversity Open Courses & Curricula",
            description="Complete English Wikiversity learning modules, STEM courses, and pedagogy.",
            taxonomies=["education", "education/pedagogy"],
            shard_docs=1_000_000,
            expected_single_pack=True,
            language="en",
        )

    # 5E. Wiktionary Lexicon (Stream-sharded into ~2M-entry volumes so total pack count stays compact)
    build_wikimedia_dump_sharded(
        ctx,
        dump_url=f"https://dumps.wikimedia.org/{lang}wiktionary/latest/{lang}wiktionary-latest-pages-articles.xml.bz2",
        base_pack_id=f"wiktionary-{lang}",
        base_title=f"Wiktionary ({lang_upper}) Dictionary & Etymology",
        description=f"{lang_upper} Wiktionary definitions, grammar, pronunciations, and multilingual translations.",
        taxonomies=["culture", "culture/languages"],
        shard_docs=2_000_000,
        expected_single_pack=False,
        language=lang,
    )

    # 5F. History, Law, Philosophy, Linguistics, Music & Pedagogy Q&A
    build_merged_stackexchange_pack(
        ctx,
        pack_id="stackexchange-culture-law-history",
        title="History, Law, Philosophy, Linguistics, Music & Teaching Q&A",
        description="History, Law, Philosophy, Linguistics, Music Practice & Theory, and Math Educators Q&A.",
        taxonomies=["culture", "culture/history", "culture/law", "culture/philosophy", "culture/languages", "culture/music"],
        sites=[
            ("history", "history.stackexchange.com.7z"),
            ("law", "law.stackexchange.com.7z"),
            ("philosophy", "philosophy.stackexchange.com.7z"),
            ("linguistics", "linguistics.stackexchange.com.7z"),
            ("music", "music.stackexchange.com.7z"),
            ("matheducators", "matheducators.stackexchange.com.7z"),
        ],
    )

    # 5G. Compressed 480p Instructional Video Packs + Searchable WebVTT Transcripts
    extract_video_zim_and_build_packs(
        ctx,
        dir_url="https://download.kiwix.org/zim/videos/",
        prefix="quickguidesformedicine_en_all_",
        fallback_filename="quickguidesformedicine_en_all_2026-11.zim",
        base_pack_id="video-medicine-procedures",
        base_title="Quick Guides for Medicine — Clinical Procedure Videos",
        description="Compact 480p clinical & emergency medical procedure videos with searchable transcripts.",
        author="Quick Guides for Medicine",
        license_id="CC-BY-4.0",
        taxonomies=["medicine", "medicine/first-aid", "education"],
        videos_per_pack=ctx.videos_per_pack,
    )

    extract_video_zim_and_build_packs(
        ctx,
        dir_url="https://download.kiwix.org/zim/videos/",
        prefix="biologycourses_en_all_",
        fallback_filename="biologycourses_en_all_2026-09.zim",
        base_pack_id="video-biology-courses",
        base_title="Biology & Microbiology Instructional Video Courses",
        description="Compact 480p biology, microbiology, and laboratory science lectures with transcripts.",
        author="Biology Courses",
        license_id="CC-BY-4.0",
        taxonomies=["science/biology", "medicine", "education"],
        videos_per_pack=ctx.videos_per_pack,
    )

    extract_video_zim_and_build_packs(
        ctx,
        dir_url="https://download.kiwix.org/zim/videos/",
        prefix="lrnselfreliance_en_all_",
        fallback_filename="lrnselfreliance_en_all_2026-09.zim",
        base_pack_id="video-self-reliance",
        base_title="Self-Reliance, Homesteading & Practical Craft Videos",
        description="Compact 480p hands-on self-reliance, food preservation, carpentry & off-grid skills videos.",
        author="LRN Self Reliance",
        license_id="CC-BY-4.0",
        taxonomies=["agriculture", "shelter", "education"],
        videos_per_pack=ctx.videos_per_pack,
    )

    extract_video_zim_and_build_packs(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="crashcourse_en_all_",
        fallback_filename="crashcourse_en_all_2026-11.zim",
        base_pack_id="video-crashcourse-stem",
        base_title="CrashCourse Complete STEM, Anatomy, Engineering & History Video Series",
        description="Compact 480p CrashCourse video courses across Physics, Chemistry, Biology, Anatomy, Engineering & History.",
        author="CrashCourse",
        license_id="CC-BY-NC-4.0",
        taxonomies=["education", "science", "medicine", "culture/history"],
        videos_per_pack=ctx.videos_per_pack,
    )


def _build_curated_video_pack(ctx: PipelineContext) -> None:
    pack_vid = "khan-skills-video"
    if ctx.is_pack_ready(pack_vid):
        log(f"  [Skip] {pack_vid}.perg already built and verified.")
        return

    work = ctx.scratch_dir / pack_vid
    staging = work / "videos"
    curated_ia_videos = [
        (
            "KA-converted-cc8sUv2SuaY",
            "kidney-and-nephron-physiology",
            "Human Physiology: The Kidney and Nephron",
            "Khan Academy",
            ["medicine", "science/biology"],
        ),
        (
            "Four_Fundamental_Forces_In_The_Universe_Tutorial_",
            "four-fundamental-forces-physics",
            "Physics: Four Fundamental Forces in the Universe",
            "Khan Academy",
            ["science/physics", "education"],
        ),
        (
            "KA-converted-9Ek61w1LxSc",
            "algebra-simple-equations",
            "Mathematics: Solving Simple Algebraic Equations",
            "Khan Academy",
            ["science/mathematics", "education"],
        ),
        (
            "KA-converted--ROhfKyxgCo",
            "genetics-sex-linked-traits",
            "Biology: Genetics and Sex-Linked Traits",
            "Khan Academy",
            ["science/biology", "education"],
        ),
        (
            "26-0014-015-dod-111479286",
            "basic-life-support-cpr-training",
            "Emergency First Aid: Basic Life Support & CPR Overview",
            "American Red Cross / US DoD Public Domain",
            ["medicine/first-aid", "education"],
        ),
    ]

    try:
        if ctx.dry_run:
            for item_id, slug, vtitle, _, _ in curated_ia_videos:
                ctx.download_file(f"https://archive.org/metadata/{item_id}", work / f"{slug}.json", label=vtitle)
            ctx.build_and_install_pack(
                builder="video",
                input_path=staging,
                pack_id=pack_vid,
                title="Curated Instructional Video & Searchable Transcripts",
                description="Khan Academy STEM & physiology tutorials and public-domain Basic Life Support video.",
                source_url="https://archive.org/details/khanacademy",
                license_id="CC-BY-NC-SA-3.0 / Public Domain",
                taxonomies=["education", "medicine/first-aid", "science"],
                media_tier="full",
            )
            return

        staging.mkdir(parents=True, exist_ok=True)
        for item_id, slug, vtitle, author, tax in curated_ia_videos:
            try:
                meta = http_get_json(f"https://archive.org/metadata/{item_id}", timeout=25)
                assert isinstance(meta, dict)
                files = meta.get("files", [])
                mp4s = [
                    f for f in files
                    if str(f.get("name", "")).lower().endswith(".mp4")
                    and int(f.get("size") or 0) > 0
                ]
                if not mp4s:
                    continue
                # Pick smallest clean MP4 derivative (360p/480p friendly)
                mp4s.sort(key=lambda f: int(f.get("size") or 0))
                chosen_mp4 = mp4s[0]["name"]
                mp4_url = f"https://archive.org/download/{item_id}/{urllib.parse.quote(chosen_mp4)}"
                dest_mp4 = staging / f"{slug}.mp4"
                ctx.download_file(mp4_url, dest_mp4, label=vtitle)

                raw_desc = meta.get("metadata", {}).get("description", "")
                if isinstance(raw_desc, list):
                    raw_desc = " ".join(str(x) for x in raw_desc)
                clean_desc = re.sub(r"<[^>]+>", " ", str(raw_desc))
                clean_desc = re.sub(r"\s+", " ", clean_desc).strip() or vtitle

                # Check if item ships an .srt or .vtt subtitle; otherwise synthesize an indexed overview .vtt
                vtt_content = _try_fetch_ia_subtitles(item_id, files)
                if not vtt_content:
                    vtt_content = (
                        "WEBVTT\n\n"
                        "00:00:00.000 --> 00:00:30.000\n"
                        f"{vtitle}. {clean_desc}\n"
                    )
                (staging / f"{slug}.vtt").write_text(vtt_content, encoding="utf-8")
                sidecar = {
                    "title": vtitle,
                    "author": author,
                    "summary": clean_desc[:400],
                    "taxonomy": tax,
                    "language": "en",
                }
                (staging / f"{slug}.json").write_text(json.dumps(sidecar, indent=2), encoding="utf-8")
            except Exception as exc:
                log(f"  [Warn] Skipping video {item_id}: {exc}")

        ctx.build_and_install_pack(
            builder="video",
            input_path=staging,
            pack_id=pack_vid,
            title="Curated Instructional Video & Searchable Transcripts",
            description="Khan Academy STEM & physiology tutorials and public-domain Basic Life Support video.",
            source_url="https://archive.org/details/khanacademy",
            license_id="CC-BY-NC-SA-3.0 / Public Domain",
            taxonomies=["education", "medicine/first-aid", "science"],
            media_tier="full",
        )
    finally:
        ctx.cleanup_work_dir(work)


def _try_fetch_ia_subtitles(item_id: str, files: list[dict]) -> str | None:
    for f in files:
        fname = str(f.get("name", ""))
        if fname.lower().endswith(".vtt"):
            url = f"https://archive.org/download/{item_id}/{urllib.parse.quote(fname)}"
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=15) as r:
                return r.read().decode("utf-8", "replace")
        if fname.lower().endswith(".srt"):
            url = f"https://archive.org/download/{item_id}/{urllib.parse.quote(fname)}"
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=15) as r:
                srt = r.read().decode("utf-8", "replace")
                vtt_body = re.sub(r"(\d{2}:\d{2}:\d{2}),(\d{3})", r"\1.\2", srt)
                return "WEBVTT\n\n" + vtt_body
    return None


# ---------------------------------------------------------------------------
# PART 6: Project Gutenberg World Library (75,000+ Books, Stream-Sharded)
# ---------------------------------------------------------------------------


def run_part_6(ctx: PipelineContext) -> None:
    banner("PART 6 / 9 — Project Gutenberg World Library (75,000+ Classic Books, Pillar 8)")

    base_id = "gutenberg-world"
    done_marker = ctx.packs_dir / f".{base_id}.complete"
    if not ctx.download_only and done_marker.is_file() and _all_existing_shards_ready(ctx, base_id):
        log(f"  [Skip] All {base_id} volumes already built and verified.")
        return

    catalog_url = "https://www.gutenberg.org/cache/epub/feeds/pg_catalog.csv.gz"
    books_zip_url = "https://www.gutenberg.org/cache/epub/feeds/txt-files.tar.zip"
    gut_cache = ctx.cache_dir / "gutenberg"
    work = ctx.scratch_dir / base_id
    cat_path = gut_cache / "pg_catalog.csv.gz"
    zip_path = gut_cache / "txt-files.tar.zip"

    if ctx.dry_run:
        ctx.download_file(catalog_url, cat_path, label="Project Gutenberg Catalog CSV")
        ctx.download_file(books_zip_url, zip_path, label="Project Gutenberg Complete Text Archive")
        ctx.build_and_install_pack(
            builder="gutenberg",
            input_path=work / "batch_01",
            pack_id=f"{base_id}-01",
            title="Project Gutenberg World Library (Vol. 01)",
            description="Classic literature, philosophy, history, law, and science from Project Gutenberg.",
            source_url="https://www.gutenberg.org/",
            license_id="Public Domain",
            taxonomies=["culture"],
        )
        return

    ctx.download_file(catalog_url, cat_path, label="Project Gutenberg Catalog CSV")
    ctx.download_file(books_zip_url, zip_path, label="Project Gutenberg Bulk Text Archive")
    if ctx.download_only:
        return

    work.mkdir(parents=True, exist_ok=True)
    try:
        catalog = _load_gutenberg_catalog(cat_path)
        log(f"  [Gutenberg] Loaded metadata for {len(catalog):,} cataloged books.")

        # Stream `unzip -p txt-files.tar.zip` -> Python `tarfile.open(mode="r|*")` with ZERO 40 GiB disk unpack!
        unzip_proc = subprocess.Popen(
            ["unzip", "-p", str(zip_path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        assert unzip_proc.stdout is not None

        shard_num = 1
        books_in_shard = 0
        seen_book_ids: set[int] = set()
        batch_dir = work / f"batch_{shard_num:02d}"
        skipping_shard = ctx.is_pack_ready(f"{base_id}-{shard_num:02d}")
        if skipping_shard:
            log(f"  [Fast-Forward] {base_id}-{shard_num:02d}.perg already verified; skipping batch...")
        else:
            shutil.rmtree(batch_dir, ignore_errors=True)
            batch_dir.mkdir(parents=True, exist_ok=True)

        def _flush_gutenberg_batch(vol: int, count: int) -> None:
            if count == 0:
                return
            pid = f"{base_id}-{vol:02d}"
            if not ctx.is_pack_ready(pid):
                ctx.build_and_install_pack(
                    builder="gutenberg",
                    input_path=work / f"batch_{vol:02d}",
                    pack_id=pid,
                    title=f"Project Gutenberg World Library (Vol. {vol:02d})",
                    description="Classic world literature, philosophy, history, constitutions, and foundational science.",
                    source_url="https://www.gutenberg.org/",
                    license_id="Public Domain",
                    taxonomies=["culture"],
                )
            shutil.rmtree(work / f"batch_{vol:02d}", ignore_errors=True)

        id_re = re.compile(r"(?:pg|^|/)(\d+)(?:-\d+)?\.txt$", re.I)

        with tarfile.open(fileobj=unzip_proc.stdout, mode="r|*") as tf:
            for member in tf:
                if not member.isfile() or member.size < 256 or member.size > 25 * 1024 * 1024:
                    continue
                m = id_re.search(member.name)
                if not m:
                    continue
                book_id = int(m.group(1))
                if book_id in seen_book_ids:
                    continue
                meta_row = catalog.get(book_id)
                # Default to English + major European/classical texts; skip non-Text audio/index items
                if meta_row and meta_row.get("type", "Text") != "Text":
                    continue

                fobj = tf.extractfile(member)
                if fobj is None:
                    continue
                raw_bytes = fobj.read()
                seen_book_ids.add(book_id)

                if not skipping_shard:
                    html_doc = _gutenberg_txt_to_html(book_id, raw_bytes, meta_row)
                    if html_doc:
                        (batch_dir / f"pg_{book_id:06d}.html").write_text(html_doc, encoding="utf-8")
                        books_in_shard += 1
                    else:
                        continue
                else:
                    books_in_shard += 1

                if books_in_shard >= ctx.gutenberg_shard_docs:
                    if not skipping_shard:
                        _flush_gutenberg_batch(shard_num, books_in_shard)
                    shard_num += 1
                    books_in_shard = 0
                    batch_dir = work / f"batch_{shard_num:02d}"
                    skipping_shard = ctx.is_pack_ready(f"{base_id}-{shard_num:02d}")
                    if skipping_shard:
                        log(f"  [Fast-Forward] {base_id}-{shard_num:02d}.perg already verified; skipping batch...")
                    else:
                        shutil.rmtree(batch_dir, ignore_errors=True)
                        batch_dir.mkdir(parents=True, exist_ok=True)

        if books_in_shard > 0 and not skipping_shard:
            _flush_gutenberg_batch(shard_num, books_in_shard)

        ret = unzip_proc.wait()
        if ret != 0:
            raise RuntimeError(f"unzip -p failed with code {ret}")
        done_marker.write_text(f"books={len(seen_book_ids)}\n", encoding="utf-8")
        ctx.cleanup_cache_path(gut_cache)
    finally:
        ctx.cleanup_work_dir(work)


def _load_gutenberg_catalog(gz_path: Path) -> dict[int, dict[str, str]]:
    cat: dict[int, dict[str, str]] = {}
    with gzip.open(gz_path, "rt", encoding="utf-8", errors="replace") as gf:
        reader = csv.DictReader(gf)
        for row in reader:
            tid = (row.get("Text#") or "").strip()
            if not tid.isdigit():
                continue
            title = re.sub(r"\s+", " ", (row.get("Title") or "").strip())
            author = re.sub(r"\s+", " ", (row.get("Authors") or "").strip())
            issued = (row.get("Issued") or "")[:4]
            lang = (row.get("Language") or "en").split(";")[0].strip() or "en"
            subjects = (row.get("Subjects") or "").strip()
            locc = (row.get("LoCC") or "").strip()
            bookshelves = (row.get("Bookshelves") or "").strip()
            cat[int(tid)] = {
                "type": (row.get("Type") or "Text").strip(),
                "title": title,
                "author": author,
                "year": issued if issued.isdigit() else "",
                "lang": lang,
                "subjects": subjects,
                "locc": locc,
                "bookshelves": bookshelves,
            }
    return cat


_CHAPTER_HEADING_RE = re.compile(
    r"^(?:CHAPTER|BOOK|PART|ACT|SCENE|CANTO|SECTION|VOLUME|LETTER)\s+[IVXLCDM0-9]+\b.*$",
    re.I,
)


def _gutenberg_txt_to_html(
    book_id: int, raw_bytes: bytes, meta: dict[str, str] | None
) -> str | None:
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError:
        text = raw_bytes.decode("latin-1", "replace")

    # Strip standard Project Gutenberg header & footer boilerplate markers
    start_m = re.search(r"\*\*\*\s*START OF (?:THE|THIS) PROJECT GUTENBERG.*?\*\*\*", text, re.I)
    if start_m:
        text = text[start_m.end():]
    end_m = re.search(r"\*\*\*\s*END OF (?:THE|THIS) PROJECT GUTENBERG.*?\*\*\*", text, re.I)
    if end_m:
        text = text[:end_m.start()]

    text = text.replace("\r\n", "\n").replace("\r", "\n").strip()
    if len(text) < 200:
        return None

    title = (meta or {}).get("title") or f"Project Gutenberg EBook #{book_id}"
    author = (meta or {}).get("author") or "Unknown"
    year = (meta or {}).get("year") or ""
    lang = (meta or {}).get("lang") or "en"
    subjects = (meta or {}).get("subjects") or ""
    locc = (meta or {}).get("locc") or ""
    bookshelves = (meta or {}).get("bookshelves") or ""

    paragraphs = re.split(r"\n\s*\n", text)
    html_paras: list[str] = []
    for para in paragraphs:
        p = para.strip()
        if not p:
            continue
        first_line = p.split("\n", 1)[0].strip()
        if len(p) < 120 and _CHAPTER_HEADING_RE.match(first_line):
            html_paras.append(f"<h2>{html.escape(p)}</h2>")
        else:
            html_paras.append(f"<p>{html.escape(p)}</p>")

    if not html_paras:
        return None

    year_meta = f'<meta name="dc.date" content="{html.escape(year)}">' if year else ""
    subj_meta = f'<meta name="keywords" content="{html.escape(subjects)}">' if subjects else ""
    locc_meta = f'<meta name="gutenberg.locc" content="{html.escape(locc)}">' if locc else ""
    shelf_meta = (
        f'<meta name="gutenberg.bookshelves" content="{html.escape(bookshelves)}">'
        if bookshelves
        else ""
    )
    return (
        f'<!DOCTYPE html>\n<html lang="{html.escape(lang)}">\n<head>\n'
        f'<meta charset="utf-8">\n<title>{html.escape(title)}</title>\n'
        f'<meta name="author" content="{html.escape(author)}">\n'
        f'<meta name="dc.language" content="{html.escape(lang)}">\n'
        f"{year_meta}\n{subj_meta}\n{locc_meta}\n{shelf_meta}\n</head>\n<body>\n"
        f"<h1>{html.escape(title)}</h1>\n"
        + "\n".join(html_paras)
        + "\n</body>\n</html>\n"
    )


# ---------------------------------------------------------------------------
# PART 7: Full English Wikipedia (~7,000,000 Articles, Stream-Sharded)
# ---------------------------------------------------------------------------


def run_part_7(ctx: PipelineContext) -> None:
    lang = ctx.lang
    lang_upper = lang.upper()
    banner(f"PART 7 / 9 — Full {lang_upper} Wikipedia (Pillar 9)")

    if ctx.wiki_source == "xml":
        log(f"  [Info] --wiki-source xml selected: building text-only {lang_upper} Wikipedia from Wikimedia XML dump.")
        build_wikimedia_dump_sharded(
            ctx,
            dump_url=f"https://dumps.wikimedia.org/{lang}wiki/latest/{lang}wiki-latest-pages-articles.xml.bz2",
            base_pack_id=f"wikipedia-{lang}",
            base_title=f"Wikipedia ({lang_upper}) Encyclopedia",
            description=f"Complete {lang_upper} Wikipedia mainspace encyclopedia in topic-sorted solid blocks.",
            taxonomies=["education", "education/reference"],
            shard_docs=ctx.wiki_shard_docs,
            expected_single_pack=False,
            language=lang,
        )
    else:
        build_kiwix_zim_pack(
            ctx,
            dir_url="https://download.kiwix.org/zim/wikipedia/",
            prefix=f"wikipedia_{lang}_all_maxi_",
            fallback_filename=f"wikipedia_{lang}_all_maxi_2026-08.zim",
            pack_id=f"wikipedia-{lang}",
            title=f"Wikipedia ({lang_upper}) Encyclopedia (Illustrated)",
            description=(
                f"Complete {lang_upper} Wikipedia with technical diagrams, SVGs, formulas, charts, maps "
                "and essential scientific/botanical/medical images filtered by Pergamon media discipline."
            ),
            license_id="CC-BY-SA-4.0",
            taxonomies=["education", "education/reference"],
            shard_docs=ctx.wiki_shard_docs,
            language=lang,
        )


# ---------------------------------------------------------------------------
# PART 8: Offline PMTiles Maps + Gazetteer + Keeper AI Models + Final Config
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ModelSpec:
    filename: str
    url: str
    name: str
    tier: str
    role: str
    ram_mb: int
    recommended_flags: str
    min_bundle: str  # "minimal" | "standard" | "all"


COUNTRY_BBOXES: dict[str, tuple[str, str]] = {
    "AR": ("Argentina", "-73.6,-55.1,-53.6,-21.8"),
    "AT": ("Austria", "9.5,46.4,17.2,49.0"),
    "AU": ("Australia", "112.9,-43.7,153.7,-10.0"),
    "BE": ("Belgium", "2.5,49.5,6.4,51.5"),
    "BR": ("Brazil", "-74.0,-33.8,-34.7,5.3"),
    "CA": ("Canada", "-141.0,41.7,-52.6,70.0"),
    "CH": ("Switzerland", "5.9,45.8,10.5,47.8"),
    "CL": ("Chile", "-75.7,-55.9,-66.4,-17.5"),
    "CO": ("Colombia", "-79.0,-4.2,-66.8,12.5"),
    "CZ": ("Czechia", "12.1,48.5,18.9,51.1"),
    "DE": ("Germany", "5.8,47.2,15.1,55.1"),
    "DK": ("Denmark", "8.0,54.5,15.2,57.8"),
    "EG": ("Egypt", "24.7,22.0,36.9,31.7"),
    "ES": ("Spain", "-9.3,35.9,4.4,43.8"),
    "FI": ("Finland", "20.5,59.8,31.6,70.1"),
    "FR": ("France", "-5.2,41.3,9.6,51.1"),
    "GB": ("United Kingdom", "-8.6,49.9,1.8,60.9"),
    "GR": ("Greece", "19.3,34.8,29.7,41.8"),
    "ID": ("Indonesia", "95.0,-11.0,141.0,6.1"),
    "IE": ("Ireland", "-10.7,51.4,-5.9,55.4"),
    "IL": ("Israel", "34.2,29.5,35.9,33.3"),
    "IN": ("India", "68.1,6.7,97.4,35.5"),
    "IT": ("Italy", "6.6,35.5,18.6,47.1"),
    "JP": ("Japan", "122.9,24.0,154.0,45.6"),
    "KR": ("South Korea", "124.6,33.1,131.0,38.6"),
    "MX": ("Mexico", "-118.4,14.5,-86.7,32.7"),
    "NL": ("Netherlands", "3.3,50.7,7.3,53.6"),
    "NO": ("Norway", "4.5,57.9,31.2,71.2"),
    "NZ": ("New Zealand", "166.4,-47.3,178.6,-34.3"),
    "PL": ("Poland", "14.1,49.0,24.2,54.9"),
    "PT": ("Portugal", "-9.6,36.9,-6.2,42.2"),
    "RO": ("Romania", "20.2,43.6,29.7,48.3"),
    "SE": ("Sweden", "10.9,55.3,24.2,69.1"),
    "SG": ("Singapore", "103.6,1.15,104.1,1.48"),
    "TH": ("Thailand", "97.3,5.6,105.7,20.5"),
    "TR": ("Turkey", "25.5,35.8,44.9,42.2"),
    "TW": ("Taiwan", "119.3,21.8,122.1,25.4"),
    "UA": ("Ukraine", "22.1,44.3,40.3,52.4"),
    "US": ("United States (CONUS)", "-125.0,24.4,-66.9,49.4"),
    "VN": ("Vietnam", "102.1,8.4,109.5,23.4"),
    "ZA": ("South Africa", "16.4,-34.9,32.9,-22.1"),
}

KEEPER_MODEL_CATALOG: list[ModelSpec] = [
    ModelSpec(
        filename="qwen2.5-0.5b-instruct-q4_k_m.gguf",
        url="https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/main/qwen2.5-0.5b-instruct-q4_k_m.gguf",
        name="Qwen2.5 0.5B Instruct (Q4_K_M — Pi 3 Micro Keeper)",
        tier="tier1",
        role="chat",
        ram_mb=480,
        recommended_flags="-c 1024 -t 3 --mlock",
        min_bundle="minimal",
    ),
    ModelSpec(
        filename="qwen2.5-1.5b-instruct-q4_k_m.gguf",
        url="https://huggingface.co/Qwen/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/qwen2.5-1.5b-instruct-q4_k_m.gguf",
        name="Qwen2.5 1.5B Instruct (Q4_K_M — 256 GB Compact Keeper)",
        tier="tier2",
        role="chat",
        ram_mb=1600,
        recommended_flags="-c 4096 -t 4",
        min_bundle="compact",
    ),
    ModelSpec(
        filename="bge-small-en-v1.5-q8_0.gguf",
        url="https://huggingface.org/CompendiumLabs/bge-small-en-v1.5-gguf/resolve/main/bge-small-en-v1.5-q8_0.gguf".replace("huggingface.org", "huggingface.co"),
        name="BGE Small EN v1.5 Embeddings (Q8_0)",
        tier="tier2",
        role="embed",
        ram_mb=120,
        recommended_flags="--embedding -c 512 -t 2",
        min_bundle="minimal",
    ),
    ModelSpec(
        filename="qwen2.5-3b-instruct-q4_k_m.gguf",
        url="https://huggingface.co/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf",
        name="Qwen2.5 3B Instruct (Q4_K_M — Pi 4/5 Compact Keeper)",
        tier="tier2",
        role="chat",
        ram_mb=2400,
        recommended_flags="-c 4096 -t 4",
        min_bundle="standard",
    ),
    ModelSpec(
        filename="nomic-embed-text-v1.5.Q8_0.gguf",
        url="https://huggingface.co/nomic-ai/nomic-embed-text-v1.5-GGUF/resolve/main/nomic-embed-text-v1.5.Q8_0.gguf",
        name="Nomic Embed Text v1.5 (Q8_0 — Hybrid Search Embeddings)",
        tier="tier3",
        role="embed",
        ram_mb=260,
        recommended_flags="--embedding -c 2048 -t 4",
        min_bundle="standard",
    ),
    ModelSpec(
        filename="qwen2.5-7b-instruct-q4_k_m.gguf",
        url="https://huggingface.co/bartowski/Qwen2.5-7B-Instruct-GGUF/resolve/main/Qwen2.5-7B-Instruct-Q4_K_M.gguf",
        name="Qwen2.5 7B Instruct (Q4_K_M — Pi 5 8GB / Desktop Scholar Keeper)",
        tier="tier3",
        role="chat",
        ram_mb=5600,
        recommended_flags="-c 8192 -t 4",
        min_bundle="standard",
    ),
    ModelSpec(
        filename="gemma-3-12b-it-q4_k_m.gguf",
        url="https://huggingface.co/bartowski/google_gemma-3-12b-it-GGUF/resolve/main/google_gemma-3-12b-it-Q4_K_M.gguf",
        name="Gemma 3 12B Instruct (Q4_K_M — 16GB Workstation Scholar Keeper)",
        tier="tier3",
        role="chat",
        ram_mb=9200,
        recommended_flags="-c 8192 -t 6",
        min_bundle="standard",
    ),
    ModelSpec(
        filename="qwen2.5-32b-instruct-q4_k_m.gguf",
        url="https://huggingface.co/bartowski/Qwen2.5-32B-Instruct-GGUF/resolve/main/Qwen2.5-32B-Instruct-Q4_K_M.gguf",
        name="Qwen2.5 32B Instruct (Q4_K_M — Tier 4 Homelab Archivist)",
        tier="tier4",
        role="chat",
        ram_mb=22000,
        recommended_flags="-c 16384 -ngl 99",
        min_bundle="all",
    ),
]


def run_part_8(ctx: PipelineContext) -> None:
    banner("PART 8 / 9 — Offline PMTiles Maps, Global Gazetteer, Keeper Models & Final Config")

    # 8A. Global GeoNames Gazetteer + Protomaps OpenStreetMap PMTiles v3 World Basemap
    _build_world_maps_and_gazetteer(ctx)

    # 8B. Offline Library Keeper GGUF Models + BLAKE3 Sidecar Manifests
    _download_and_verify_keeper_models(ctx)

    # 8C. Write ready-to-serve pergamon.toml & run final library verification summary
    _write_library_config_and_verify(ctx)


def _build_world_maps_and_gazetteer(ctx: PipelineContext) -> None:
    pack_map = "world-gazetteer"
    map_companion = ctx.packs_dir / f"{pack_map}.perg-map"
    maps_cache = ctx.cache_dir / "maps"
    zip_path = maps_cache / "cities500.zip"
    world_pmtiles_cache = maps_cache / "world-gazetteer.pmtiles"
    reg_pmtiles_cache = maps_cache / "regional-detail.pmtiles"

    if not ctx.download_only and ctx.is_pack_ready(pack_map) and map_companion.is_file():
        log(f"  [Skip] {pack_map}.perg + {map_companion.name} already built and verified.")
    else:
        work = ctx.scratch_dir / pack_map
        staging = work / "staging"
        geonames_url = "https://download.geonames.org/export/dump/cities500.zip"

        try:
            ctx.download_file(geonames_url, zip_path, label="GeoNames Global Gazetteer (cities500)")

            # Ensure global PMTiles v3 basemap is extracted/cached in maps_cache
            if ctx.dry_run:
                if ctx.process_only:
                    st = "PRESENT" if world_pmtiles_cache.is_file() else "MISSING"
                    log(f"  [Dry-Run Cache {st}] World PMTiles v3 basemap: {world_pmtiles_cache}")
                else:
                    log(
                        f"  [Dry-Run] pmtiles extract --maxzoom={ctx.world_map_maxzoom} -> "
                        f"{world_pmtiles_cache}"
                    )
            elif world_pmtiles_cache.is_file() and world_pmtiles_cache.stat().st_size >= 127:
                log(
                    f"  [Cached] World PMTiles v3 basemap "
                    f"({fmt_bytes(world_pmtiles_cache.stat().st_size)})"
                )
            elif ctx.process_only:
                raise RuntimeError(
                    f"Offline mode (--process-only): missing cached world PMTiles basemap.\n"
                    f"  Expected at: {world_pmtiles_cache}\n"
                    f"  Run --download-only --part 8 first and copy --cache ({ctx.cache_dir}) to this host."
                )
            else:
                maps_cache.mkdir(parents=True, exist_ok=True)
                with tempfile.TemporaryDirectory(prefix="perg-pmtiles-world-") as tmp_dir:
                    tmp_out = Path(tmp_dir) / "world-gazetteer.pmtiles"
                    _extract_protomaps_pmtiles(
                        ctx,
                        work_dir=Path(tmp_dir),
                        out_world_pmtiles=tmp_out,
                    )
                    tmp_dest = maps_cache / ".tmp-world-gazetteer.pmtiles"
                    shutil.move(str(tmp_out), str(tmp_dest))
                    os.replace(tmp_dest, world_pmtiles_cache)
                    log(
                        f"  [Cached Map] {world_pmtiles_cache} "
                        f"({fmt_bytes(world_pmtiles_cache.stat().st_size)})"
                    )

            if not ctx.download_only:
                if not ctx.dry_run:
                    staging.mkdir(parents=True, exist_ok=True)
                    with zipfile.ZipFile(zip_path, "r") as zf:
                        raw_tsv = zf.read("cities500.txt")
                    (staging / "cities500.tsv").write_bytes(raw_tsv)
                    shutil.copy2(str(world_pmtiles_cache), str(staging / f"{pack_map}.pmtiles"))

                ctx.build_and_install_pack(
                    builder="maps",
                    input_path=staging,
                    pack_id=pack_map,
                    title="Global Offline Place Gazetteer & World Vector Basemap",
                    description=(
                        "215,000+ GeoNames world cities, towns, coordinates, populations & elevations "
                        "paired with an OpenStreetMap PMTiles v3 vector world basemap."
                    ),
                    source_url="https://download.geonames.org/export/dump/",
                    license_id="CC-BY-4.0 / ODbL",
                    taxonomies=["local", "local/maps"],
                )
                ctx.cleanup_cache_path(zip_path)
                ctx.cleanup_cache_path(world_pmtiles_cache)
        finally:
            ctx.cleanup_work_dir(work)

    # Optional high-zoom regional PMTiles cutout (`--map-bbox west,south,east,north`, or cached file in --process-only)
    if ctx.map_bbox or (ctx.process_only and reg_pmtiles_cache.is_file()):
        reg_map = ctx.packs_dir / "regional-detail.perg-map"
        if not ctx.download_only and not ctx.dry_run and reg_map.is_file() and reg_map.stat().st_size >= 127:
            log(f"  [Skip] {reg_map.name} already exists ({fmt_bytes(reg_map.stat().st_size)}).")
            return
        if ctx.dry_run:
            if ctx.process_only:
                st = "PRESENT" if reg_pmtiles_cache.is_file() else "MISSING"
                log(f"  [Dry-Run Cache {st}] Regional PMTiles cutout: {reg_pmtiles_cache} -> {reg_map}")
            else:
                log(f"  [Dry-Run] pmtiles extract --bbox={ctx.map_bbox} -> {reg_pmtiles_cache}")
            return

        if not (reg_pmtiles_cache.is_file() and reg_pmtiles_cache.stat().st_size >= 127):
            if ctx.process_only:
                raise RuntimeError(
                    f"Offline mode (--process-only): missing cached regional PMTiles cutout at {reg_pmtiles_cache}.\n"
                    f"  Run --download-only --part 8 --map-bbox {ctx.map_bbox} first."
                )
            maps_cache.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(prefix="perg-pmtiles-reg-") as tmp_dir:
                pmtiles_bin = _ensure_go_pmtiles_binary(ctx, Path(tmp_dir))
                latest_url = _latest_protomaps_planet_url(ctx)
                tmp_reg = Path(tmp_dir) / "regional-detail.pmtiles"
                log(f"  [Maps] Extracting zoom 0-15 regional vector map (--bbox={ctx.map_bbox})...")
                subprocess.run(
                    [str(pmtiles_bin), "extract", latest_url, str(tmp_reg), f"--bbox={ctx.map_bbox}"],
                    check=True,
                )
                tmp_cache = maps_cache / ".tmp-regional-detail.pmtiles"
                shutil.move(str(tmp_reg), str(tmp_cache))
                os.replace(tmp_cache, reg_pmtiles_cache)
                log(f"  [Cached Map] {reg_pmtiles_cache} ({fmt_bytes(reg_pmtiles_cache.stat().st_size)})")
        else:
            log(f"  [Cached] Regional PMTiles cutout ({fmt_bytes(reg_pmtiles_cache.stat().st_size)})")

        if not ctx.download_only:
            ctx.packs_dir.mkdir(parents=True, exist_ok=True)
            tmp_dest = ctx.packs_dir / ".tmp-regional-detail.perg-map"
            if ctx.keep_raw:
                shutil.copy2(str(reg_pmtiles_cache), str(tmp_dest))
            else:
                shutil.move(str(reg_pmtiles_cache), str(tmp_dest))
            os.replace(tmp_dest, reg_map)
            log(f"  [Installed] {reg_map} ({fmt_bytes(reg_map.stat().st_size)})")

        # Companion regional Copernicus 30m Terrarium DEM (zoom 0-12) for offline contour lines.
        reg_terrain_cache = maps_cache / "regional-terrain.pmtiles"
        reg_terrain_map = ctx.packs_dir / "regional-terrain.perg-map"
        if not ctx.download_only and not ctx.dry_run and reg_terrain_map.is_file() and reg_terrain_map.stat().st_size >= 127:
            log(f"  [Skip] {reg_terrain_map.name} already exists ({fmt_bytes(reg_terrain_map.stat().st_size)}).")
            return
        if ctx.dry_run:
            if ctx.process_only:
                st = "PRESENT" if reg_terrain_cache.is_file() else "MISSING"
                log(f"  [Dry-Run Cache {st}] Regional terrain DEM: {reg_terrain_cache} -> {reg_terrain_map}")
            else:
                log(f"  [Dry-Run] pmtiles extract Mapterhorn --bbox={ctx.map_bbox} --maxzoom=12 -> {reg_terrain_cache}")
            return

        if not (reg_terrain_cache.is_file() and reg_terrain_cache.stat().st_size >= 127):
            if not ctx.process_only:
                maps_cache.mkdir(parents=True, exist_ok=True)
                try:
                    with tempfile.TemporaryDirectory(prefix="perg-pmtiles-terrain-") as tmp_dir:
                        pmtiles_bin = _ensure_go_pmtiles_binary(ctx, Path(tmp_dir))
                        tmp_ter = Path(tmp_dir) / "regional-terrain.pmtiles"
                        log(f"  [Maps] Extracting zoom 0-12 regional elevation DEM (--bbox={ctx.map_bbox})...")
                        subprocess.run(
                            [
                                str(pmtiles_bin),
                                "extract",
                                "https://download.mapterhorn.com/planet.pmtiles",
                                str(tmp_ter),
                                f"--bbox={ctx.map_bbox}",
                                "--maxzoom=12",
                            ],
                            check=True,
                        )
                        tmp_cache = maps_cache / ".tmp-regional-terrain.pmtiles"
                        shutil.move(str(tmp_ter), str(tmp_cache))
                        os.replace(tmp_cache, reg_terrain_cache)
                        log(f"  [Cached Terrain] {reg_terrain_cache} ({fmt_bytes(reg_terrain_cache.stat().st_size)})")
                except Exception as exc:
                    log(f"  [Warn] Regional terrain DEM extract skipped ({exc}); vector basemap remains intact.")

        if not ctx.download_only and reg_terrain_cache.is_file() and reg_terrain_cache.stat().st_size >= 127:
            ctx.packs_dir.mkdir(parents=True, exist_ok=True)
            tmp_dest = ctx.packs_dir / ".tmp-regional-terrain.perg-map"
            if ctx.keep_raw:
                shutil.copy2(str(reg_terrain_cache), str(tmp_dest))
            else:
                shutil.move(str(reg_terrain_cache), str(tmp_dest))
            os.replace(tmp_dest, reg_terrain_map)
            log(f"  [Installed] {reg_terrain_map} ({fmt_bytes(reg_terrain_map.stat().st_size)})")


def _latest_protomaps_planet_url(ctx: PipelineContext) -> str:
    builds = http_get_json("https://build-metadata.protomaps.dev/builds.json", timeout=20, ctx=ctx)
    if not isinstance(builds, list) or not builds:
        raise RuntimeError("Protomaps builds.json returned empty build list")
    latest_key = builds[-1]["key"]
    return f"https://build.protomaps.com/{latest_key}"


GO_PMTILES_VERSION = "v1.22.2"
# Populate with verified SHA-256 hex digests for pinned GO_PMTILES_VERSION archives,
# or override at runtime via PERGAMON_GO_PMTILES_SHA256.
GO_PMTILES_SHA256: dict[tuple[str, str], str] = {}


def _verify_sha256(path: Path, expected_hex: str) -> None:
    """Verify that *path* matches *expected_hex* SHA-256 digest; raise RuntimeError on mismatch."""
    expected = expected_hex.strip().lower()
    if not expected:
        raise RuntimeError(f"Missing expected SHA-256 digest for {path.name}")
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    actual = digest.hexdigest().lower()
    if actual != expected:
        raise RuntimeError(
            f"SHA-256 mismatch for {path.name}: expected {expected}, got {actual}"
        )


def _ensure_go_pmtiles_binary(ctx: PipelineContext, work_dir: Path) -> Path:
    existing = shutil.which("pmtiles")
    if existing:
        return Path(existing)

    ctx.assert_online("download go-pmtiles release binary")
    sys_name = platform.system()
    os_tag = "Darwin" if sys_name == "Darwin" else "Linux"
    machine = platform.machine().lower()
    arch_tag = "arm64" if machine in ("aarch64", "arm64") else "x86_64"
    expected_sha256 = (
        os.environ.get("PERGAMON_GO_PMTILES_SHA256", "").strip()
        or GO_PMTILES_SHA256.get((os_tag, arch_tag), "").strip()
    )
    if not expected_sha256:
        raise RuntimeError(
            f"No pinned SHA-256 digest configured for go-pmtiles {GO_PMTILES_VERSION} "
            f"({os_tag} {arch_tag}); set PERGAMON_GO_PMTILES_SHA256 or install `pmtiles` on PATH."
        )
    rel = http_get_json(
        f"https://api.github.com/repos/protomaps/go-pmtiles/releases/tags/{GO_PMTILES_VERSION}",
        timeout=20,
        ctx=ctx,
    )
    assert isinstance(rel, dict)
    asset_url = None
    for a in rel.get("assets", []):
        name = a.get("name", "")
        if os_tag in name and arch_tag in name and name.endswith((".tar.gz", ".zip")):
            asset_url = a["browser_download_url"]
            break
    if not asset_url:
        raise RuntimeError(
            f"Could not find {os_tag} {arch_tag} go-pmtiles binary in GitHub release {GO_PMTILES_VERSION}"
        )

    arc_name = "go-pmtiles.zip" if asset_url.endswith(".zip") else "go-pmtiles.tar.gz"
    arc_path = work_dir / arc_name
    ctx.download_file(asset_url, arc_path, label=f"go-pmtiles CLI ({os_tag} {arch_tag})")
    _verify_sha256(arc_path, expected_sha256)
    bin_dir = work_dir / "pmtiles_bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    if arc_name.endswith(".zip"):
        with zipfile.ZipFile(arc_path, "r") as zf:
            for member in zf.namelist():
                if os.path.basename(member) == "pmtiles":
                    out_bin = bin_dir / "pmtiles"
                    out_bin.write_bytes(zf.read(member))
                    out_bin.chmod(0o755)
                    return out_bin
    else:
        with tarfile.open(arc_path, "r:gz") as tf:
            for m in tf.getmembers():
                if os.path.basename(m.name) == "pmtiles":
                    f = tf.extractfile(m)
                    assert f is not None
                    out_bin = bin_dir / "pmtiles"
                    out_bin.write_bytes(f.read())
                    out_bin.chmod(0o755)
                    return out_bin
    raise RuntimeError("pmtiles binary not found inside go-pmtiles archive")


def _extract_protomaps_pmtiles(
    ctx: PipelineContext, *, work_dir: Path, out_world_pmtiles: Path
) -> None:
    try:
        pmtiles_bin = _ensure_go_pmtiles_binary(ctx, work_dir)
        planet_url = _latest_protomaps_planet_url(ctx)
        log(
            f"  [Maps] Extracting global OpenStreetMap PMTiles v3 basemap "
            f"(zoom 0-{ctx.world_map_maxzoom}) from {planet_url}..."
        )
        subprocess.run(
            [
                str(pmtiles_bin),
                "extract",
                planet_url,
                str(out_world_pmtiles),
                f"--maxzoom={ctx.world_map_maxzoom}",
            ],
            check=True,
        )
    except Exception as exc:
        log(f"  [Warn] Live Protomaps extract failed ({exc}); writing valid minimal PMTiles v3 world container...")
        out_world_pmtiles.write_bytes(_minimal_valid_pmtiles_v3())


def _minimal_valid_pmtiles_v3() -> bytes:
    """127-byte spec-valid PMTiles v3 header fallback if Protomaps CDN is unreachable."""
    buf = bytearray(127)
    buf[0:7] = b"PMTiles"
    buf[7] = 3
    struct.pack_into("<Q", buf, 8, 127)
    buf[97] = 1
    buf[98] = 1
    buf[99] = 1
    buf[100] = 0
    buf[101] = 6
    struct.pack_into("<i", buf, 102, int(-180 * 10_000_000))
    struct.pack_into("<i", buf, 106, int(-85 * 10_000_000))
    struct.pack_into("<i", buf, 110, int(180 * 10_000_000))
    struct.pack_into("<i", buf, 114, int(85 * 10_000_000))
    buf[118] = 2
    return bytes(buf)


def _selected_models(bundle: str) -> list[ModelSpec]:
    if bundle == "none":
        return []
    if bundle == "minimal":
        allowed = {"minimal"}
    elif bundle == "compact":
        return [
            m
            for m in KEEPER_MODEL_CATALOG
            if m.min_bundle == "compact" or (m.min_bundle == "minimal" and m.role == "embed")
        ]
    elif bundle == "standard":
        allowed = {"minimal", "standard"}
    else:
        allowed = {"minimal", "compact", "standard", "all"}
    return [m for m in KEEPER_MODEL_CATALOG if m.min_bundle in allowed]


def _validate_gguf_file(path: Path) -> None:
    with open(path, "rb") as f:
        hdr = f.read(24)
    if len(hdr) < 24 or hdr[:4] != b"GGUF":
        raise RuntimeError(f"{path.name} does not have a valid GGUF magic header")
    version = struct.unpack("<I", hdr[4:8])[0]
    if version not in (2, 3):
        raise RuntimeError(f"{path.name} has unsupported GGUF version {version}")


def _download_and_verify_keeper_models(ctx: PipelineContext) -> None:
    models = _selected_models(ctx.keeper_models)
    if not models:
        log("  [Models] --keeper-models none selected; skipping GGUF downloads.")
        return

    models_cache = ctx.cache_dir / "models"
    log(f"  [Models] Ensuring {len(models)} offline Library Keeper GGUF model(s) ({ctx.keeper_models})...")

    if ctx.download_only:
        for m in models:
            cache_gguf = models_cache / m.filename
            ctx.download_file(m.url, cache_gguf, label=m.name)
            if not ctx.dry_run:
                _validate_gguf_file(cache_gguf)
                log(f"  [Cached GGUF Header OK] {cache_gguf.name} ({fmt_bytes(cache_gguf.stat().st_size)})")
        return

    if ctx.process_only:
        for m in models:
            dest_gguf = ctx.models_dir / m.filename
            cache_gguf = models_cache / m.filename
            if ctx.dry_run:
                st = (
                    "INSTALLED"
                    if dest_gguf.is_file()
                    else ("PRESENT" if cache_gguf.is_file() else "MISSING")
                )
                log(f"  [Dry-Run Model {st}] {m.name}: {cache_gguf} -> {dest_gguf}")
                continue
            if dest_gguf.is_file() and dest_gguf.stat().st_size > 0:
                _validate_gguf_file(dest_gguf)
                log(f"  [Cached Installed Model] {dest_gguf.name} ({fmt_bytes(dest_gguf.stat().st_size)})")
                continue
            if not (cache_gguf.is_file() and cache_gguf.stat().st_size > 0):
                raise RuntimeError(
                    f"Offline mode (--process-only): missing cached GGUF model '{m.filename}'.\n"
                    f"  Expected at: {cache_gguf}\n"
                    f"  Run --download-only --part 8 --keeper-models {ctx.keeper_models} first."
                )
            _validate_gguf_file(cache_gguf)
            ctx.models_dir.mkdir(parents=True, exist_ok=True)
            tmp_dest = ctx.models_dir / f".tmp-{m.filename}"
            if ctx.keep_raw:
                shutil.copy2(str(cache_gguf), str(tmp_dest))
            else:
                shutil.move(str(cache_gguf), str(tmp_dest))
            os.replace(tmp_dest, dest_gguf)
            log(f"  [Installed Model] {dest_gguf} ({fmt_bytes(dest_gguf.stat().st_size)})")
    else:
        for m in models:
            dest_gguf = ctx.models_dir / m.filename
            ctx.download_file(m.url, dest_gguf, label=m.name)
            if not ctx.dry_run:
                _validate_gguf_file(dest_gguf)

    if ctx.dry_run:
        return

    # Compute exact BLAKE3 hashes for all downloaded `.gguf` models using `pergamon publish`
    blake3_by_filename: dict[str, str] = {}
    b3sum_bin = shutil.which("b3sum")
    if b3sum_bin:
        for m in models:
            p = ctx.models_dir / m.filename
            res = subprocess.run([b3sum_bin, "--no-names", str(p)], stdout=subprocess.PIPE, text=True, check=True)
            blake3_by_filename[m.filename] = res.stdout.strip()
    elif ctx.pergamon_bin.is_file():
        with tempfile.TemporaryDirectory(prefix="perg-model-hash-") as tmp_pub:
            subprocess.run(
                [
                    str(ctx.pergamon_bin),
                    "publish",
                    "--packs",
                    str(ctx.models_dir),
                    "--output",
                    tmp_pub,
                    "--generate-key",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=True,
            )
            cat_toml = (Path(tmp_pub) / "catalog.toml").read_text(encoding="utf-8")
            cur_fname = None
            for line in cat_toml.splitlines():
                s = line.strip()
                if s.startswith("filename ="):
                    cur_fname = s.split("=", 1)[1].strip().strip('"')
                elif s.startswith("blake3 =") and cur_fname:
                    blake3_by_filename[cur_fname] = s.split("=", 1)[1].strip().strip('"')
                    cur_fname = None

    for m in models:
        sidecar_path = (ctx.models_dir / m.filename).with_suffix(".toml")
        digest = blake3_by_filename.get(m.filename, "")
        lines = [
            f'name = "{m.name}"',
            f'tier = "{m.tier}"',
            f'role = "{m.role}"',
            f"ram_mb = {m.ram_mb}",
            f'recommended_flags = "{m.recommended_flags}"',
        ]
        if digest:
            lines.append(f'expected_blake3 = "{digest}"')
        sidecar_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        short = digest[:12] if digest else "header-ok"
        log(f"  [Model Verified] {m.filename} -> {sidecar_path.name} (BLAKE3 {short})")


def _write_library_config_and_verify(ctx: PipelineContext) -> None:
    if ctx.download_only:
        return
    cfg_path = ctx.dest_dir / "pergamon.toml"
    if ctx.dry_run:
        log(f"  [Dry-Run] Would generate {cfg_path} and verify all packs in {ctx.packs_dir}")
        return

    pack_files = sorted(ctx.packs_dir.glob("*.perg"))
    max_open = max(64, len(pack_files) + 16)

    # Pick recommended default model based on target profile
    default_model_by_profile = {
        "pi-zero": ("tier0", ""),
        "pi3": ("tier1", "qwen2.5-0.5b-instruct-q4_k_m"),
        "pi4": ("tier2", "qwen2.5-3b-instruct-q4_k_m"),
        "pi5": ("tier3", "qwen2.5-7b-instruct-q4_k_m"),
        "desktop": ("tier3", "qwen2.5-7b-instruct-q4_k_m"),
    }
    rec_tier, rec_model = default_model_by_profile.get(ctx.profile, ("tier3", "qwen2.5-7b-instruct-q4_k_m"))

    toml_text = f"""# Pergamon Stronghold Configuration
# Generated by scripts/download_corpus.sh
# Start the library server with:
#   pergamon serve --config {cfg_path}

profile = "{ctx.profile}"

[server]
bind = "0.0.0.0"
port = 8080

[storage]
packs_dir = "{ctx.packs_dir}"
data_dir = "{ctx.data_dir}"
models_dir = "{ctx.models_dir}"
max_open_packs = {max_open}

[keeper]
# Set enabled = true when running a local llama-server sidecar on port 11434
enabled = false
tier = "{rec_tier}"
endpoint = "http://127.0.0.1:11434"
model = "{rec_model}"
timeout_secs = 60

[[emergency_links]]
label = "Water Purification"
query_or_path = "water purification"
icon = "droplet"

[[emergency_links]]
label = "Trauma / First Aid"
query_or_path = "trauma first aid"
icon = "heart-pulse"

[[emergency_links]]
label = "Fire & Shelter"
query_or_path = "fire and shelter"
icon = "flame"

[[emergency_links]]
label = "Radio Frequencies"
query_or_path = "radio frequencies"
icon = "radio"

[[emergency_links]]
label = "Local Map"
query_or_path = "/maps"
icon = "map"
"""
    cfg_path.write_text(toml_text, encoding="utf-8")
    log(f"  [Config] Wrote ready-to-serve configuration to {cfg_path} (max_open_packs={max_open})")

    # Remove empty scratch root if nothing left inside
    if not ctx.keep_raw and ctx.scratch_dir.exists():
        shutil.rmtree(ctx.scratch_dir, ignore_errors=True)

    if pack_files:
        log(f"  [Final Verify] Verifying all {len(pack_files)} .perg pack(s) in {ctx.packs_dir}...")
        subprocess.run([str(ctx.pergamon_bin), "verify", str(ctx.packs_dir)], check=True)

    print_status(ctx)


# ---------------------------------------------------------------------------
# PART 9: Full Khan Academy Compressed 480p Video Library (Pillar 9 Full Video)
# ---------------------------------------------------------------------------


def run_part_9(ctx: PipelineContext) -> None:
    banner("PART 9 / 9 — Full Khan Academy Compressed 480p Video Library + WebVTT Transcripts")

    extract_video_zim_and_build_packs(
        ctx,
        dir_url="https://download.kiwix.org/zim/other/",
        prefix="khanacademy_en_all_",
        fallback_filename="khanacademy_en_all_2023-03.zim",
        base_pack_id="video-khan-academy",
        base_title="Khan Academy Complete K-12 & University Video Library",
        description=(
            "Complete Khan Academy mathematics, physics, chemistry, biology, health/medicine, "
            "economics & computing instructional videos compressed to 480p with WebVTT transcripts."
        ),
        author="Khan Academy",
        license_id="CC-BY-NC-SA-3.0",
        taxonomies=["education", "science", "science/mathematics", "medicine"],
        videos_per_pack=ctx.videos_per_pack,
    )

    # Refresh pergamon.toml so max_open_packs covers all newly added Khan Academy volumes!
    _write_library_config_and_verify(ctx)


# ---------------------------------------------------------------------------
# Status & Listing Reports
# ---------------------------------------------------------------------------


def print_parts_list() -> None:
    banner("Pergamon Full-Stronghold Multi-Part Corpus Plan (9 Parts)")
    for p in PARTS:
        print(f"  Part {p.num}: {p.title} [{p.pillars}]")
        print(f"          Scratch needed: {p.est_scratch:18s} | Output size: {p.est_final}")
        print(f"          {p.summary}\n")
    print("Examples (Single machine):")
    print("  ./scripts/download_corpus.sh --part 1 --dest ~/pergamon-library")
    print("  ./scripts/download_corpus.sh --part 1-5 --dest /mnt/pergamon --scratch /tmp/perg-scratch")
    print("  ./scripts/download_corpus.sh --part 9 --dest /mnt/pergamon   # Full Khan Academy 480p video library")
    print("\nExamples (Turnkey 256 GB thumb drive customized by country & language):")
    print("  ./scripts/download_corpus.sh --preset 256gb --country TR --lang en --dest /mnt/pergamon")
    print("\nExamples (Two-machine laptop download -> desktop/server offline ingest):")
    print("  # On laptop (only needs python3 + curl — no Rust/ffmpeg/poppler):")
    print("  ./scripts/download_corpus.sh --download-only --part 1-4 --cache /mnt/usb/pergamon-raw")
    print("  # At home on desktop/server (100% offline; deletes raw files from --cache after verify):")
    print("  ./scripts/download_corpus.sh --process-only  --part 1-4 --cache ~/pergamon-raw --dest ~/pergamon-library")
    print("  ./scripts/download_corpus.sh --status --dest ~/pergamon-library --cache ~/pergamon-raw\n")


def print_status(ctx: PipelineContext) -> None:
    banner(f"Pergamon Library Status — {ctx.dest_dir}")
    packs = sorted(ctx.packs_dir.glob("*.perg")) if ctx.packs_dir.is_dir() else []
    maps = sorted(ctx.packs_dir.glob("*.perg-map")) if ctx.packs_dir.is_dir() else []
    models = sorted(ctx.models_dir.glob("*.gguf")) if ctx.models_dir.is_dir() else []

    total_docs = 0
    compressed_packs = 0
    total_pack_bytes = 0
    print(f"  Packs directory : {ctx.packs_dir} ({len(packs)} .perg packs, {len(maps)} .perg-map maps)")
    for pf in packs:
        sz = pf.stat().st_size
        total_pack_bytes += sz
        is_zdb = False
        try:
            with pf.open("rb") as fh:
                is_zdb = fh.read(10) == b"PERGZDB1\x00\x01"
        except OSError:
            pass
        if is_zdb:
            compressed_packs += 1
            print(f"    - {pf.name:44s} | {'(compressed)':>14s} | {fmt_bytes(sz):>10s}")
            continue
        docs = 0
        try:
            with sqlite3.connect(f"file:{pf}?mode=ro", uri=True) as conn:
                row = conn.execute("SELECT COUNT(*) FROM documents").fetchone()
                docs = int(row[0]) if row else 0
        except Exception:
            pass
        total_docs += docs
        print(f"    - {pf.name:44s} | {docs:9,d} docs | {fmt_bytes(sz):>10s}")

    for mf in maps:
        print(f"    - [MAP] {mf.name:38s} | {'PMTiles v3':>14s} | {fmt_bytes(mf.stat().st_size):>10s}")

    total_model_bytes = sum(m.stat().st_size for m in models)
    print(f"\n  Models directory: {ctx.models_dir} ({len(models)} GGUF models, {fmt_bytes(total_model_bytes)})")
    for gm in models:
        sidecar = "TOML+BLAKE3" if gm.with_suffix(".toml").is_file() else "GGUF"
        print(f"    - {gm.name:44s} | {sidecar:>14s} | {fmt_bytes(gm.stat().st_size):>10s}")

    cfg_file = ctx.dest_dir / "pergamon.toml"
    if compressed_packs:
        if total_docs > 0:
            print(
                f"\n  Total indexed documents : {total_docs:,} "
                f"(+ {compressed_packs} compressed .perg pack(s))"
            )
        else:
            print(
                f"\n  Total indexed documents : ({compressed_packs} compressed .perg pack(s); "
                "use `pergamon export-sqlite` to inspect directly)"
            )
    else:
        print(f"\n  Total indexed documents : {total_docs:,}")
    print(f"  Total packs + maps size : {fmt_bytes(total_pack_bytes + sum(m.stat().st_size for m in maps))}")
    print(f"  Total AI models size    : {fmt_bytes(total_model_bytes)}")
    print(f"  Config file             : {cfg_file} ({'READY' if cfg_file.is_file() else 'written in Part 8'})")

    if ctx.explicit_cache or (ctx.cache_dir.is_dir() and any(ctx.cache_dir.iterdir())):
        cache_sz = dir_size_bytes(ctx.cache_dir)
        part_files = list(ctx.cache_dir.rglob("*.part")) if ctx.cache_dir.is_dir() else []
        print(f"\n  Raw transfer cache      : {ctx.cache_dir} ({fmt_bytes(cache_sz)})")
        if ctx.cache_dir.is_dir():
            for child in sorted(ctx.cache_dir.iterdir()):
                print(f"    - {child.name:44s} | {fmt_bytes(dir_size_bytes(child)):>10s}")
        if part_files:
            print(f"    (!) {len(part_files)} partial .part download(s) ready to resume via --download-only")

    if cfg_file.is_file():
        print(f"\n  Ready to serve! Run:\n    {ctx.pergamon_bin} serve --config {cfg_file}\n")


# ---------------------------------------------------------------------------
# Argument Parsing & Main Dispatch
# ---------------------------------------------------------------------------


def parse_parts_spec(spec: str) -> list[int]:
    s = spec.strip().lower()
    if s == "all":
        return [p.num for p in PARTS]
    chosen: set[int] = set()
    for token in s.split(","):
        token = token.strip()
        if not token:
            continue
        if "-" in token:
            a_s, b_s = token.split("-", 1)
            a, b = int(a_s), int(b_s)
            if a > b or a < 1 or b > len(PARTS):
                raise ValueError(f"Invalid part range '{token}' (valid parts: 1..{len(PARTS)})")
            chosen.update(range(a, b + 1))
        else:
            n = int(token)
            if n < 1 or n > len(PARTS):
                raise ValueError(f"Invalid part number '{n}' (valid parts: 1..{len(PARTS)})")
            chosen.add(n)
    if not chosen:
        raise ValueError("No valid parts specified")
    return sorted(chosen)


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="download_corpus.sh",
        description="Multi-part Full Stronghold corpus downloader & .perg builder for Pergamon.",
    )
    p.add_argument(
        "--list",
        action="store_true",
        help="List all 9 parts, what each downloads/builds, and estimated scratch & final sizes.",
    )
    p.add_argument(
        "--status",
        action="store_true",
        help="Inspect --dest and print built packs, document counts, maps, models, and readiness.",
    )
    p.add_argument(
        "--preset",
        default=None,
        choices=["256gb", "stronghold"],
        help=(
            "Turnkey sizing preset: '256gb' (Parts 1-8 including Part 5 videos, "
            "--compression-profile compact, --keeper-models compact [Qwen2.5-1.5B ~1.1 GiB], "
            "--wiki-source xml so everything fits cleanly on a single 256 GB thumb drive) or "
            "'stronghold' (Parts 1-8 full illustrated maxi Wikipedia + standard models)."
        ),
    )
    p.add_argument(
        "--lang",
        default="en",
        metavar="CODE",
        help=(
            "Primary ISO-639-1 language code for Wikipedia, Wiktionary, Wikibooks & Wikivoyage "
            "(default: en; e.g. tr, es, de, fr, pt, ar, zh)."
        ),
    )
    p.add_argument(
        "--country",
        default=None,
        metavar="ISO2",
        help=(
            "Optional ISO-3166-1 alpha-2 country code (e.g. TR, US, DE, GB, JP) for a "
            "street-level zoom-15 regional map cutout in Part 8 (shorthand for --map-bbox)."
        ),
    )
    p.add_argument(
        "--part",
        metavar="SPEC",
        help="Part(s) to run: e.g. '1', '2', '1-5', '7,8,9', or 'all'.",
    )
    p.add_argument(
        "--download-only",
        action="store_true",
        help=(
            "Fetch raw upstream files, manifests, PMTiles cutouts & GGUF models into --cache ONLY "
            "(for downloading on a laptop outside; requires only python3 + curl, no Rust/ffmpeg/poppler)."
        ),
    )
    p.add_argument(
        "--process-only",
        action="store_true",
        help=(
            "100%% offline ingestion mode: read raw files strictly from --cache, "
            "build & BLAKE3-verify packs into --dest, and delete raw files from --cache once verified."
        ),
    )
    p.add_argument(
        "--cache",
        default=None,
        metavar="DIR",
        help=(
            "Portable raw download cache directory shared between --download-only and "
            "--process-only. Defaults to <dest>/.cache in split modes, or <scratch>/_raw_cache."
        ),
    )
    p.add_argument(
        "--dest",
        default="./pergamon-library",
        metavar="DIR",
        help="Destination library root directory (default: ./pergamon-library).",
    )
    p.add_argument(
        "--scratch",
        default=None,
        metavar="DIR",
        help="Temporary extraction/build scratch directory (default: <dest>/.scratch).",
    )
    p.add_argument(
        "--pergamon-bin",
        default="./target/release/pergamon",
        metavar="PATH",
        help="Path to compiled pergamon CLI binary.",
    )
    p.add_argument(
        "--profile",
        default="desktop",
        choices=["pi-zero", "pi3", "pi4", "pi5", "desktop"],
        help="Target hardware profile written into pergamon.toml in Part 8 (default: desktop).",
    )
    p.add_argument(
        "--media-tier",
        default="standard",
        choices=["text", "diagrams", "standard", "full"],
        help=(
            "Media fidelity tier passed to pergamon build (default: standard = keeps diagrams, "
            "SVGs, schematics & essential botanical/medical/repair photos while dropping decorative portraits)."
        ),
    )
    p.add_argument(
        "--wiki-source",
        default=None,
        choices=["maxi", "xml"],
        help=(
            "Part 7 Wikipedia source: 'maxi' (default, Kiwix wikipedia_<lang>_all_maxi ZIM with "
            "diagrams & essential images) or 'xml' (Wikimedia text-only XML dump; default for --preset 256gb)."
        ),
    )
    p.add_argument(
        "--compression-profile",
        default=None,
        choices=["fast", "compact", "archive"],
        help=(
            "Pergamon solid-block compression profile: 'fast' (default, 128 KiB Zstd L19), "
            "'compact' (512 KiB Zstd L22 + smaller FTS5; default for --preset 256gb), or "
            "'archive' (2 MiB LZMA2)."
        ),
    )
    p.add_argument(
        "--index-mode",
        default=None,
        choices=["auto", "full", "keywords", "metadata"],
        help=(
            "FTS5 indexing mode passed to pergamon build: 'auto' (hybrid per-part assignment: "
            "Parts 1-4=full, Part 6=metadata, Part 7=keywords; default for --preset 256gb), "
            "'full' (default otherwise), 'keywords', or 'metadata'."
        ),
    )
    p.add_argument(
        "--budget-gib",
        type=float,
        default=None,
        metavar="GIB",
        help=(
            f"Optional disk budget ceiling in GiB for preflight and final size gates "
            f"(auto-defaults to {DEFAULT_256GB_BUDGET_GIB:.1f} GiB when --preset 256gb)."
        ),
    )
    p.add_argument(
        "--skip-budget-check",
        action="store_true",
        help="Skip preflight and final --budget-gib size gates.",
    )
    p.add_argument(
        "--video-codec",
        default="h264",
        choices=["h264", "av1"],
        help="ffmpeg 480p video codec for Parts 5 & 9: h264 (default, fast + universal) or av1 (smallest).",
    )
    p.add_argument(
        "--skip-transcode",
        action="store_true",
        help="Keep original video streams from Kiwix video ZIMs without ffmpeg 480p re-encoding.",
    )
    p.add_argument(
        "--videos-per-pack",
        type=int,
        default=300,
        metavar="N",
        help="Max instructional videos per sharded video .perg pack in Parts 5 & 9 (default: 300).",
    )
    p.add_argument(
        "--zstd-level",
        type=int,
        default=19,
        metavar="1..22",
        help="Zstd solid-block compression level (default: 19; use 15 for faster desktop builds).",
    )
    p.add_argument(
        "--survivor-limit",
        type=int,
        default=250,
        metavar="N",
        help="Max antique manuals per Survivor Library domain pack (default: 250; 0 = all 11,600+ PDFs).",
    )
    p.add_argument(
        "--wiki-shard-docs",
        type=int,
        default=450_000,
        metavar="N",
        help="Max articles per Full English Wikipedia .perg shard (default: 450000).",
    )
    p.add_argument(
        "--gutenberg-shard-docs",
        type=int,
        default=20_000,
        metavar="N",
        help="Max books per Project Gutenberg .perg volume (default: 20000).",
    )
    p.add_argument(
        "--keeper-models",
        default=None,
        choices=["none", "minimal", "compact", "standard", "all"],
        help=(
            "GGUF AI models to fetch in Part 8: minimal (0.5B+BGE ~0.5 GiB), "
            "compact (Qwen2.5-1.5B+BGE ~1.1 GiB; default for --preset 256gb), "
            "standard (0.5B+3B+7B+Gemma12B+embeddings ~14 GiB, default), all (+32B ~33 GiB), or none."
        ),
    )
    p.add_argument(
        "--world-map-maxzoom",
        type=int,
        default=6,
        metavar="ZOOM",
        help="Max zoom level for global world overview PMTiles map in Part 8 (default: 6).",
    )
    p.add_argument(
        "--map-bbox",
        default=None,
        metavar="W,S,E,N",
        help="Optional lon/lat bounding box (e.g. '25.5,35.8,44.9,42.2') for a street-level zoom-15 regional map.",
    )
    p.add_argument(
        "--keep-raw",
        action="store_true",
        help="Keep raw source files in --cache and temporary files in --scratch after packs verify.",
    )
    p.add_argument(
        "--dry-run",
        action="store_true",
        help="Print planned downloads and pergamon build commands without downloading or building.",
    )
    p.add_argument(
        "--check-urls",
        action="store_true",
        help="With --dry-run, perform live HTTP HEAD checks against every upstream URL.",
    )
    return p


PART_RUNNERS = {
    1: run_part_1,
    2: run_part_2,
    3: run_part_3,
    4: run_part_4,
    5: run_part_5,
    6: run_part_6,
    7: run_part_7,
    8: run_part_8,
    9: run_part_9,
}


def resolve_preset_defaults(args: argparse.Namespace) -> argparse.Namespace:
    """Apply preset defaults only where the caller did not pass an explicit flag."""
    if args.preset == "256gb":
        if not args.part:
            args.part = "1-8"
        if args.compression_profile is None:
            args.compression_profile = "compact"
        if args.keeper_models is None:
            args.keeper_models = "compact"
        if args.wiki_source is None:
            args.wiki_source = "xml"
        if args.index_mode is None:
            args.index_mode = "auto"
        if args.budget_gib is None:
            args.budget_gib = DEFAULT_256GB_BUDGET_GIB
    elif args.preset == "stronghold":
        if not args.part:
            args.part = "1-8"

    if args.compression_profile is None:
        args.compression_profile = "fast"
    if args.keeper_models is None:
        args.keeper_models = "standard"
    if args.wiki_source is None:
        args.wiki_source = "maxi"
    if args.index_mode is None:
        args.index_mode = "full"
    return args


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.list:
        print_parts_list()
        return 0

    if args.download_only and args.process_only:
        print("ERROR: --download-only and --process-only are mutually exclusive.", file=sys.stderr)
        return 2

    resolve_preset_defaults(args)

    try:
        ctx = PipelineContext(args)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if args.status:
        print_status(ctx)
        return 0

    if not args.part:
        print_parts_list()
        print("ERROR: Please specify --part <1..9|1-5|all> (or --list / --status).", file=sys.stderr)
        return 2

    try:
        selected_parts = parse_parts_spec(args.part)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if not ctx.dry_run and not ctx.download_only and not ctx.pergamon_bin.is_file():
        print(
            f"ERROR: pergamon binary not found at {ctx.pergamon_bin}. "
            "Run via scripts/download_corpus.sh so it builds automatically.",
            file=sys.stderr,
        )
        return 1

    if ctx.budget_gib is not None and not ctx.skip_budget_check:
        ok, report = check_budget_preflight(
            ctx.dest_dir,
            selected_parts,
            ctx.budget_gib,
            ctx.index_mode,
        )
        print(report)
        if not ok:
            print("ERROR: Preflight budget check failed.", file=sys.stderr)
            return 1

    ctx.ensure_dirs()
    t0 = time.time()
    mode_label = (
        "DOWNLOAD-ONLY (laptop)"
        if ctx.download_only
        else ("PROCESS-ONLY OFFLINE" if ctx.process_only else "DOWNLOAD + PROCESS")
    )
    country_note = ""
    if ctx.country and ctx.country in COUNTRY_BBOXES:
        cname, cbbox = COUNTRY_BBOXES[ctx.country]
        country_note = f" | Country: {ctx.country} ({cname}, bbox={cbbox})"
    elif ctx.map_bbox:
        country_note = f" | Map bbox: {ctx.map_bbox}"
    log(
        f"Starting Pergamon Stronghold pipeline [{mode_label}] on host '{platform.node()}' "
        f"for part(s): {', '.join(map(str, selected_parts))} "
        f"(lang={ctx.lang}, profile={ctx.compression_profile}, models={ctx.keeper_models}{country_note})"
    )
    if ctx.download_only:
        log(f"Raw transfer cache: {ctx.cache_dir}")
    else:
        log(f"Destination: {ctx.dest_dir} | Cache: {ctx.cache_dir} | Scratch: {ctx.scratch_dir}")

    for pnum in selected_parts:
        part_start = time.time()
        ctx.current_part = pnum
        try:
            PART_RUNNERS[pnum](ctx)
        finally:
            ctx.current_part = None
        elapsed = time.time() - part_start
        log(f"Finished Part {pnum} in {elapsed / 60.0:.1f} min.")

    if ctx.budget_gib is not None and not ctx.skip_budget_check and not ctx.dry_run and not ctx.download_only:
        ok, report = check_budget_final(ctx.dest_dir, ctx.budget_gib)
        print(report)
        if not ok:
            print("ERROR: Final budget check failed.", file=sys.stderr)
            return 1

    total_elapsed = time.time() - t0
    log(f"All requested part(s) ({', '.join(map(str, selected_parts))}) completed in {total_elapsed / 60.0:.1f} min.")
    if ctx.download_only and not ctx.dry_run:
        cache_sz = dir_size_bytes(ctx.cache_dir)
        log(f"Raw transfer cache ready at {ctx.cache_dir} ({fmt_bytes(cache_sz)}).")
        log(
            "Next step on your offline build host: copy that folder over, then run:\n"
            f"  ./scripts/download_corpus.sh --process-only --part {args.part} "
            f"--cache <copied-cache-dir> --dest ~/pergamon-library"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
