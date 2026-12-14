#!/usr/bin/env bash
# Pergamon Starter Benchmark Corpus & Pi 3 Resource Verification Harness (PGM-603)
#
# Generates a 100% synthetic local starter corpus (ZERO internet downloads):
#   - 100 Project Gutenberg-style classic books (multi-chapter HTML & EPUB)
#   - 200 Simple English Wikipedia-style articles (MediaWiki XML dump)
#   -  50 Medical / CD3WD survival manuals (Markdown + SVG diagrams)
#
# Builds `.perg` packs with `pergamon build`, verifies them with `pergamon verify`,
# boots `pergamon serve --profile pi3`, benchmarks sequential & concurrent search/read
# latency (p50 / p95), asserts RSS < 64 MiB and configurable p95 latency budgets,
# and prints a Markdown summary table.

set -euo pipefail

MAX_RSS_MB="${MAX_RSS_MB:-64}"
MAX_SEARCH_P95_MS="${MAX_SEARCH_P95_MS:-150}"
MAX_READ_P95_MS="${MAX_READ_P95_MS:-75}"
MAX_CONCURRENT_P95_MS="${MAX_CONCURRENT_P95_MS:-250}"
CONCURRENT_WORKERS="${CONCURRENT_WORKERS:-4}"
CONCURRENT_REQS_PER_WORKER="${CONCURRENT_REQS_PER_WORKER:-15}"
BENCH_COMPARE_PROFILES="${BENCH_COMPARE_PROFILES:-0}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SERVER_PID=""
WORK_DIR=""

cleanup() {
    if [[ -n "${SERVER_PID}" ]] && kill -0 "${SERVER_PID}" 2>/dev/null; then
        kill "${SERVER_PID}" 2>/dev/null || true
        wait "${SERVER_PID}" 2>/dev/null || true
    fi
    if [[ -n "${WORK_DIR}" ]] && [[ -d "${WORK_DIR}" ]]; then
        rm -rf "${WORK_DIR}"
    fi
}
trap cleanup EXIT

if ! command -v python3 >/dev/null 2>&1; then
    echo "ERROR: python3 is required to run this benchmark harness." >&2
    exit 1
fi

# 1. Build release binary (or use PERGAMON_BIN override)
if [[ -z "${PERGAMON_BIN:-}" ]]; then
    echo "==> Building release binary: cargo build --release --bin pergamon"
    (cd "${REPO_ROOT}" && cargo build --release --bin pergamon)
    PERGAMON_BIN="${REPO_ROOT}/target/release/pergamon"
else
    echo "==> Using PERGAMON_BIN=${PERGAMON_BIN}"
fi

if [[ ! -x "${PERGAMON_BIN}" ]]; then
    echo "ERROR: pergamon binary not found or not executable: ${PERGAMON_BIN}" >&2
    exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pergamon-bench.XXXXXX")"
CORPUS_DIR="${WORK_DIR}/corpus"
GUTENBERG_DIR="${CORPUS_DIR}/gutenberg"
WIKIPEDIA_XML="${CORPUS_DIR}/simplewiki-synthetic.xml"
MANUALS_DIR="${CORPUS_DIR}/manuals"
PACKS_DIR="${WORK_DIR}/packs"
DATA_DIR="${WORK_DIR}/data"
SERVER_LOG="${WORK_DIR}/server.log"

mkdir -p "${GUTENBERG_DIR}" "${MANUALS_DIR}" "${PACKS_DIR}" "${DATA_DIR}"

# 2. Generate 100% synthetic local starter corpus (zero network access)
echo "==> Generating synthetic starter corpus in ${CORPUS_DIR}"
python3 - "${GUTENBERG_DIR}" "${WIKIPEDIA_XML}" "${MANUALS_DIR}" <<'PYEOF'
import os
import random
import sys
import zipfile
from xml.sax.saxutils import escape

gutenberg_dir, wiki_xml_path, manuals_dir = sys.argv[1], sys.argv[2], sys.argv[3]
rng = random.Random(20260603)

# ---------------------------------------------------------------------------
# 1) 100 Synthetic Project Gutenberg-style Classic Books (80 HTML + 20 EPUB)
# ---------------------------------------------------------------------------
AUTHORS = [
    "Jane Austen", "Charles Dickens", "Mary Shelley", "Herman Melville",
    "Jules Verne", "Leo Tolstoy", "Mark Twain", "Charlotte Bronte",
    "Arthur Conan Doyle", "H. G. Wells", "Robert Louis Stevenson",
    "Victor Hugo", "Fyodor Dostoevsky", "Alexandre Dumas", "Louisa May Alcott",
    "Nathaniel Hawthorne", "Edgar Allan Poe", "Jack London", "Joseph Conrad",
    "Oscar Wilde",
]

BOOK_ADJECTIVES = [
    "Northern", "Forgotten", "Silent", "Golden", "Wandering",
    "Iron", "Distant", "Winter", "Maritime", "Hidden",
    "Sovereign", "Amber", "Solitary", "Restless", "Ancient",
    "Coastal", "Crimson", "Midnight", "Verdant", "Tidal",
]

BOOK_NOUNS = [
    "Chronicle", "Voyage", "Almanac", "Harbor", "Expedition",
    "Inheritance", "Observatory", "Correspondence", "Lighthouse", "Caravan",
    "Manuscript", "Archipelago", "Province", "Sanctuary", "Meridian",
    "Tempest", "Cathedral", "Frontier", "Compendium", "Passage",
]

LITERARY_SENTENCES = [
    "The lantern swayed beneath the oak beam while the harbor bell tolled the midnight watch.",
    "Across the moorland, a thin mist gathered along the stone walls and darkened the bridle path.",
    "She folded the letter twice, sealed it with crimson wax, and placed it inside the cedar desk.",
    "Every vessel in the estuary turned its bow toward the incoming tide before the squall arrived.",
    "In the library of the old manor, shelves of leather folios smelled of cedar, dust, and rain.",
    "He consulted the brass barometer and remarked that the glass had fallen three points since noon.",
    "The carriage rattled over the cobblestones of the market square as shutters opened one by one.",
    "No traveller who crossed the high pass in November forgot the silence of the frozen timberline.",
    "They spoke in measured tones of trade routes, harvests, and the fragile treaties of distant courts.",
    "A ledger of coastal soundings lay open beside the sextant, annotated in faded iron-gall ink.",
    "By the third week of the voyage, the crew rationed fresh water and mended the torn mainsail.",
    "The watchmaker adjusted the escapement wheel under a magnifying glass until the pendulum steadied.",
    "Letters from the capital arrived only when the steamer cleared the sandbar at spring tide.",
    "Beneath the vaulted arcade, merchants weighed wool, salt, and dried botanicals on iron scales.",
    "Autumn came early to the valley, turning the birch groves gold before the first frost settled.",
    "He kept a daily journal of barometric readings, wind bearings, and constellations sighted at dusk.",
]

LITERARY_PLACES = [
    "estuary", "moorland", "timberline", "market square", "cedar library", "granite breakwater",
    "salt marsh", "alpine pass", "bell tower", "shipyard", "observatory terrace", "river lock",
    "quarry rim", "cloister garden", "customs house", "lighthouse gallery", "wheat terrace", "foundry yard",
]

LITERARY_SUBJECTS = [
    "the harbor master", "the cartographer", "an apprentice watchmaker", "the apothecary",
    "a coastal pilot", "the archivist", "a retired surveyor", "the botanist",
    "a ferryman", "the magistrate", "an itinerant printer", "the meteorologist",
]

LITERARY_OBJECTS = [
    "brass barometer", "iron-gall ledger", "mahogany sextant", "wax-sealed dispatch",
    "canvas sounding line", "vellum atlas", "copper alembic", "pocket chronometer",
    "pressed herbarium", "oak drafting table", "slate tally board", "linen sailcloth",
]

LITERARY_WEATHER = [
    "a sudden northeast squall", "early November frost", "heavy coastal fog", "low barometric pressure",
    "a warm foehn wind", "drifting autumn mist", "a high spring tide", "clear sub-zero starlight",
]

LITERARY_VERBS = [
    "recorded", "verified", "recounted", "examined", "catalogued", "measured",
    "annotated", "reconstructed", "compared", "transcribed", "surveyed", "debated",
]

def make_prose_paragraph(seed_phrase: str, num_sentences: int) -> str:
    chosen = [seed_phrase]
    for s_idx in range(num_sentences):
        if s_idx % 2 == 0:
            chosen.append(rng.choice(LITERARY_SENTENCES))
        else:
            subj = rng.choice(LITERARY_SUBJECTS)
            verb = rng.choice(LITERARY_VERBS)
            obj = rng.choice(LITERARY_OBJECTS)
            place = rng.choice(LITERARY_PLACES)
            weather = rng.choice(LITERARY_WEATHER)
            reading = rng.randint(12, 980)
            chosen.append(
                f"Near the {place}, {subj} {verb} the {obj} (entry #{reading}) despite {weather}."
            )
    return " ".join(chosen)

def build_standalone_html_book(index: int, title: str, author: str, year: int) -> str:
    chapters_html = []
    for ch in range(1, 9):
        paras = []
        for p in range(10):
            lead = f"In Chapter {ch} of {title}, section {p + 1} recounts the journey through the {BOOK_ADJECTIVES[(index + ch + p) % len(BOOK_ADJECTIVES)].lower()} quarter."
            paras.append(f"<p>{escape(make_prose_paragraph(lead, 6))}</p>")
        chapters_html.append(
            f"<section id=\"ch{ch}\"><h2>Chapter {ch}: The {BOOK_NOUNS[(index + ch) % len(BOOK_NOUNS)]}</h2>\n"
            + "\n".join(paras)
            + "\n</section>"
        )
    # Include realistic Gutenberg boilerplate (nav, style, header/footer) for distillation testing
    return f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>{escape(title)}</title>
  <meta name="author" content="{escape(author)}">
  <meta name="dc.date" content="{year}">
  <meta name="dc.language" content="en">
  <style>body {{ font-family: Georgia, serif; margin: 2em; }} .pg-boilerplate {{ color: #666; }}</style>
</head>
<body>
  <nav class="pg-boilerplate"><a href="#ch1">Chapter 1</a> | <a href="#ch2">Chapter 2</a> | <a href="#ch3">Chapter 3</a> | <a href="#ch4">Chapter 4</a></nav>
  <header><h1>{escape(title)}</h1><p>By {escape(author)} ({year})</p></header>
  <main>
    {''.join(chapters_html)}
  </main>
  <footer class="pg-boilerplate"><p>Synthetic Project Gutenberg Benchmark Edition #{index:03d}.</p></footer>
</body>
</html>
"""

def build_epub_book(out_path: str, index: int, title: str, author: str, year: int) -> None:
    container_xml = """<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>
"""
    manifest_items = []
    spine_items = []
    chapter_files = {}
    for ch in range(1, 6):
        ch_id = f"ch{ch}"
        ch_href = f"chapter_{ch}.xhtml"
        manifest_items.append(f'    <item id="{ch_id}" href="{ch_href}" media-type="application/xhtml+xml"/>')
        spine_items.append(f'    <itemref idref="{ch_id}"/>')
        paras = []
        for p in range(10):
            lead = f"Book {index:03d}, Chapter {ch} examines the {BOOK_NOUNS[(index + p) % len(BOOK_NOUNS)].lower()} under {author}'s narration."
            paras.append(f"<p>{escape(make_prose_paragraph(lead, 6))}</p>")
        chapter_files[f"OEBPS/{ch_href}"] = f"""<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>{escape(title)} - Chapter {ch}</title></head>
<body>
  <h1>Chapter {ch}: {escape(BOOK_ADJECTIVES[(index + ch) % len(BOOK_ADJECTIVES)])} {escape(BOOK_NOUNS[(index + ch) % len(BOOK_NOUNS)])}</h1>
  {''.join(paras)}
</body>
</html>
"""
    opf_xml = f"""<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="BookId">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{escape(title)}</dc:title>
    <dc:creator>{escape(author)}</dc:creator>
    <dc:language>en</dc:language>
    <dc:date>{year}</dc:date>
    <dc:subject>Literature</dc:subject>
    <dc:identifier id="BookId">urn:pergamon:bench:gutenberg:{index:03d}</dc:identifier>
  </metadata>
  <manifest>
{chr(10).join(manifest_items)}
  </manifest>
  <spine>
{chr(10).join(spine_items)}
  </spine>
</package>
"""
    with zipfile.ZipFile(out_path, "w", compression=zipfile.ZIP_STORED) as zf:
        zf.writestr("mimetype", "application/epub+zip")
        zf.writestr("META-INF/container.xml", container_xml)
        zf.writestr("OEBPS/content.opf", opf_xml)
        for name, content in chapter_files.items():
            zf.writestr(name, content)

for i in range(1, 101):
    adj = BOOK_ADJECTIVES[(i - 1) % len(BOOK_ADJECTIVES)]
    noun = BOOK_NOUNS[((i - 1) // len(BOOK_ADJECTIVES) * 3 + i) % len(BOOK_NOUNS)]
    title = f"The {adj} {noun} Vol {i:03d}"
    author = AUTHORS[(i - 1) % len(AUTHORS)]
    year = 1810 + (i % 110)
    if i <= 80:
        html_path = os.path.join(gutenberg_dir, f"book_{i:03d}.html")
        with open(html_path, "w", encoding="utf-8") as f:
            f.write(build_standalone_html_book(i, title, author, year))
    else:
        epub_path = os.path.join(gutenberg_dir, f"book_{i:03d}.epub")
        build_epub_book(epub_path, i, title, author, year)

# ---------------------------------------------------------------------------
# 2) 200 Synthetic Simple English Wikipedia Articles (MediaWiki XML Dump)
# ---------------------------------------------------------------------------
WIKI_TOPICS = [
    ("Water purification", "Sanitation", "Boiling, slow sand filtration, solar disinfection, and chlorination remove pathogens from drinking water."),
    ("Antibiotics", "Medicine", "Antibiotics are medicines that stop bacterial infections by disrupting cell walls or protein synthesis."),
    ("Photosynthesis", "Biology", "Plants convert sunlight, water, and carbon dioxide into glucose and oxygen inside chloroplasts."),
    ("Solar still", "Engineering", "A solar still evaporates brackish or contaminated water using sunlight and condenses clean distillate."),
    ("Metallurgy", "Engineering", "Metallurgy studies smelting, alloying, forging, and heat treatment of iron, copper, bronze, and steel."),
    ("Crop rotation", "Agriculture", "Rotating legumes, grains, and root crops replenishes soil nitrogen and disrupts agricultural pests."),
    ("Penicillin", "Medicine", "Penicillin was the first widely used beta-lactam antibiotic, discovered from Penicillium mold in 1928."),
    ("Electric generator", "Physics", "An electric generator converts mechanical rotation into alternating or direct current via electromagnetic induction."),
    ("Thermodynamics", "Physics", "Thermodynamics governs heat transfer, work, entropy, and energy conservation in engines and natural systems."),
    ("Fermentation", "Chemistry", "Fermentation uses yeast or lactic acid bacteria to preserve food and produce vinegar, bread, or ethanol."),
    ("Osmosis", "Biology", "Osmosis is the movement of solvent molecules across a semipermeable membrane toward higher solute concentration."),
    ("Compass navigation", "Navigation", "A magnetic compass aligns with Earth's magnetic field to determine cardinal bearings when paired with declination charts."),
    ("Composting", "Agriculture", "Aerobic composting breaks down organic waste into humus-rich fertilizer using thermophilic microbes."),
    ("Vaccination", "Medicine", "Vaccination trains the adaptive immune system to recognize pathogens before severe infection occurs."),
    ("Concrete", "Engineering", "Portland cement, aggregate, sand, and water cure through hydration into high-compressive-strength masonry."),
    ("Distillation", "Chemistry", "Distillation separates liquid mixtures by exploiting differences in boiling point and vapor condensation."),
    ("Arch bridge", "Engineering", "An arch bridge transfers vertical loads into compressive forces along curved masonry or steel ribs."),
    ("Radio communication", "Engineering", "Radio transceivers modulate electromagnetic waves to exchange voice, Morse code, and digital packets over distance."),
    ("Seed saving", "Agriculture", "Open-pollinated seeds dried to low moisture and stored cool remain viable for future planting seasons."),
    ("First aid", "Medicine", "Immediate stabilization controls hemorrhage, protects airways, prevents shock, and immobilizes fractures."),
]

WIKI_FACTS = [
    "In practical field conditions, simple tools and repeatable measurements improve reliability and safety.",
    "Historical records show that early communities refined these methods through generations of observation.",
    "Careful documentation of temperatures, ratios, and timing allows technicians to reproduce consistent results.",
    "Modern reference guides pair clear diagrams with step-by-step checklists to reduce operator error.",
    "When industrial supply chains are unavailable, locally sourced materials can often serve as effective substitutes.",
    "Regular inspection and preventive maintenance extend the service life of critical community infrastructure.",
    "Understanding the underlying scientific principle helps practitioners adapt the technique to different climates.",
    "Training multiple community members ensures essential operational knowledge is never lost.",
]

WIKI_MATERIALS = [
    "quartz sand", "limestone mortar", "copper wire", "hardwood charcoal", "beeswax",
    "unbleached linen", "galvanized sheet", "clay brick", "sodium bicarbonate", "iron filings",
    "distilled rainwater", "pine resin", "ceramic tile", "hemp twine", "glass tubing",
]

WIKI_CLIMATES = [
    "arid highlands", "humid river valleys", "coastal islands", "temperate foothills",
    "boreal timber zones", "monsoon basins", "semi-arid steppes", "sub-arctic stations",
]

WIKI_METRICS = [
    "ambient temperature", "relative humidity", "flow velocity", "particulate turbidity",
    "solute molarity", "compressive load", "thermal gradient", "moisture equilibrium",
]

def make_wiki_prose(topic: str, count: int) -> str:
    sents = []
    for k in range(count):
        if k % 2 == 0:
            sents.append(rng.choice(WIKI_FACTS))
        else:
            mat = rng.choice(WIKI_MATERIALS)
            clim = rng.choice(WIKI_CLIMATES)
            met = rng.choice(WIKI_METRICS)
            val = rng.randint(5, 450)
            sents.append(
                f"Field trials of {topic.lower()} in {clim} monitor {met} (nominal {val} units) using {mat}."
            )
    return " ".join(sents)

with open(wiki_xml_path, "w", encoding="utf-8") as xf:
    xf.write('<?xml version="1.0" encoding="UTF-8"?>\n')
    xf.write('<mediawiki xmlns="http://www.mediawiki.org/xml/export-0.10/" version="0.10" xml:lang="en">\n')
    for idx in range(1, 201):
        base_title, category, summary = WIKI_TOPICS[(idx - 1) % len(WIKI_TOPICS)]
        variant = (idx - 1) // len(WIKI_TOPICS)
        title = base_title if variant == 0 else f"{base_title} (Field Reference {variant + 1})"
        related_a = WIKI_TOPICS[(idx + 3) % len(WIKI_TOPICS)][0]
        related_b = WIKI_TOPICS[(idx + 7) % len(WIKI_TOPICS)][0]

        overview_sents = make_wiki_prose(base_title, 16)
        process_sents = make_wiki_prose(base_title, 18)
        history_sents = make_wiki_prose(base_title, 16)
        field_notes = "\n\n".join(
            make_wiki_prose(base_title, 10)
            for _ in range(4)
        )

        wikitext = f"""{{{{Infobox topic
| title = {title}
| category = {category}
| edition = Synthetic Simple English #{idx:03d}
}}}}
'''{title}''' is an essential subject in [[{category}]]. {summary} {overview_sents}

== Core Principles ==
{process_sents}
* Verify source material quality and baseline measurements before starting.
* Cross-reference [[{related_a}]] and [[{related_b}]] for complementary methods.
* Record outcomes in a local logbook for seasonal review.

== Practical Applications ==
{history_sents} Practitioners in rural clinics, workshops, and off-grid stations rely on {title.lower()} to maintain resilience without external utilities.

== Field Reference Notes ==
{field_notes}

== See also ==
* [[{related_a}]]
* [[{related_b}]]

[[Category:{category}]]
[[Category:Simple English Reference]]
"""
        xf.write("  <page>\n")
        xf.write(f"    <title>{escape(title)}</title>\n")
        xf.write("    <ns>0</ns>\n")
        xf.write(f"    <id>{10000 + idx}</id>\n")
        xf.write("    <revision>\n")
        xf.write(f"      <id>{20000 + idx}</id>\n")
        xf.write(f"      <text xml:space=\"preserve\">{escape(wikitext)}</text>\n")
        xf.write("    </revision>\n")
        xf.write("  </page>\n")
    xf.write("</mediawiki>\n")

# ---------------------------------------------------------------------------
# 3) 50 Synthetic Medical / CD3WD Survival Manuals (Markdown + SVG Diagrams)
# ---------------------------------------------------------------------------
MANUAL_DOMAINS = [
    ("Emergency Oral Rehydration Therapy", "medicine", "Mix 1 liter safe water with 6 level teaspoons sugar and 0.5 level teaspoon salt."),
    ("Biosand Water Filter Construction", "water", "Layer fine sand, coarse sand, and washed gravel inside a concrete or food-grade vessel."),
    ("Field Wound Irrigation and Closure", "medicine", "Irrigate lacerations copiously with boiled saline before approximating clean wound edges."),
    ("Fracture Immobilization and Splinting", "medicine", "Pad bony prominences and immobilize the joints above and below the suspected fracture."),
    ("Wood Ash Lye and Cold-Process Soap", "sanitation", "Leach hardwood ash with rainwater to produce potassium hydroxide for basic hygiene soap."),
    ("Solar Box Cooker Assembly", "energy", "Insulate a reflective box with glazing angled toward solar noon to pasteurize water and cook grain."),
    ("Rocket Stove Brick Fabrication", "energy", "Build an insulated J-shaped combustion chamber to burn twigs cleanly with minimal smoke."),
    ("Pit Latrine Siting and Drainage", "sanitation", "Site sanitation pits at least 30 meters downhill from wells and seasonal water tables."),
    ("Charcoal Retort and Biochar Kiln", "energy", "Pyrolyze dry biomass in a low-oxygen drum to produce clean-burning charcoal and filter media."),
    ("Root Cellar Thermal Insulation", "agriculture", "Use earth-bermed shelving and intake/exhaust vents to hold winter storage near 2 to 6 C."),
]

MANUAL_STEPS = [
    "Inspect all tools, containers, and raw materials for contamination, cracks, or moisture damage.",
    "Measure proportions using standardized scoops or volumetric containers before mixing.",
    "Maintain a clean work perimeter and label every batch with date, operator, and source.",
    "Verify safe operating temperatures and pressures at each transition stage.",
    "Perform a final visual and functional check before putting the assembly or treatment into service.",
    "Document any local material substitutions and observed performance in the community maintenance log.",
]

for m in range(1, 51):
    base_name, domain, key_rule = MANUAL_DOMAINS[(m - 1) % len(MANUAL_DOMAINS)]
    rev = (m - 1) // len(MANUAL_DOMAINS) + 1
    manual_title = f"{base_name} — Field Manual {m:02d} (Rev {rev})"
    subdir = os.path.join(manuals_dir, f"manual_{m:02d}")
    os.makedirs(subdir, exist_ok=True)

    svg_name = f"diagram_{m:02d}.svg"
    svg_path = os.path.join(subdir, svg_name)
    svg_content = f"""<!-- Synthetic CD3WD Technical Schematic #{m:02d} -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 180" width="320" height="180">
  <rect x="8" y="8" width="304" height="164" fill="none" stroke="#111" stroke-width="2"/>
  <rect x="28" y="36" width="90" height="72" fill="#f4f1ea" stroke="#222" stroke-width="1.5"/>
  <line x1="118" y1="72" x2="188" y2="72" stroke="#222" stroke-width="2"/>
  <polygon points="188,66 202,72 188,78" fill="#222"/>
  <circle cx="246" cy="72" r="34" fill="#e9e4d9" stroke="#222" stroke-width="1.5"/>
  <text x="20" y="26" font-family="monospace" font-size="11">{escape(base_name[:34])} #{m:02d}</text>
  <text x="42" y="76" font-family="monospace" font-size="10">STAGE A</text>
  <text x="220" y="76" font-family="monospace" font-size="10">STAGE B</text>
</svg>
"""
    with open(svg_path, "w", encoding="utf-8") as sf:
        sf.write(svg_content)

    step_lines = "\n".join(f"{idx + 1}. {step}" for idx, step in enumerate(MANUAL_STEPS))
    extra_sections = "\n\n".join(
        f"### Field Check {sec}\n\n" + make_wiki_prose(base_name, 12)
        for sec in range(1, 6)
    )
    md_path = os.path.join(subdir, f"manual_{m:02d}.md")
    md_content = f"""# {manual_title}

**Domain**: `{domain}` · **Source**: Synthetic Medical / CD3WD Survival Corpus

## Critical Safety Rule

{key_rule}

## Schematic Diagram

![{base_name} Schematic]({svg_name})

## Field Procedure

{step_lines}

## Troubleshooting and Field Calibration

{extra_sections}

## Materials and Verification

- Confirm clean water supply, basic hand tools, and protective gloves are staged before beginning.
- Cross-check dosage, clearance distances, and structural joints twice under good lighting.
- Keep this field sheet laminated or stored in a dry binder alongside the local Pergamon node.
- Notes for Revision {rev}: {rng.choice(WIKI_FACTS)} {rng.choice(WIKI_FACTS)}
"""
    with open(md_path, "w", encoding="utf-8") as mf:
        mf.write(md_content)

print("Generated 100 Gutenberg books (80 HTML + 20 EPUB), 200 Wikipedia articles, and 50 Manuals + SVG diagrams.")
PYEOF

# 3. Build `.perg` packs and verify them
echo "==> Building Gutenberg pack..."
"${PERGAMON_BIN}" build gutenberg \
    --input "${GUTENBERG_DIR}" \
    --output "${PACKS_DIR}/gutenberg-starter.perg" \
    --pack-id gutenberg-starter \
    --title "Gutenberg Starter Classics (Synthetic)" \
    --description "100 synthetic multi-chapter HTML and EPUB classics for PGM-603 benchmarking" \
    --license "Public Domain" \
    --taxonomy literature

echo "==> Building Simple English Wikipedia pack..."
"${PERGAMON_BIN}" build wikipedia \
    --input "${WIKIPEDIA_XML}" \
    --output "${PACKS_DIR}/wikipedia-simple-starter.perg" \
    --pack-id wikipedia-simple-starter \
    --title "Simple English Wikipedia Starter (Synthetic)" \
    --description "200 synthetic Simple English Wikipedia articles for PGM-603 benchmarking" \
    --license "CC-BY-SA-4.0" \
    --taxonomy reference

echo "==> Building Medical & CD3WD Manuals pack..."
"${PERGAMON_BIN}" build manuals \
    --input "${MANUALS_DIR}" \
    --output "${PACKS_DIR}/manuals-starter.perg" \
    --pack-id manuals-starter \
    --title "Medical & CD3WD Survival Manuals (Synthetic)" \
    --description "50 synthetic Markdown survival manuals with SVG diagrams for PGM-603 benchmarking" \
    --license "CC-BY-SA-4.0" \
    --media-tier diagrams \
    --taxonomy medicine \
    --taxonomy survival

echo "==> Verifying all built packs..."
"${PERGAMON_BIN}" verify "${PACKS_DIR}"

# 4. Pick a free local TCP port and boot `pergamon serve --profile pi3`
FREE_PORT="$(python3 - <<'PYEOF'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
    s.bind(("127.0.0.1", 0))
    print(s.getsockname()[1])
PYEOF
)"

echo "==> Starting pergamon serve --profile pi3 on 127.0.0.1:${FREE_PORT}"
"${PERGAMON_BIN}" serve \
    --profile pi3 \
    --bind 127.0.0.1 \
    --port "${FREE_PORT}" \
    --packs "${PACKS_DIR}" \
    --data "${DATA_DIR}" \
    >"${SERVER_LOG}" 2>&1 &
SERVER_PID=$!

# 5. Run health check, RSS sampling, sequential & concurrent probes, assertions, and Markdown summary
python3 - \
    "${SERVER_PID}" \
    "${FREE_PORT}" \
    "${GUTENBERG_DIR}" \
    "${WIKIPEDIA_XML}" \
    "${MANUALS_DIR}" \
    "${PACKS_DIR}" \
    "${SERVER_LOG}" \
    "${MAX_RSS_MB}" \
    "${MAX_SEARCH_P95_MS}" \
    "${MAX_READ_P95_MS}" \
    "${MAX_CONCURRENT_P95_MS}" \
    "${CONCURRENT_WORKERS}" \
    "${CONCURRENT_REQS_PER_WORKER}" \
    "${PERGAMON_BIN}" <<'PYEOF'
import concurrent.futures
import os
import platform
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request

server_pid = int(sys.argv[1])
port = int(sys.argv[2])
gutenberg_dir = sys.argv[3]
wiki_xml_path = sys.argv[4]
manuals_dir = sys.argv[5]
packs_dir = sys.argv[6]
server_log = sys.argv[7]
rss_limit_mb = float(sys.argv[8])
max_search_p95_ms = float(sys.argv[9])
max_read_p95_ms = float(sys.argv[10])
max_concurrent_p95_ms = float(sys.argv[11])
concurrent_workers = int(sys.argv[12])
concurrent_reqs_per_worker = int(sys.argv[13])
pergamon_bin = sys.argv[14]

base_url = f"http://127.0.0.1:{port}"

def path_size_bytes(path: str) -> int:
    if os.path.isfile(path):
        return os.path.getsize(path)
    total = 0
    for root, _, files in os.walk(path):
        for fname in files:
            total += os.path.getsize(os.path.join(root, fname))
    return total

def read_proc_mem_kb(pid: int) -> tuple[int, int]:
    rss_kb = 0
    hwm_kb = 0
    with open(f"/proc/{pid}/status", "r", encoding="utf-8") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                hwm_kb = int(line.split()[1])
    return rss_kb, hwm_kb

def percentile(values: list[float], pct: float) -> float:
    ordered = sorted(values)
    if not ordered:
        return 0.0
    k = (len(ordered) - 1) * (pct / 100.0)
    f = int(k)
    c = min(f + 1, len(ordered) - 1)
    if f == c:
        return ordered[f]
    return ordered[f] + (ordered[c] - ordered[f]) * (k - f)

def fmt_bytes(n: int) -> str:
    if n >= 1024 * 1024:
        return f"{n / (1024 * 1024):.2f} MiB"
    return f"{n / 1024:.1f} KiB"

# Wait for /health
ready = False
for _ in range(100):
    try:
        with urllib.request.urlopen(f"{base_url}/health", timeout=2) as resp:
            if resp.status == 200:
                ready = True
                break
    except Exception:
        time.sleep(0.1)

if not ready:
    print("ERROR: pergamon server failed to become healthy.", file=sys.stderr)
    if os.path.exists(server_log):
        with open(server_log, "r", encoding="utf-8", errors="replace") as lf:
            print(lf.read(), file=sys.stderr)
    sys.exit(1)

# Brief settle before measuring idle RSS
time.sleep(0.3)
idle_rss_kb, idle_hwm_kb = read_proc_mem_kb(server_pid)

# Discover real (pack_id, slug) pairs from the built .perg SQLite packs
pack_files = [
    ("gutenberg-starter", gutenberg_dir, os.path.join(packs_dir, "gutenberg-starter.perg")),
    ("wikipedia-simple-starter", wiki_xml_path, os.path.join(packs_dir, "wikipedia-simple-starter.perg")),
    ("manuals-starter", manuals_dir, os.path.join(packs_dir, "manuals-starter.perg")),
]

pack_stats = []
read_targets: list[tuple[str, str]] = []
with tempfile.TemporaryDirectory(prefix="pergamon-inspect-") as inspect_dir:
    for pack_id, src_path, perg_path in pack_files:
        raw_bytes = path_size_bytes(src_path)
        perg_bytes = path_size_bytes(perg_path)
        ratio = raw_bytes / perg_bytes if perg_bytes > 0 else 0.0
        sqlite_path = perg_path
        with open(perg_path, "rb") as fh:
            is_zdb = fh.read(10) == b"PERGZDB1\x00\x01"
        if is_zdb:
            sqlite_path = os.path.join(inspect_dir, f"{pack_id}.sqlite")
            export_res = subprocess.run(
                [pergamon_bin, "export-sqlite", "--input", perg_path, "--output", sqlite_path],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if export_res.returncode != 0:
                subprocess.run(
                    [pergamon_bin, "unpack-zdb", "--input", perg_path, "--output", sqlite_path],
                    check=True,
                    stdout=subprocess.DEVNULL,
                )
        with sqlite3.connect(f"file:{sqlite_path}?mode=ro", uri=True) as conn:
            doc_count = conn.execute("SELECT COUNT(*) FROM documents").fetchone()[0]
            slugs = [row[0] for row in conn.execute("SELECT slug FROM documents ORDER BY doc_id LIMIT 20")]
        pack_stats.append((pack_id, doc_count, raw_bytes, perg_bytes, ratio))
        for slug in slugs:
            read_targets.append((pack_id, slug))

# Select exactly 50 read targets round-robin across packs
selected_reads: list[tuple[str, str]] = []
by_pack: dict[str, list[str]] = {}
for pid, slug in read_targets:
    by_pack.setdefault(pid, []).append(slug)

idx = 0
pack_order = [p[0] for p in pack_files]
while len(selected_reads) < 50:
    added = False
    for pid in pack_order:
        if idx < len(by_pack.get(pid, [])) and len(selected_reads) < 50:
            selected_reads.append((pid, by_pack[pid][idx]))
            added = True
    if not added:
        break
    idx += 1

if len(selected_reads) < 50:
    print(f"ERROR: expected at least 50 readable documents, found {len(selected_reads)}", file=sys.stderr)
    sys.exit(1)

# 50 FTS5 search queries spanning all 3 packs
SEARCH_QUERIES = [
    "water purification", "antibiotics", "photosynthesis", "solar still", "metallurgy",
    "crop rotation", "penicillin", "electric generator", "thermodynamics", "fermentation",
    "osmosis", "compass navigation", "composting", "vaccination", "concrete",
    "distillation", "arch bridge", "radio communication", "seed saving", "first aid",
    "rehydration", "biosand filter", "wound irrigation", "fracture splint", "cold process soap",
    "solar cooker", "rocket stove", "pit latrine", "biochar kiln", "root cellar",
    "harbor lantern", "barometer", "sextant", "chronicle", "observatory",
    "archipelago", "lighthouse", "expedition", "sanctuary", "meridian",
    "saline", "chlorination", "nitrogen", "electromagnetic", "microbes",
    "hardwood ash", "combustion chamber", "pasteurize", "timberline", "iron-gall",
]
assert len(SEARCH_QUERIES) == 50

search_latencies_ms: list[float] = []
for q in SEARCH_QUERIES:
    url = f"{base_url}/search?q={urllib.parse.quote(q)}"
    t0 = time.perf_counter()
    with urllib.request.urlopen(url, timeout=10) as resp:
        body = resp.read()
        if resp.status != 200 or not body:
            print(f"ERROR: /search?q={q!r} returned HTTP {resp.status}", file=sys.stderr)
            sys.exit(1)
    search_latencies_ms.append((time.perf_counter() - t0) * 1000.0)

read_latencies_ms: list[float] = []
for pid, slug in selected_reads:
    url = f"{base_url}/read/{urllib.parse.quote(pid)}/{urllib.parse.quote(slug)}"
    t0 = time.perf_counter()
    with urllib.request.urlopen(url, timeout=10) as resp:
        body = resp.read()
        if resp.status != 200 or not body:
            print(f"ERROR: /read/{pid}/{slug} returned HTTP {resp.status}", file=sys.stderr)
            sys.exit(1)
    read_latencies_ms.append((time.perf_counter() - t0) * 1000.0)

# Concurrent multi-worker mixed probe (CONCURRENT_WORKERS x CONCURRENT_REQS_PER_WORKER)
def run_worker(worker_id: int) -> list[float]:
    latencies: list[float] = []
    for req_i in range(concurrent_reqs_per_worker):
        idx = (worker_id * concurrent_reqs_per_worker + req_i)
        if req_i % 2 == 0:
            q = SEARCH_QUERIES[idx % len(SEARCH_QUERIES)]
            url = f"{base_url}/search?q={urllib.parse.quote(q)}"
        else:
            pid, slug = selected_reads[idx % len(selected_reads)]
            url = f"{base_url}/read/{urllib.parse.quote(pid)}/{urllib.parse.quote(slug)}"
        t0 = time.perf_counter()
        with urllib.request.urlopen(url, timeout=15) as resp:
            body = resp.read()
            if resp.status != 200 or not body:
                raise RuntimeError(f"worker {worker_id} got HTTP {resp.status} for {url}")
        latencies.append((time.perf_counter() - t0) * 1000.0)
    return latencies

concurrent_latencies_ms: list[float] = []
with concurrent.futures.ThreadPoolExecutor(max_workers=concurrent_workers) as pool:
    futures = [pool.submit(run_worker, w) for w in range(concurrent_workers)]
    for fut in futures:
        concurrent_latencies_ms.extend(fut.result())

post_rss_kb, post_hwm_kb = read_proc_mem_kb(server_pid)

search_p50 = percentile(search_latencies_ms, 50)
search_p95 = percentile(search_latencies_ms, 95)
read_p50 = percentile(read_latencies_ms, 50)
read_p95 = percentile(read_latencies_ms, 95)
conc_p50 = percentile(concurrent_latencies_ms, 50)
conc_p95 = percentile(concurrent_latencies_ms, 95)
total_conc_reqs = len(concurrent_latencies_ms)

idle_rss_mb = idle_rss_kb / 1024.0
post_rss_mb = post_rss_kb / 1024.0
post_hwm_mb = post_hwm_kb / 1024.0

total_docs = sum(p[1] for p in pack_stats)
total_raw = sum(p[2] for p in pack_stats)
total_perg = sum(p[3] for p in pack_stats)
total_ratio = total_raw / total_perg if total_perg > 0 else 0.0

arch = platform.machine()
arch_note = "reference non-Pi host" if arch in ("x86_64", "AMD64") else f"target host ({arch})"

print()
print("## Pergamon Starter Corpus Benchmark Summary (PGM-603 / PGM-702)")
print()
print(f"- **Host**: `{platform.system()} {arch}` (`{platform.release()}`) — *{arch_note}*")
print("- **Server Profile**: `pi3` (`worker_threads=2`, `sqlite_cache_kb=2048`, `block_lru_mb=4`, `max_open_packs=10`)")
print("- **Corpus**: 100% synthetic local corpus with diversified vocabulary (100 Gutenberg HTML/EPUB books, 200 Wikipedia articles, 50 Manuals + SVG diagrams)")
print("- **Compression Note**: Synthetic paragraphs share vocabulary templates, yielding higher solid-block deduplication than real natural-language corpora (typical real prose: 3x-6x solid-block, 2.5x-5x overall with FTS5).")
print()
print("### 1. Pack Size & Compression Ratio")
print()
print("| Pack | Documents | Raw Source Size | `.perg` Pack Size | Compression Ratio |")
print("| --- | ---: | ---: | ---: | ---: |")
for pid, docs, raw_b, perg_b, ratio in pack_stats:
    print(f"| `{pid}` | {docs} | {fmt_bytes(raw_b)} | {fmt_bytes(perg_b)} | {ratio:.2f}x |")
print(f"| **Total** | **{total_docs}** | **{fmt_bytes(total_raw)}** | **{fmt_bytes(total_perg)}** | **{total_ratio:.2f}x** |")
print()
print("### 2. Runtime Latency & Memory (`--profile pi3`)")
print()
print("| Metric | Measured | Budget | Status |")
print("| --- | ---: | ---: | :---: |")
print(f"| Idle RSS (`VmRSS`) | {idle_rss_mb:.2f} MiB | < {rss_limit_mb:.2f} MiB | {'PASS' if idle_rss_mb < rss_limit_mb else 'FAIL'} |")
print(f"| Post-load RSS (`VmRSS`) | {post_rss_mb:.2f} MiB | < {rss_limit_mb:.2f} MiB | {'PASS' if post_rss_mb < rss_limit_mb else 'FAIL'} |")
print(f"| Peak RSS (`VmHWM`) | {post_hwm_mb:.2f} MiB | < {rss_limit_mb:.2f} MiB | {'PASS' if post_hwm_mb < rss_limit_mb else 'FAIL'} |")
print(f"| `/search?q=...` p50 (50 seq queries) | {search_p50:.2f} ms | — | OK |")
print(f"| `/search?q=...` p95 (50 seq queries) | {search_p95:.2f} ms | <= {max_search_p95_ms:.1f} ms | {'PASS' if search_p95 <= max_search_p95_ms else 'FAIL'} |")
print(f"| `/read/<pack>/<slug>` p50 (50 seq reads) | {read_p50:.2f} ms | — | OK |")
print(f"| `/read/<pack>/<slug>` p95 (50 seq reads) | {read_p95:.2f} ms | <= {max_read_p95_ms:.1f} ms | {'PASS' if read_p95 <= max_read_p95_ms else 'FAIL'} |")
print(f"| Concurrent mixed p50 ({concurrent_workers}w x {concurrent_reqs_per_worker} = {total_conc_reqs} reqs) | {conc_p50:.2f} ms | — | OK |")
print(f"| Concurrent mixed p95 ({concurrent_workers}w x {concurrent_reqs_per_worker} = {total_conc_reqs} reqs) | {conc_p95:.2f} ms | <= {max_concurrent_p95_ms:.1f} ms | {'PASS' if conc_p95 <= max_concurrent_p95_ms else 'FAIL'} |")
print()

failures: list[str] = []
if idle_rss_mb >= rss_limit_mb or post_rss_mb >= rss_limit_mb or post_hwm_mb >= rss_limit_mb:
    failures.append(
        f"RSS budget exceeded (< {rss_limit_mb:.0f} MiB): "
        f"idle={idle_rss_mb:.2f} MiB, post={post_rss_mb:.2f} MiB, peak={post_hwm_mb:.2f} MiB"
    )
if search_p95 > max_search_p95_ms:
    failures.append(f"Sequential search p95 {search_p95:.2f} ms exceeded MAX_SEARCH_P95_MS={max_search_p95_ms:.1f} ms")
if read_p95 > max_read_p95_ms:
    failures.append(f"Sequential read p95 {read_p95:.2f} ms exceeded MAX_READ_P95_MS={max_read_p95_ms:.1f} ms")
if conc_p95 > max_concurrent_p95_ms:
    failures.append(f"Concurrent mixed p95 {conc_p95:.2f} ms exceeded MAX_CONCURRENT_P95_MS={max_concurrent_p95_ms:.1f} ms")

if failures:
    for msg in failures:
        print(f"ERROR: {msg}", file=sys.stderr)
    sys.exit(1)

print("PASS: All packs verified, RSS budget satisfied, and sequential + concurrent p95 latency budgets met.")
PYEOF

# 6. Optional tiered compression profile & unified .perg auto-optimization size comparison
if [[ "${BENCH_COMPARE_PROFILES}" == "1" ]]; then
    REPACK_HELP="$("${PERGAMON_BIN}" repack --help 2>&1 || true)"
    if [[ -n "${REPACK_HELP}" ]] && grep -Fq -- "--no-zdb" <<<"${REPACK_HELP}" && grep -Fq -- "--zdb" <<<"${REPACK_HELP}"; then
        echo "==> Running tiered compression profile comparison (BENCH_COMPARE_PROFILES=1)..."
        COMPARE_DIR="${WORK_DIR}/profile-compare"
        mkdir -p "${COMPARE_DIR}"
        COMPARE_SRC="${PACKS_DIR}/gutenberg-starter.perg"

        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-fast-plain.perg" \
            --profile fast \
            --no-zdb >/dev/null
        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-compact-plain.perg" \
            --profile compact \
            --no-zdb >/dev/null
        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-archive-plain.perg" \
            --profile archive \
            --no-zdb >/dev/null
        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-fast-opt.perg" \
            --profile fast \
            --zdb >/dev/null
        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-compact-opt.perg" \
            --profile compact \
            --zdb >/dev/null
        "${PERGAMON_BIN}" repack \
            --input "${COMPARE_SRC}" \
            --output "${COMPARE_DIR}/gutenberg-archive-opt.perg" \
            --profile archive \
            --zdb >/dev/null

        python3 - \
            "${COMPARE_DIR}/gutenberg-fast-plain.perg" \
            "${COMPARE_DIR}/gutenberg-compact-plain.perg" \
            "${COMPARE_DIR}/gutenberg-archive-plain.perg" \
            "${COMPARE_DIR}/gutenberg-fast-opt.perg" \
            "${COMPARE_DIR}/gutenberg-compact-opt.perg" \
            "${COMPARE_DIR}/gutenberg-archive-opt.perg" <<'PYEOF'
import os
import sys

(
    fast_plain,
    compact_plain,
    archive_plain,
    fast_opt,
    compact_opt,
    archive_opt,
) = sys.argv[1:7]

def fmt_bytes(n: int) -> str:
    if n >= 1024 * 1024:
        return f"{n / (1024 * 1024):.2f} MiB"
    return f"{n / 1024:.1f} KiB"

rows = [
    ("`fast` plain SQLite (`--no-zdb`, baseline)", fast_plain),
    ("`compact` plain SQLite (`--no-zdb`)", compact_plain),
    ("`archive` plain SQLite (`--no-zdb`)", archive_plain),
    ("`fast` auto-optimal `.perg` (Zstd-paged)", fast_opt),
    ("`compact` auto-optimal `.perg` (Zstd-paged)", compact_opt),
    ("`archive` auto-optimal `.perg` (Zstd-paged)", archive_opt),
]

baseline = os.path.getsize(fast_plain)

print()
print("### 3. Tiered Compression Profile Comparison (`gutenberg-starter`)")
print()
print("| Variant | File Size | vs. `fast` plain SQLite |")
print("| --- | ---: | ---: |")
for label, path in rows:
    size = os.path.getsize(path)
    delta_pct = ((size - baseline) / baseline * 100.0) if baseline > 0 else 0.0
    delta_str = "baseline" if path == fast_plain else f"{delta_pct:+.1f}%"
    print(f"| {label} | {fmt_bytes(size)} | {delta_str} |")
print()
PYEOF
    else
        echo "==> Skipping BENCH_COMPARE_PROFILES=1: pergamon binary does not support repack --zdb/--no-zdb."
    fi
fi
