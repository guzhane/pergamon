"use strict";

(function () {
  var GIB = 1073741824;
  var MIB = 1048576;

  /* Embedded fallback catalog so index.html works identically over file:// without CORS */
  var FALLBACK_CATALOG = {
    schema_version: 1,
    catalog_version: "2026.12",
    description:
      "Curated Pergamon Build Your Ark catalog covering all 10 Civilization Pillars, regional OSM vector maps, multilingual packs, and Tier 0-4 offline Library Keeper GGUF models.",
    hardware_profiles: [
      {
        id: "pi-zero-2w",
        name: "Pi Zero 2W",
        profile: "pi-zero",
        arch: "armv7 / aarch64",
        primary_arch: "aarch64",
        ram_gb: 0.5,
        ram_label: "512 MB",
        worker_threads: 1,
        sqlite_cache_kb: 1024,
        block_lru_mb: 2,
        max_open_packs: 6,
        memory_max: "128M",
        max_keeper_tier: 1,
        recommended_keeper_tier: 0,
        recommended_model_id: null,
        is_pi: true,
        summary:
          "Ultra-low power pocket node (~2 W). Best with Tier 0 Pure Index (FTS5 + BM25) or a tight 360M micro-model."
      },
      {
        id: "pi-3",
        name: "Pi 3",
        profile: "pi3",
        arch: "armv7 / aarch64",
        primary_arch: "aarch64",
        ram_gb: 1,
        ram_label: "1 GB",
        worker_threads: 2,
        sqlite_cache_kb: 2048,
        block_lru_mb: 4,
        max_open_packs: 10,
        memory_max: "128M",
        max_keeper_tier: 1,
        recommended_keeper_tier: 1,
        recommended_model_id: "qwen2.5-0.5b",
        is_pi: true,
        summary:
          "Frugal archival workhorse (<64 MB core RSS). Pairs cleanly with Tier 1 Micro Keeper models."
      },
      {
        id: "pi-4",
        name: "Pi 4",
        profile: "pi4",
        arch: "aarch64",
        primary_arch: "aarch64",
        ram_gb: 4,
        ram_label: "4 GB",
        worker_threads: 4,
        sqlite_cache_kb: 8192,
        block_lru_mb: 16,
        max_open_packs: 24,
        memory_max: "256M",
        max_keeper_tier: 2,
        recommended_keeper_tier: 2,
        recommended_model_id: "qwen2.5-3b",
        is_pi: true,
        summary:
          "Balanced household Ark. Supports multi-passage RAG and reliable citations with Tier 2 Compact Keeper."
      },
      {
        id: "pi-5",
        name: "Pi 5",
        profile: "pi5",
        arch: "aarch64",
        primary_arch: "aarch64",
        ram_gb: 8,
        ram_label: "8 GB",
        worker_threads: 4,
        sqlite_cache_kb: 16384,
        block_lru_mb: 32,
        max_open_packs: 32,
        memory_max: "512M",
        max_keeper_tier: 3,
        recommended_keeper_tier: 3,
        recommended_model_id: "qwen2.5-7b",
        is_pi: true,
        summary:
          "Fast ARM64 flagship. Drives Tier 3 Scholar Keeper, hybrid search, and concurrent LAN readers."
      },
      {
        id: "mini-pc",
        name: "Mini PC / Laptop",
        profile: "desktop",
        arch: "x86_64",
        primary_arch: "x86_64",
        ram_gb: 16,
        ram_label: "16 GB",
        worker_threads: 8,
        sqlite_cache_kb: 32768,
        block_lru_mb: 64,
        max_open_packs: 64,
        memory_max: "1G",
        max_keeper_tier: 3,
        recommended_keeper_tier: 3,
        recommended_model_id: "gemma-3-12b",
        is_pi: false,
        summary:
          "High-throughput x86_64 station for classrooms, clinics, and multi-hop Scholar research."
      },
      {
        id: "homelab",
        name: "Homelab Server",
        profile: "desktop",
        arch: "x86_64",
        primary_arch: "x86_64",
        ram_gb: 32,
        ram_label: "32 GB+",
        worker_threads: 8,
        sqlite_cache_kb: 32768,
        block_lru_mb: 64,
        max_open_packs: 64,
        memory_max: "2G",
        max_keeper_tier: 4,
        recommended_keeper_tier: 4,
        recommended_model_id: "qwen2.5-32b",
        is_pi: false,
        summary:
          "Full Archivist Suite: 32B reasoning LLM alongside offline voice, translation, and vision specialists."
      }
    ],
    storage_budgets: [
      {
        gb: 64,
        label: "64 GB",
        tag: "Pocket Ark",
        headroom_gb: 6,
        recommended_preset: "essential-64",
        description:
          "Fits on a single microSD card or rugged thumb drive. Essential survival manuals, medical guides, Simple Wikipedia, and world map."
      },
      {
        gb: 256,
        label: "256 GB",
        tag: "Field Library",
        headroom_gb: 18,
        recommended_preset: "civilization-180",
        description:
          "Complete 10-Pillar civilization text & diagram core, regional high-detail vector maps, and a compact Keeper AI."
      },
      {
        gb: 500,
        label: "500 GB",
        tag: "Community Stronghold",
        headroom_gb: 45,
        recommended_preset: "stronghold-500",
        description:
          "Full civilization corpus with essential botany/medical/repair ID photos, regional maps, and generous local wiki space."
      },
      {
        gb: 1000,
        label: "1 TB",
        tag: "Full Stronghold",
        headroom_gb: 100,
        recommended_preset: "archive-1000",
        description:
          "Comprehensive archive including 480p instructional video packs, multi-region maps, secondary languages, and Scholar AI."
      },
      {
        gb: 2000,
        label: "2 TB+",
        tag: "Master Vault",
        headroom_gb: 200,
        recommended_preset: "archive-1000",
        description:
          "Unconstrained vault for worldwide high-detail maps, full video libraries, multiple languages, 32B AI + specialists, and community uploads."
      }
    ],
    media_tiers: [
      {
        id: "diagrams",
        label: "Diagrams Only",
        short: "Text + SVG & 1-bit schematics",
        description:
          "Maximum compression: strips decorative photo bloat while preserving technical schematics, medical diagrams, star charts, and searchable video transcripts."
      },
      {
        id: "standard",
        label: "+Essential ID Photos",
        short: "+Botany, clinical & repair photos",
        description:
          "Adds compact AVIF/WebP identification photos (edible/poisonous plants, skin & trauma care, iFixit repair steps, key encyclopedia imagery)."
      },
      {
        id: "full",
        label: "+Instructional Video",
        short: "+360p-480p AV1/H.264 video packs",
        description:
          "Adds curated hands-on instructional videos (Khan Academy STEM, medical procedures, welding, carpentry, engine repair) with full-text VTT transcripts."
      }
    ],
    presets: [
      {
        id: "essential-64",
        name: "Essential Survival Core",
        approx_label: "~64 GB",
        storage_budget_gb: 64,
        media_tier: "diagrams",
        regions: ["world-overview"],
        description:
          "Life-critical medical, water/food, pre-industrial craft, electronics, engineering constants, Simple Wikipedia, and world overview map.",
        pack_ids: [
          "hesperian-medical",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "mechanical-field-manuals",
          "nist-pubchem-ephemeris",
          "wikipedia-simple",
          "natural-earth-gazetteer"
        ]
      },
      {
        id: "civilization-180",
        name: "Complete Civilization Core",
        approx_label: "~180 GB",
        storage_budget_gb: 256,
        media_tier: "diagrams",
        regions: ["world-overview", "north-america"],
        description:
          "All 10 Civilization Pillars in ultra-compressed text + diagrams mode, plus regional high-detail OSM maps.",
        pack_ids: [
          "hesperian-medical",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "ifixit-open-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "khan-skills-video",
          "natural-earth-gazetteer"
        ]
      },
      {
        id: "stronghold-500",
        name: "Full 500 GB Stronghold",
        approx_label: "~350 GB",
        storage_budget_gb: 500,
        media_tier: "standard",
        regions: ["world-overview", "north-america"],
        description:
          "All 10 Pillars with essential botany, clinical, and repair ID photos, regional maps, and 45 GB local wiki headroom.",
        pack_ids: [
          "hesperian-medical",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "ifixit-open-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "khan-skills-video",
          "natural-earth-gazetteer"
        ]
      },
      {
        id: "archive-1000",
        name: "Full 1 TB Archive",
        approx_label: "~700 GB",
        storage_budget_gb: 1000,
        media_tier: "full",
        regions: ["world-overview", "north-america", "europe"],
        description:
          "Complete 10-Pillar corpus with full instructional video packs, essential photos, multi-region maps, and 100 GB local headroom.",
        pack_ids: [
          "hesperian-medical",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "ifixit-open-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "khan-skills-video",
          "natural-earth-gazetteer"
        ]
      }
    ],
    pillars: [
      {
        id: 1,
        slug: "medicine",
        title: "Medicine & Health",
        description:
          "First aid, trauma care, infectious disease, midwifery, sanitation, pharmacology, and field botany.",
        packs: [
          {
            id: "hesperian-medical",
            title: "Hesperian Health & Trauma Guides",
            sources:
              "Where There Is No Doctor, Where There Is No Dentist, A Book for Midwives, Community Environmental Health",
            license: "CC-BY-NC-4.0 / Open Education",
            essential: true,
            filename: "hesperian-medical.perg",
            sizes_bytes: {
              diagrams: 966367641,
              standard: 1717986918,
              full: 2576980377
            },
            blake3: {
              diagrams: "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0101",
              standard: "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0102",
              full: "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0103"
            },
            urls: ["https://archive.org/download/pergamon-packs/hesperian-medical.perg"],
            torrent: "https://archive.org/download/pergamon-packs/hesperian-medical.perg.torrent"
          },
          {
            id: "wikimed-who",
            title: "WikiMed, WHO Clinical Guidelines & Pharmacology",
            sources:
              "MDWiki, WHO Essential Medicines & Clinical Care, curated PubMed Central Open Access trauma & infectious disease",
            license: "CC-BY-SA-4.0 / CC-BY-3.0",
            essential: true,
            filename: "wikimed-who.perg",
            sizes_bytes: {
              diagrams: 7301444403,
              standard: 14495514624,
              full: 17179869184
            },
            blake3: {
              diagrams: "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0201",
              standard: "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0202",
              full: "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0203"
            },
            urls: ["https://archive.org/download/pergamon-packs/wikimed-who.perg"],
            torrent: "https://archive.org/download/pergamon-packs/wikimed-who.perg.torrent"
          },
          {
            id: "field-botany-mycology",
            title: "Field Botany, Medicinal Flora & Mycology ID",
            sources:
              "Edible, medicinal, and toxic wild plants & fungi keys with diagnostic morphology plates",
            license: "CC-BY-SA-4.0 / Public Domain",
            essential: true,
            filename: "field-botany-mycology.perg",
            sizes_bytes: {
              diagrams: 1503238553,
              standard: 6227702579,
              full: 7730941132
            },
            blake3: {
              diagrams: "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0301",
              standard: "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0302",
              full: "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0303"
            },
            urls: ["https://archive.org/download/pergamon-packs/field-botany-mycology.perg"],
            torrent: "https://archive.org/download/pergamon-packs/field-botany-mycology.perg.torrent"
          }
        ]
      },
      {
        id: 2,
        slug: "agriculture",
        title: "Water, Food & Agriculture",
        description:
          "Water purification, soil health, crops, seed saving, food preservation, livestock, and foraging.",
        packs: [
          {
            id: "cd3wd-water-ag",
            title: "CD3WD Water, Sanitation & Sustainable Agriculture",
            sources:
              "VITA, ITDG, FAO, and Peace Corps field manuals on wells, biosand filters, irrigation, soil, and animal husbandry",
            license: "Public Domain / Open Educational",
            essential: true,
            filename: "cd3wd-water-ag.perg",
            sizes_bytes: {
              diagrams: 4509715660,
              standard: 8375186227,
              full: 11274289152
            },
            blake3: {
              diagrams: "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0401",
              standard: "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0402",
              full: "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0403"
            },
            urls: ["https://archive.org/download/pergamon-packs/cd3wd-water-ag.perg"],
            torrent: "https://archive.org/download/pergamon-packs/cd3wd-water-ag.perg.torrent"
          },
          {
            id: "usda-preservation",
            title: "USDA Food Preservation, Seed Saving & Orchards",
            sources:
              "USDA Complete Guide to Home Canning, root cellaring, lacto-fermentation, grain storage, and seed saving",
            license: "Public Domain",
            essential: true,
            filename: "usda-preservation.perg",
            sizes_bytes: {
              diagrams: 1932735283,
              standard: 4187593113,
              full: 5798205849
            },
            blake3: {
              diagrams: "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0501",
              standard: "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0502",
              full: "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0503"
            },
            urls: ["https://archive.org/download/pergamon-packs/usda-preservation.perg"],
            torrent: "https://archive.org/download/pergamon-packs/usda-preservation.perg.torrent"
          }
        ]
      },
      {
        id: 3,
        slug: "shelter",
        title: "Shelter, Construction & Craft",
        description:
          "Carpentry, masonry, plumbing, heating, metallurgy, blacksmithing, and textiles.",
        packs: [
          {
            id: "survivor-library-craft",
            title: "Survivor Library Pre-Industrial Craft & Artisan Manuals",
            sources:
              "10,000+ OCR'd 1830-1925 artisan manuals: blacksmithing, foundry, mills, timber framing, masonry, glass, soap, textiles",
            license: "Public Domain",
            essential: true,
            filename: "survivor-library-craft.perg",
            sizes_bytes: {
              diagrams: 8160437862,
              standard: 17716740096,
              full: 22548578304
            },
            blake3: {
              diagrams: "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0601",
              standard: "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0602",
              full: "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0603"
            },
            urls: ["https://archive.org/download/pergamon-packs/survivor-library-craft.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/survivor-library-craft.perg.torrent"
          },
          {
            id: "appropedia-ose",
            title: "Appropedia, Practical Action & Open Source Ecology",
            sources:
              "Appropriate technology blueprints, earthbag & timber shelter, rocket stoves, kilns, and Global Village Construction Set",
            license: "CC-BY-SA-4.0",
            essential: true,
            filename: "appropedia-ose.perg",
            sizes_bytes: {
              diagrams: 3328599654,
              standard: 7301444403,
              full: 9878424780
            },
            blake3: {
              diagrams: "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0701",
              standard: "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0702",
              full: "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0703"
            },
            urls: ["https://archive.org/download/pergamon-packs/appropedia-ose.perg"],
            torrent: "https://archive.org/download/pergamon-packs/appropedia-ose.perg.torrent"
          }
        ]
      },
      {
        id: 4,
        slug: "energy",
        title: "Energy, Electronics & Comms",
        description: "Solar and wind generation, batteries, electronics, amateur radio, and repair.",
        packs: [
          {
            id: "electronics-radio-ref",
            title: "Amateur Radio, Off-Grid Power & Electronics Databooks",
            sources:
              "Open antenna & HF/VHF radio handbooks, solar/battery sizing, 7400-series, transistor & op-amp databooks",
            license: "Public Domain / CC-BY-SA-4.0",
            essential: true,
            filename: "electronics-radio-ref.perg",
            sizes_bytes: {
              diagrams: 3650722201,
              standard: 6657199308,
              full: 9019431321
            },
            blake3: {
              diagrams: "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0801",
              standard: "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0802",
              full: "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0803"
            },
            urls: ["https://archive.org/download/pergamon-packs/electronics-radio-ref.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/electronics-radio-ref.perg.torrent"
          },
          {
            id: "stackexchange-ee-diy",
            title: "Stack Exchange: Electronics, Radio & Practical DIY",
            sources:
              "Electrical Engineering, Amateur Radio, Home Improvement, Gardening, and Sustainable Living Q&A archives",
            license: "CC-BY-SA-4.0",
            essential: false,
            filename: "stackexchange-ee-diy.perg",
            sizes_bytes: {
              diagrams: 6979321856,
              standard: 10093173145,
              full: 11811160064
            },
            blake3: {
              diagrams: "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0901",
              standard: "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0902",
              full: "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0903"
            },
            urls: ["https://archive.org/download/pergamon-packs/stackexchange-ee-diy.perg"],
            torrent: "https://archive.org/download/pergamon-packs/stackexchange-ee-diy.perg.torrent"
          }
        ]
      },
      {
        id: 5,
        slug: "engineering",
        title: "Mechanical & Civil Engineering",
        description: "Hand and machine tools, engines, hydraulics, pumps, structures, and rigging.",
        packs: [
          {
            id: "mechanical-field-manuals",
            title: "Mechanical, Engines, Hydraulics & Civil Field Manuals",
            sources:
              "Public-domain engineering & military field manuals: machine shop, pumps, rigging, bridges, small engines, and steam",
            license: "Public Domain",
            essential: true,
            filename: "mechanical-field-manuals.perg",
            sizes_bytes: {
              diagrams: 5153960755,
              standard: 10200547328,
              full: 13743895347
            },
            blake3: {
              diagrams: "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1001",
              standard: "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1002",
              full: "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1003"
            },
            urls: ["https://archive.org/download/pergamon-packs/mechanical-field-manuals.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/mechanical-field-manuals.perg.torrent"
          },
          {
            id: "ifixit-open-repair",
            title: "Open Hardware & Mechanical Repair Guides",
            sources:
              "Community repair manuals for bicycles, generators, power tools, pumps, laptops, and household appliances",
            license: "CC-BY-NC-SA-3.0 / CC-BY-SA-4.0",
            essential: false,
            filename: "ifixit-open-repair.perg",
            sizes_bytes: {
              diagrams: 3865470566,
              standard: 9556302233,
              full: 12348030976
            },
            blake3: {
              diagrams: "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1101",
              standard: "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1102",
              full: "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1103"
            },
            urls: ["https://archive.org/download/pergamon-packs/ifixit-open-repair.perg"],
            torrent: "https://archive.org/download/pergamon-packs/ifixit-open-repair.perg.torrent"
          }
        ]
      },
      {
        id: 6,
        slug: "science",
        title: "Pure & Applied Sciences",
        description: "Mathematics, physics, chemistry, biology, earth science, and astronomy.",
        packs: [
          {
            id: "openstax-libretexts-stem",
            title: "OpenStax, LibreTexts & MIT OCW Science Core",
            sources:
              "University & high-school STEM textbooks, problem sets, CK-12, PhET HTML5 simulations, and foundational arXiv papers",
            license: "CC-BY-4.0 / CC-BY-NC-SA",
            essential: false,
            filename: "openstax-libretexts-stem.perg",
            sizes_bytes: {
              diagrams: 12025908428,
              standard: 17609365913,
              full: 22011707392
            },
            blake3: {
              diagrams: "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1201",
              standard: "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1202",
              full: "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1203"
            },
            urls: ["https://archive.org/download/pergamon-packs/openstax-libretexts-stem.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/openstax-libretexts-stem.perg.torrent"
          },
          {
            id: "nist-pubchem-ephemeris",
            title: "NIST Constants, Steam Tables, PubChem & Star Ephemeris",
            sources:
              "NIST physical constants, thermodynamic tables, PubChem core hazards & syntheses, and celestial navigation star charts",
            license: "Public Domain",
            essential: true,
            filename: "nist-pubchem-ephemeris.perg",
            sizes_bytes: {
              diagrams: 3113851289,
              standard: 4080218931,
              full: 4509715660
            },
            blake3: {
              diagrams: "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1301",
              standard: "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1302",
              full: "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1303"
            },
            urls: ["https://archive.org/download/pergamon-packs/nist-pubchem-ephemeris.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/nist-pubchem-ephemeris.perg.torrent"
          }
        ]
      },
      {
        id: 7,
        slug: "computing",
        title: "Computing & Software Bootstraps",
        description: "Operating systems, compilers, networking protocols, and hardware architectures.",
        packs: [
          {
            id: "bootstrap-os-compilers",
            title: "Collapse OS, Linux, GCC/LLVM/Rustc & POSIX Bootstrap Vault",
            sources:
              "Collapse OS, Dusk OS, Linux LTS, GCC/LLVM/Rustc/Musl/BusyBox/SQLite/Git sources, man pages, IETF RFCs, ARM/x86/RISC-V ISAs",
            license: "GPL / MIT / Apache-2.0 / Public Domain",
            essential: false,
            filename: "bootstrap-os-compilers.perg",
            sizes_bytes: {
              diagrams: 10522669875,
              standard: 11166914969,
              full: 12025908428
            },
            blake3: {
              diagrams: "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1401",
              standard: "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1402",
              full: "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1403"
            },
            urls: ["https://archive.org/download/pergamon-packs/bootstrap-os-compilers.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/bootstrap-os-compilers.perg.torrent"
          },
          {
            id: "stackoverflow-unix-qa",
            title: "Stack Overflow, Server Fault & Unix/Linux Curated Q&A",
            sources:
              "Curated systems programming, C/Rust/Python, networking, SQL, and Linux administration answers",
            license: "CC-BY-SA-4.0",
            essential: false,
            filename: "stackoverflow-unix-qa.perg",
            sizes_bytes: {
              diagrams: 14495514624,
              standard: 16106127360,
              full: 16965120819
            },
            blake3: {
              diagrams: "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1501",
              standard: "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1502",
              full: "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1503"
            },
            urls: ["https://archive.org/download/pergamon-packs/stackoverflow-unix-qa.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/stackoverflow-unix-qa.perg.torrent"
          }
        ]
      },
      {
        id: 8,
        slug: "culture",
        title: "Literature, History, Law & Languages",
        description: "Literature, world history, law and governance, philosophy, languages, and music.",
        packs: [
          {
            id: "gutenberg-standard-ebooks",
            title: "Project Gutenberg & Standard Ebooks World Library",
            sources:
              "70,000+ classic books, world philosophy, history, sacred texts, constitutions, and foundational legal codes",
            license: "Public Domain",
            essential: false,
            filename: "gutenberg-standard-ebooks.perg",
            sizes_bytes: {
              diagrams: 13314398617,
              standard: 19542101196,
              full: 24159191040
            },
            blake3: {
              diagrams: "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1601",
              standard: "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1602",
              full: "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1603"
            },
            urls: ["https://archive.org/download/pergamon-packs/gutenberg-standard-ebooks.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/gutenberg-standard-ebooks.perg.torrent"
          },
          {
            id: "wiktionary-fsi-music",
            title: "Wiktionary, FSI Language Courses & Sheet Music",
            sources:
              "Multilingual Wiktionary lexicons, Foreign Service Institute language primers, Mutopia/IMSLP MusicXML & SVG scores",
            license: "CC-BY-SA-4.0 / Public Domain",
            essential: false,
            filename: "wiktionary-fsi-music.perg",
            sizes_bytes: {
              diagrams: 4939212390,
              standard: 8053063680,
              full: 12670153523
            },
            blake3: {
              diagrams: "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1701",
              standard: "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1702",
              full: "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1703"
            },
            urls: ["https://archive.org/download/pergamon-packs/wiktionary-fsi-music.perg"],
            torrent: "https://archive.org/download/pergamon-packs/wiktionary-fsi-music.perg.torrent"
          }
        ]
      },
      {
        id: 9,
        slug: "education",
        title: "Education & Teaching",
        description: "Textbooks, curricula, pedagogy, and general reference works.",
        packs: [
          {
            id: "wikipedia-simple",
            title: "Simple English Wikipedia & Pocket Reference",
            sources:
              "Simple English Wikipedia distilled for rapid reading, youth education, and 64 GB Pocket Arks",
            license: "CC-BY-SA-4.0",
            essential: true,
            filename: "wikipedia-simple.perg",
            sizes_bytes: {
              diagrams: 2791728742,
              standard: 5798205849,
              full: 8375186227
            },
            blake3: {
              diagrams: "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1801",
              standard: "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1802",
              full: "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1803"
            },
            urls: ["https://archive.org/download/pergamon-packs/wikipedia-simple.perg"],
            torrent: "https://archive.org/download/pergamon-packs/wikipedia-simple.perg.torrent"
          },
          {
            id: "wikipedia-full",
            title: "Full Wikipedia, Wikibooks, Wikiversity & Wikivoyage",
            sources:
              "Complete English Wikipedia + sister Wikimedia reference projects in topic-sorted solid Zstd blocks",
            license: "CC-BY-SA-4.0",
            essential: false,
            filename: "wikipedia-full.perg",
            sizes_bytes: {
              diagrams: 23085449216,
              standard: 62277025792,
              full: 79456894976
            },
            blake3: {
              diagrams: "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1901",
              standard: "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1902",
              full: "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1903"
            },
            urls: ["https://archive.org/download/pergamon-packs/wikipedia-full.perg"],
            torrent: "https://archive.org/download/pergamon-packs/wikipedia-full.perg.torrent"
          },
          {
            id: "khan-skills-video",
            title: "Curated Instructional Video & Searchable Transcripts",
            sources:
              "Khan Academy STEM, hands-on clinical procedures, welding, carpentry, engine repair & farming (VTT transcripts in diagrams; 480p AV1/H.264 video in full)",
            license: "CC-BY-NC-SA-3.0 / CC-BY-4.0",
            essential: false,
            filename: "khan-skills-video.perg",
            sizes_bytes: {
              diagrams: 644245094,
              standard: 4080218931,
              full: 198642237440
            },
            blake3: {
              diagrams: "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2001",
              standard: "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2002",
              full: "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2003"
            },
            urls: ["https://archive.org/download/pergamon-packs/khan-skills-video.perg"],
            torrent: "https://archive.org/download/pergamon-packs/khan-skills-video.perg.torrent"
          }
        ]
      },
      {
        id: 10,
        slug: "local",
        title: "Local & Community",
        description: "Offline maps, local field notes, community wikis, and personal uploads.",
        packs: [
          {
            id: "natural-earth-gazetteer",
            title: "Natural Earth Gazetteer & Emergency Field Sheets",
            sources:
              "Global offline place gazetteer, elevation lookup, printable survival checklists, and local community wiki templates",
            license: "Public Domain / ODbL-1.0",
            essential: true,
            filename: "natural-earth-gazetteer.perg",
            sizes_bytes: {
              diagrams: 2040109465,
              standard: 3650722201,
              full: 5153960755
            },
            blake3: {
              diagrams: "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2101",
              standard: "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2102",
              full: "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2103"
            },
            urls: ["https://archive.org/download/pergamon-packs/natural-earth-gazetteer.perg"],
            torrent:
              "https://archive.org/download/pergamon-packs/natural-earth-gazetteer.perg.torrent"
          }
        ]
      }
    ],
    regions: [
      {
        id: "world-overview",
        name: "World Overview Atlas",
        detail: "Zoom 0-10 global vector tiles, major highways, hydrography & coastlines",
        license: "ODbL-1.0",
        filename: "osm-world-overview.perg-map",
        size_bytes: 4080218931,
        blake3: "6f3019e40c3728fda1e65947fb2d3c2345678901defabc2345678901defa3001",
        urls: ["https://archive.org/download/pergamon-maps/osm-world-overview.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-world-overview.perg-map.torrent"
      },
      {
        id: "north-america",
        name: "North America",
        detail: "Zoom 0-14 streets, trails, water sources, hospitals & topographic contours",
        license: "ODbL-1.0",
        filename: "osm-north-america.perg-map",
        size_bytes: 17716740096,
        blake3: "70312af51d48390eb2f76a580c3e4d3456789012efabcd3456789012efab3101",
        urls: ["https://archive.org/download/pergamon-maps/osm-north-america.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-north-america.perg-map.torrent"
      },
      {
        id: "europe",
        name: "Europe",
        detail: "Zoom 0-14 roads, rail, rural footpaths, waterways & elevation contours",
        license: "ODbL-1.0",
        filename: "osm-europe.perg-map",
        size_bytes: 19542101196,
        blake3: "81323b062e594a1fc3087b691d4f5e4567890123fabcde4567890123fabc3201",
        urls: ["https://archive.org/download/pergamon-maps/osm-europe.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-europe.perg-map.torrent"
      },
      {
        id: "asia",
        name: "Asia",
        detail: "Zoom 0-14 settlements, transit corridors, rivers & mountain topography",
        license: "ODbL-1.0",
        filename: "osm-asia.perg-map",
        size_bytes: 21260088115,
        blake3: "92334c173f6a5b20d4198c7a2e506f5678901234abcdef5678901234abcd3301",
        urls: ["https://archive.org/download/pergamon-maps/osm-asia.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-asia.perg-map.torrent"
      },
      {
        id: "africa",
        name: "Africa",
        detail: "Zoom 0-14 towns, rural roads, wells, clinics & elevation contours",
        license: "ODbL-1.0",
        filename: "osm-africa.perg-map",
        size_bytes: 7945689497,
        blake3: "a3345d28407b6c31e52a9d8b3f61706789012345bcdefa6789012345bcde3401",
        urls: ["https://archive.org/download/pergamon-maps/osm-africa.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-africa.perg-map.torrent"
      },
      {
        id: "south-america",
        name: "South America",
        detail: "Zoom 0-14 cities, regional tracks, river basins & Andean contours",
        license: "ODbL-1.0",
        filename: "osm-south-america.perg-map",
        size_bytes: 6657199308,
        blake3: "b4356e39518c7d42f63bae9c4072817890123456cdefab7890123456cdef3501",
        urls: ["https://archive.org/download/pergamon-maps/osm-south-america.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-south-america.perg-map.torrent"
      },
      {
        id: "oceania",
        name: "Oceania",
        detail: "Zoom 0-14 Australia, New Zealand, Pacific islands, reefs & contours",
        license: "ODbL-1.0",
        filename: "osm-oceania.perg-map",
        size_bytes: 3328599654,
        blake3: "c5367f4a629d8e53074cbfad5183928901234567defabc8901234567defa3601",
        urls: ["https://archive.org/download/pergamon-maps/osm-oceania.perg-map"],
        torrent: "https://archive.org/download/pergamon-maps/osm-oceania.perg-map.torrent"
      }
    ],
    languages: [
      {
        code: "en",
        name: "English",
        native: "English",
        included_in_base: true,
        pack: null
      },
      {
        code: "es",
        name: "Spanish",
        native: "Español",
        included_in_base: false,
        pack: {
          id: "lang-core-es",
          filename: "pergamon-core-es.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 9126805504,
            standard: 15247133900,
            full: 20937965568
          },
          blake3: {
            diagrams: "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4001",
            standard: "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4002",
            full: "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4003"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-es.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-es.perg.torrent"
        }
      },
      {
        code: "fr",
        name: "French",
        native: "Français",
        included_in_base: false,
        pack: {
          id: "lang-core-fr",
          filename: "pergamon-core-fr.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 8804682956,
            standard: 14602888806,
            full: 19864223744
          },
          blake3: {
            diagrams: "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4101",
            standard: "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4102",
            full: "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4103"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-fr.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-fr.perg.torrent"
        }
      },
      {
        code: "de",
        name: "German",
        native: "Deutsch",
        included_in_base: false,
        pack: {
          id: "lang-core-de",
          filename: "pergamon-core-de.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 9448928051,
            standard: 15676630630,
            full: 21260088115
          },
          blake3: {
            diagrams: "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4201",
            standard: "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4202",
            full: "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4203"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-de.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-de.perg.torrent"
        }
      },
      {
        code: "pt",
        name: "Portuguese",
        native: "Português",
        included_in_base: false,
        pack: {
          id: "lang-core-pt",
          filename: "pergamon-core-pt.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 6120328396,
            standard: 10307921510,
            full: 14173392076
          },
          blake3: {
            diagrams: "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4301",
            standard: "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4302",
            full: "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4303"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-pt.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-pt.perg.torrent"
        }
      },
      {
        code: "ar",
        name: "Arabic",
        native: "العربية",
        included_in_base: false,
        pack: {
          id: "lang-core-ar",
          filename: "pergamon-core-ar.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 5583457484,
            standard: 9341553868,
            full: 12884901888
          },
          blake3: {
            diagrams: "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4401",
            standard: "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4402",
            full: "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4403"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-ar.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-ar.perg.torrent"
        }
      },
      {
        code: "zh",
        name: "Chinese",
        native: "中文",
        included_in_base: false,
        pack: {
          id: "lang-core-zh",
          filename: "pergamon-core-zh.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 7516192768,
            standard: 12455405158,
            full: 16857746636
          },
          blake3: {
            diagrams: "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4501",
            standard: "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4502",
            full: "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4503"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-zh.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-zh.perg.torrent"
        }
      },
      {
        code: "hi",
        name: "Hindi",
        native: "हिन्दी",
        included_in_base: false,
        pack: {
          id: "lang-core-hi",
          filename: "pergamon-core-hi.perg",
          license: "CC-BY-SA-4.0",
          sizes_bytes: {
            diagrams: 4080218931,
            standard: 6979321856,
            full: 9663676416
          },
          blake3: {
            diagrams: "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4601",
            standard: "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4602",
            full: "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4603"
          },
          urls: ["https://archive.org/download/pergamon-packs/pergamon-core-hi.perg"],
          torrent: "https://archive.org/download/pergamon-packs/pergamon-core-hi.perg.torrent"
        }
      }
    ],
    keeper_models: [
      {
        id: "none",
        name: "Tier 0: Pure Index (No AI)",
        tier: "tier0",
        tier_num: 0,
        tier_label: "Tier 0 — Pure Index",
        quant: "Deterministic FTS5 + BM25",
        ram_label: "0 MB AI",
        min_ram_gb: 0.5,
        tok_s: "Instant",
        capability:
          "Zero AI overhead. Full unified search, 10-Pillar taxonomy, maps, study notes, and local wiki on any hardware.",
        license: "AGPL-3.0",
        filename: null,
        size_bytes: 0,
        blake3: null,
        urls: [],
        torrent: null
      },
      {
        id: "smollm2-360m",
        name: "SmolLM2-360M",
        tier: "tier1",
        tier_num: 1,
        tier_label: "Tier 1 — Micro Keeper",
        quant: "Q4_K_M",
        ram_label: "~380 MB RAM",
        min_ram_gb: 0.5,
        tok_s: "~7-11 tok/s (Pi 3)",
        capability:
          "Ultra-light query expansion, short paragraph summaries, and single-excerpt Q&A (512-1024 ctx).",
        license: "Apache-2.0",
        filename: "smollm2-360m-instruct-q4_k_m.gguf",
        size_bytes: 284164096,
        blake3: "4d50f7c2ea1506db8fc43725d90b1a6789012345fabcde6789012345fabc5001",
        urls: [
          "https://archive.org/download/pergamon-models/smollm2-360m-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/smollm2-360m-instruct-q4_k_m.gguf.torrent"
      },
      {
        id: "qwen2.5-0.5b",
        name: "Qwen2.5-0.5B",
        tier: "tier1",
        tier_num: 1,
        tier_label: "Tier 1 — Micro Keeper",
        quant: "Q4_K_M",
        ram_label: "~480 MB RAM",
        min_ram_gb: 1,
        tok_s: "~5-8 tok/s (Pi 3)",
        capability:
          "Strong instruction following for 1 GB boards: grounded 1-passage Q&A, keyword extraction, and citation links.",
        license: "Apache-2.0",
        filename: "qwen2.5-0.5b-instruct-q4_k_m.gguf",
        size_bytes: 438304768,
        blake3: "5e5108d3fb2617ec90d54836ea1c2b7890123456abcdef7890123456abcd5101",
        urls: [
          "https://archive.org/download/pergamon-models/qwen2.5-0.5b-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/qwen2.5-0.5b-instruct-q4_k_m.gguf.torrent"
      },
      {
        id: "llama-3.2-1b",
        name: "Llama-3.2-1B",
        tier: "tier2",
        tier_num: 2,
        tier_label: "Tier 2 — Compact Keeper",
        quant: "Q4_K_M",
        ram_label: "~1.2 GB RAM",
        min_ram_gb: 4,
        tok_s: "~12-18 tok/s (Pi 4)",
        capability:
          "Fast multi-passage synthesis across 3 retrieved excerpts with concise inline citations.",
        license: "Llama 3.2 Community License",
        filename: "llama-3.2-1b-instruct-q4_k_m.gguf",
        size_bytes: 847249408,
        blake3: "6f5219e40c3728fda1e65947fb2d3c8901234567bcdefa8901234567bcde5201",
        urls: [
          "https://archive.org/download/pergamon-models/llama-3.2-1b-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/llama-3.2-1b-instruct-q4_k_m.gguf.torrent"
      },
      {
        id: "qwen2.5-3b",
        name: "Qwen2.5-3B",
        tier: "tier2",
        tier_num: 2,
        tier_label: "Tier 2 — Compact Keeper",
        quant: "Q4_K_M",
        ram_label: "~2.4 GB RAM",
        min_ram_gb: 4,
        tok_s: "~7-12 tok/s (Pi 4)",
        capability:
          "Step-by-step repair and clinical manual walkthroughs grounded across 3-5 passages with strict citations.",
        license: "Qwen Research / Apache-2.0",
        filename: "qwen2.5-3b-instruct-q4_k_m.gguf",
        size_bytes: 2126008811,
        blake3: "70532af51d48390eb2f76a580c3e4d9012345678cdefab9012345678cdef5301",
        urls: [
          "https://archive.org/download/pergamon-models/qwen2.5-3b-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/qwen2.5-3b-instruct-q4_k_m.gguf.torrent"
      },
      {
        id: "qwen2.5-7b",
        name: "Qwen2.5-7B",
        tier: "tier3",
        tier_num: 3,
        tier_label: "Tier 3 — Scholar Keeper",
        quant: "Q4_K_M",
        ram_label: "~5.8 GB RAM",
        min_ram_gb: 8,
        tok_s: "~8-14 tok/s (Pi 5) / 25+ tok/s (PC)",
        capability:
          "Deep research librarian: multi-hop cross-pack synthesis, STEM tutoring, and drafting local community wiki pages.",
        license: "Apache-2.0",
        filename: "qwen2.5-7b-instruct-q4_k_m.gguf",
        size_bytes: 5025111736,
        blake3: "81543b062e594a1fc3087b691d4f5e0123456789defabc0123456789defa5401",
        urls: [
          "https://archive.org/download/pergamon-models/qwen2.5-7b-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/qwen2.5-7b-instruct-q4_k_m.gguf.torrent"
      },
      {
        id: "gemma-3-12b",
        name: "Gemma-3-12B",
        tier: "tier3",
        tier_num: 3,
        tier_label: "Tier 3 — Scholar Keeper",
        quant: "Q4_K_M",
        ram_label: "~9.2 GB RAM",
        min_ram_gb: 16,
        tok_s: "~14-28 tok/s (Mini PC)",
        capability:
          "High-accuracy long-context RAG across medical, engineering, and historical packs with strong reasoning.",
        license: "Gemma Terms of Use",
        filename: "gemma-3-12b-it-q4_k_m.gguf",
        size_bytes: 7838315315,
        blake3: "92554c173f6a5b20d4198c7a2e506f1234567890efabcd1234567890efab5501",
        urls: [
          "https://archive.org/download/pergamon-models/gemma-3-12b-it-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/gemma-3-12b-it-q4_k_m.gguf.torrent"
      },
      {
        id: "qwen2.5-32b",
        name: "Qwen2.5-32B",
        tier: "tier4",
        tier_num: 4,
        tier_label: "Tier 4 — Archivist Suite",
        quant: "Q4_K_M",
        ram_label: "~22.5 GB RAM",
        min_ram_gb: 32,
        tok_s: "~18-45 tok/s (Homelab / GPU)",
        capability:
          "Full archival research station: complex multi-book synthesis, code bootstrapping, and deep technical verification.",
        license: "Apache-2.0",
        filename: "qwen2.5-32b-instruct-q4_k_m.gguf",
        size_bytes: 21313775206,
        blake3: "a3565d28407b6c31e52a9d8b3f61702345678901fabcde2345678901fabc5601",
        urls: [
          "https://archive.org/download/pergamon-models/qwen2.5-32b-instruct-q4_k_m.gguf"
        ],
        torrent:
          "https://archive.org/download/pergamon-models/qwen2.5-32b-instruct-q4_k_m.gguf.torrent"
      }
    ],
    keeper_specialists: [
      {
        id: "whisper-base",
        name: "Whisper-base",
        role: "Offline Voice Search & Audio Transcription",
        ram_label: "~350 MB RAM",
        min_ram_gb: 4,
        tok_s: "Real-time (CPU)",
        license: "MIT",
        filename: "ggml-whisper-base.bin",
        size_bytes: 155189248,
        blake3: "b4606e39518c7d42f63bae9c4072813456789012abcdef3456789012abcd6001",
        urls: ["https://archive.org/download/pergamon-models/ggml-whisper-base.bin"],
        torrent: "https://archive.org/download/pergamon-models/ggml-whisper-base.bin.torrent"
      },
      {
        id: "opus-mt",
        name: "Opus-MT",
        role: "Offline Pack & Passage Translation",
        ram_label: "~900 MB RAM",
        min_ram_gb: 4,
        tok_s: "~40+ tok/s (CPU)",
        license: "CC-BY-4.0 / MIT",
        filename: "opus-mt-multi-q8_0.gguf",
        size_bytes: 650117120,
        blake3: "c5617f4a629d8e53074cbfad5183924567890123bcdefa4567890123bcde6101",
        urls: ["https://archive.org/download/pergamon-models/opus-mt-multi-q8_0.gguf"],
        torrent: "https://archive.org/download/pergamon-models/opus-mt-multi-q8_0.gguf.torrent"
      },
      {
        id: "moondream-vision",
        name: "Moondream-Vision",
        role: "Plant, Rash & Schematic Photo Identification",
        ram_label: "~2.2 GB RAM",
        min_ram_gb: 8,
        tok_s: "~4-12 tok/s",
        license: "Apache-2.0",
        filename: "moondream2-vision-q4_k_m.gguf",
        size_bytes: 1524713390,
        blake3: "d662805b73ae9f64185dc0be6294a35678901234cdefab5678901234cdef6201",
        urls: ["https://archive.org/download/pergamon-models/moondream2-vision-q4_k_m.gguf"],
        torrent: "https://archive.org/download/pergamon-models/moondream2-vision-q4_k_m.gguf.torrent"
      }
    ]
  };

  var catalog = FALLBACK_CATALOG;
  var state = createDefaultState(catalog);
  var toastTimer = null;

  function createDefaultState(cat) {
    var allPackIds = [];
    cat.pillars.forEach(function (pillar) {
      pillar.packs.forEach(function (pack) {
        allPackIds.push(pack.id);
      });
    });

    return {
      activeStep: 1,
      activeOutputTab: "manifest",
      hardwareId: "pi-3",
      storageBudgetGb: 500,
      mediaTier: "diagrams",
      activePresetId: null,
      selectedPackIds: new Set(allPackIds),
      selectedRegions: new Set(["north-america"]),
      primaryLang: "en",
      selectedLanguages: new Set(["en"]),
      keeperModelId: "qwen2.5-0.5b",
      selectedSpecialists: new Set(),
      fitHardwareOnly: false,
      serverPort: 8080,
      destPath: "/mnt/pergamon-drive",
      hostname: "pergamon",
      keeperEndpoint: "http://127.0.0.1:8081",
      enableKiosk: false,
      enableHotspot: true
    };
  }

  /* ========================================================================
     STRICT XSS-SAFE DOM HELPERS (ZERO innerHTML)
     ======================================================================== */
  function clearNode(node) {
    while (node.firstChild) {
      node.removeChild(node.firstChild);
    }
  }

  function el(tag, attrs, children) {
    var node = document.createElement(tag);
    if (attrs) {
      Object.keys(attrs).forEach(function (key) {
        var val = attrs[key];
        if (val === null || val === undefined || val === false) {
          return;
        }
        if (key === "className") {
          node.className = val;
        } else if (key === "text") {
          node.textContent = String(val);
        } else if (key === "checked") {
          node.checked = Boolean(val);
        } else if (key === "disabled") {
          node.disabled = Boolean(val);
        } else if (key === "value") {
          node.value = String(val);
        } else if (key.indexOf("on") === 0 && typeof val === "function") {
          node.addEventListener(key.slice(2).toLowerCase(), val);
        } else {
          node.setAttribute(key, val === true ? "" : String(val));
        }
      });
    }
    if (children !== undefined && children !== null) {
      var list = Array.isArray(children) ? children : [children];
      list.forEach(function (child) {
        if (child === null || child === undefined || child === false) {
          return;
        }
        if (typeof child === "string" || typeof child === "number") {
          node.appendChild(document.createTextNode(String(child)));
        } else {
          node.appendChild(child);
        }
      });
    }
    return node;
  }

  /* ========================================================================
     FORMATTING & LOOKUP HELPERS
     ======================================================================== */
  function formatBytes(bytes) {
    if (!bytes || bytes <= 0) {
      return "0 GB";
    }
    if (bytes >= GIB) {
      var gb = bytes / GIB;
      if (gb >= 1000) {
        return (gb / 1000).toFixed(2) + " TB";
      }
      return (gb >= 100 ? gb.toFixed(0) : gb.toFixed(1)) + " GB";
    }
    var mb = bytes / MIB;
    return Math.round(mb) + " MB";
  }

  function formatBudgetLabel(gb) {
    if (gb >= 1000) {
      return (gb / 1000).toFixed(gb % 1000 === 0 ? 0 : 1) + " TB";
    }
    return gb + " GB";
  }

  function getSelectedHardware() {
    for (var i = 0; i < catalog.hardware_profiles.length; i++) {
      if (catalog.hardware_profiles[i].id === state.hardwareId) {
        return catalog.hardware_profiles[i];
      }
    }
    return catalog.hardware_profiles[1];
  }

  function getSelectedBudget() {
    for (var i = 0; i < catalog.storage_budgets.length; i++) {
      if (catalog.storage_budgets[i].gb === state.storageBudgetGb) {
        return catalog.storage_budgets[i];
      }
    }
    return catalog.storage_budgets[2];
  }

  function getSelectedModel() {
    for (var i = 0; i < catalog.keeper_models.length; i++) {
      if (catalog.keeper_models[i].id === state.keeperModelId) {
        return catalog.keeper_models[i];
      }
    }
    return catalog.keeper_models[0];
  }

  function getOrderedLanguages() {
    var result = [state.primaryLang];
    catalog.languages.forEach(function (lang) {
      if (state.selectedLanguages.has(lang.code) && lang.code !== state.primaryLang) {
        result.push(lang.code);
      }
    });
    return result;
  }

  function getOrderedRegions() {
    var result = [];
    catalog.regions.forEach(function (reg) {
      if (state.selectedRegions.has(reg.id)) {
        result.push(reg.id);
      }
    });
    return result;
  }

  function sanitizePort(raw) {
    var n = parseInt(raw, 10);
    if (isNaN(n) || n < 80 || n > 65535) {
      return 8080;
    }
    return n;
  }

  function sanitizeHostname(raw) {
    var cleaned = String(raw || "pergamon")
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9-]/g, "-")
      .replace(/^-+|-+$/g, "");
    return cleaned || "pergamon";
  }

  function sanitizeDestPath(raw) {
    var cleaned = String(raw || "/mnt/pergamon-drive")
      .trim()
      .replace(/[\r\n\0]/g, "");
    return cleaned || "/mnt/pergamon-drive";
  }

  function sanitizeEndpoint(raw) {
    var cleaned = String(raw || "http://127.0.0.1:8081")
      .trim()
      .replace(/[\r\n\0]/g, "");
    return cleaned || "http://127.0.0.1:8081";
  }

  function computeUsage() {
    var packsBytes = 0;
    var mapsBytes = 0;
    var aiBytes = 0;
    var packFiles = [];
    var mapFiles = [];
    var modelFiles = [];
    var tier = state.mediaTier;

    catalog.pillars.forEach(function (pillar) {
      pillar.packs.forEach(function (pack) {
        if (state.selectedPackIds.has(pack.id)) {
          var sz = pack.sizes_bytes[tier] || pack.sizes_bytes.diagrams;
          packsBytes += sz;
          packFiles.push({
            id: pack.id,
            kind: "pack",
            filename: pack.filename,
            size_bytes: sz,
            blake3: pack.blake3[tier] || pack.blake3.diagrams,
            urls: pack.urls,
            torrent: pack.torrent
          });
        }
      });
    });

    getOrderedLanguages().forEach(function (code) {
      for (var i = 0; i < catalog.languages.length; i++) {
        var lang = catalog.languages[i];
        if (lang.code === code && lang.pack) {
          var lsz = lang.pack.sizes_bytes[tier] || lang.pack.sizes_bytes.diagrams;
          packsBytes += lsz;
          packFiles.push({
            id: lang.pack.id,
            kind: "pack",
            filename: lang.pack.filename,
            size_bytes: lsz,
            blake3: lang.pack.blake3[tier] || lang.pack.blake3.diagrams,
            urls: lang.pack.urls,
            torrent: lang.pack.torrent
          });
        }
      }
    });

    catalog.regions.forEach(function (reg) {
      if (state.selectedRegions.has(reg.id)) {
        mapsBytes += reg.size_bytes;
        mapFiles.push({
          id: "osm-" + reg.id,
          kind: "map",
          filename: reg.filename,
          size_bytes: reg.size_bytes,
          blake3: reg.blake3,
          urls: reg.urls,
          torrent: reg.torrent
        });
      }
    });

    var model = getSelectedModel();
    if (model && model.filename) {
      aiBytes += model.size_bytes;
      modelFiles.push({
        id: model.id,
        kind: "model",
        filename: model.filename,
        size_bytes: model.size_bytes,
        blake3: model.blake3,
        urls: model.urls,
        torrent: model.torrent
      });
    }

    catalog.keeper_specialists.forEach(function (spec) {
      if (state.selectedSpecialists.has(spec.id)) {
        aiBytes += spec.size_bytes;
        modelFiles.push({
          id: spec.id,
          kind: "model",
          filename: spec.filename,
          size_bytes: spec.size_bytes,
          blake3: spec.blake3,
          urls: spec.urls,
          torrent: spec.torrent
        });
      }
    });

    var budgetObj = getSelectedBudget();
    var headroomBytes = budgetObj.headroom_gb * GIB;
    var budgetBytes = budgetObj.gb * GIB;
    var downloadBytes = packsBytes + mapsBytes + aiBytes;
    var totalBytes = downloadBytes + headroomBytes;
    var overBytes = Math.max(0, totalBytes - budgetBytes);

    return {
      packsBytes: packsBytes,
      mapsBytes: mapsBytes,
      aiBytes: aiBytes,
      headroomBytes: headroomBytes,
      downloadBytes: downloadBytes,
      totalBytes: totalBytes,
      budgetBytes: budgetBytes,
      overBytes: overBytes,
      isOverBudget: totalBytes > budgetBytes,
      packFiles: packFiles,
      mapFiles: mapFiles,
      modelFiles: modelFiles,
      allFiles: packFiles.concat(mapFiles, modelFiles)
    };
  }

  /* ========================================================================
     TOML & CLOUD-INIT GENERATORS
     ======================================================================== */
  function tomlString(val) {
    return (
      '"' +
      String(val)
        .replace(/\\/g, "\\\\")
        .replace(/"/g, '\\"')
        .replace(/\n/g, "\\n")
        .replace(/\r/g, "\\r")
        .replace(/\t/g, "\\t") +
      '"'
    );
  }

  function tomlStringArray(arr) {
    return (
      "[" +
      arr
        .map(function (item) {
          return tomlString(item);
        })
        .join(", ") +
      "]"
    );
  }

  function generateManifestToml(usage) {
    var hw = getSelectedHardware();
    var model = getSelectedModel();
    var langs = getOrderedLanguages();
    var regs = getOrderedRegions();
    var keeperEnabled = Boolean(model && model.filename);
    var endpoint = sanitizeEndpoint(state.keeperEndpoint);
    var lines = [];

    lines.push("# Pergamon Ark Manifest — generated by Build Your Ark");
    lines.push("# Target hardware: " + hw.name + " (" + hw.arch + ", " + hw.ram_label + ")");
    lines.push("# Run: pergamon-get --manifest ark-manifest.toml --dest " + sanitizeDestPath(state.destPath));
    lines.push("");
    lines.push("manifest_version = 1");
    lines.push("profile = " + tomlString(hw.profile));
    lines.push("storage_budget_gb = " + state.storageBudgetGb);
    lines.push("media_tier = " + tomlString(state.mediaTier));
    lines.push("languages = " + tomlStringArray(langs));
    lines.push("regions = " + tomlStringArray(regs));
    lines.push("");
    lines.push("[keeper]");
    lines.push("enabled = " + (keeperEnabled ? "true" : "false"));
    lines.push("tier = " + tomlString(model ? model.tier : "tier0"));
    if (keeperEnabled) {
      lines.push("endpoint = " + tomlString(endpoint));
      lines.push("model = " + tomlString(model.filename));
    }
    if (state.selectedSpecialists.size > 0) {
      var specNames = [];
      catalog.keeper_specialists.forEach(function (spec) {
        if (state.selectedSpecialists.has(spec.id)) {
          specNames.push(spec.name);
        }
      });
      lines.push("# Optional Tier 4 specialists included in [[files]]: " + specNames.join(", "));
    }

    if (usage.allFiles.length === 0) {
      lines.push("");
      lines.push("# No packs, maps, or models selected yet.");
    } else {
      usage.allFiles.forEach(function (file) {
        lines.push("");
        lines.push("[[files]]");
        lines.push("id = " + tomlString(file.id));
        lines.push("kind = " + tomlString(file.kind));
        lines.push("filename = " + tomlString(file.filename));
        lines.push("size_bytes = " + file.size_bytes);
        lines.push("blake3 = " + tomlString(file.blake3));
        lines.push("urls = " + tomlStringArray(file.urls));
        lines.push("torrent = " + tomlString(file.torrent));
      });
    }

    return lines.join("\n") + "\n";
  }

  function yamlSingleQuote(val) {
    return "'" + String(val).replace(/[\r\n\0]/g, " ").replace(/'/g, "''") + "'";
  }

  function shellQuote(val) {
    var s = String(val);
    if (/^[A-Za-z0-9_./:-]+$/.test(s)) {
      return s;
    }
    return "'" + s.replace(/'/g, "'\"'\"'") + "'";
  }

  function systemdArg(val) {
    var s = String(val);
    if (/^[A-Za-z0-9_./:-]+$/.test(s)) {
      return s;
    }
    return '"' + s.replace(/\\/g, "\\\\").replace(/"/g, '\\"') + '"';
  }

  function fstabEscapePath(val) {
    return String(val)
      .replace(/\\/g, "\\134")
      .replace(/ /g, "\\040")
      .replace(/\t/g, "\\011");
  }

  function generateCloudInitYaml() {
    var hw = getSelectedHardware();
    var model = getSelectedModel();
    var keeperEnabled = Boolean(model && model.filename);
    var port = sanitizePort(state.serverPort);
    var dest = sanitizeDestPath(state.destPath);
    var host = sanitizeHostname(state.hostname);
    var endpoint = sanitizeEndpoint(state.keeperEndpoint);
    var packages = ["avahi-daemon", "curl", "sqlite3", "zstd"];
    if (state.enableHotspot) {
      packages.push("hostapd", "dnsmasq");
    }
    if (state.enableKiosk) {
      packages.push("chromium-browser");
    }

    var lines = [
      "#cloud-config",
      "# Pergamon Ark Raspberry Pi / Linux Appliance Recipe",
      "# Hardware: " + hw.name + " (" + hw.primary_arch + ", profile=" + hw.profile + ")",
      "# Generated by Build Your Ark — paste into Raspberry Pi Imager Customisation or user-data.",
      "",
      "hostname: " + host,
      "manage_etc_hosts: true",
      "package_update: true",
      "packages:"
    ];

    packages.forEach(function (pkg) {
      lines.push("  - " + pkg);
    });

    lines.push("");
    lines.push("write_files:");
    lines.push("  - path: /etc/pergamon/pergamon.toml");
    lines.push('    permissions: "0644"');
    lines.push("    content: |");
    lines.push("      profile = " + tomlString(hw.profile));
    lines.push("");
    lines.push("      [server]");
    lines.push('      bind = "0.0.0.0"');
    lines.push("      port = " + port);
    lines.push("      worker_threads = " + hw.worker_threads);
    lines.push("");
    lines.push("      [storage]");
    lines.push("      packs_dir = " + tomlString(dest + "/packs"));
    lines.push("      data_dir = " + tomlString(dest + "/data"));
    lines.push("      models_dir = " + tomlString(dest + "/models"));
    lines.push("      sqlite_cache_kb = " + hw.sqlite_cache_kb);
    lines.push("      block_lru_mb = " + hw.block_lru_mb);
    lines.push("      max_open_packs = " + hw.max_open_packs);
    lines.push("");
    lines.push("      [keeper]");
    lines.push("      enabled = " + (keeperEnabled ? "true" : "false"));
    lines.push("      tier = " + tomlString(model ? model.tier : "tier0"));
    if (keeperEnabled) {
      lines.push("      endpoint = " + tomlString(endpoint));
      lines.push("      model = " + tomlString(model.filename));
    }
    lines.push("      timeout_secs = 60");
    lines.push("");
    lines.push("  - path: /etc/systemd/system/pergamon.service");
    lines.push('    permissions: "0644"');
    lines.push("    content: |");
    lines.push("      [Unit]");
    lines.push("      Description=Pergamon Offline Archival Library");
    lines.push("      After=network-online.target local-fs.target");
    lines.push("      RequiresMountsFor=" + systemdArg(dest));
    lines.push("");
    lines.push("      [Service]");
    lines.push("      Type=simple");
    lines.push("      ExecStart=/usr/local/bin/pergamon serve --config /etc/pergamon/pergamon.toml");
    lines.push("      Restart=on-failure");
    lines.push("      RestartSec=5");
    lines.push("      Nice=10");
    lines.push("      MemoryMax=" + hw.memory_max);
    lines.push("      NoNewPrivileges=true");
    lines.push("");
    lines.push("      [Install]");
    lines.push("      WantedBy=multi-user.target");
    lines.push("");
    lines.push("  - path: /etc/avahi/services/pergamon.service");
    lines.push('    permissions: "0644"');
    lines.push("    content: |");
    lines.push('      <?xml version="1.0" standalone="no"?>');
    lines.push('      <!DOCTYPE service-group SYSTEM "avahi-service.dtd">');
    lines.push("      <service-group>");
    lines.push('        <name replace-wildcards="yes">Pergamon Ark on %h</name>');
    lines.push("        <service>");
    lines.push("          <type>_http._tcp</type>");
    lines.push("          <port>" + port + "</port>");
    lines.push("        </service>");
    lines.push("      </service-group>");

    if (keeperEnabled) {
      lines.push("");
      lines.push("  - path: /etc/systemd/system/pergamon-keeper.service");
      lines.push('    permissions: "0644"');
      lines.push("    content: |");
      lines.push("      [Unit]");
      lines.push("      Description=Pergamon Local Library Keeper (llama-server)");
      lines.push("      After=network.target");
      lines.push("      RequiresMountsFor=" + systemdArg(dest));
      lines.push("");
      lines.push("      [Service]");
      lines.push("      Type=simple");
      lines.push(
        "      ExecStart=/usr/local/bin/llama-server --model " +
          systemdArg(dest + "/models/" + model.filename) +
          " --host 127.0.0.1 --port 8081 --threads " +
          hw.worker_threads
      );
      lines.push("      Restart=on-failure");
      lines.push("      Nice=12");
      lines.push("");
      lines.push("      [Install]");
      lines.push("      WantedBy=multi-user.target");
    }

    if (state.enableHotspot) {
      lines.push("");
      lines.push("  - path: /usr/local/sbin/pergamon-hotspot-fallback.sh");
      lines.push('    permissions: "0755"');
      lines.push("    content: |");
      lines.push("      #!/usr/bin/env bash");
      lines.push("      set -euo pipefail");
      lines.push("      # Bring up open PERGAMON-LIBRARY AP if no upstream router appears within 30s");
      lines.push("      for _ in $(seq 1 15); do");
      lines.push("        if ip route | grep -q '^default '; then exit 0; fi");
      lines.push("        sleep 2");
      lines.push("      done");
      lines.push("      systemctl start hostapd dnsmasq || true");
    }

    if (state.enableKiosk) {
      lines.push("");
      lines.push("  - path: /etc/systemd/system/pergamon-kiosk.service");
      lines.push('    permissions: "0644"');
      lines.push("    content: |");
      lines.push("      [Unit]");
      lines.push("      Description=Pergamon Local HDMI Kiosk");
      lines.push("      After=pergamon.service graphical.target");
      lines.push("");
      lines.push("      [Service]");
      lines.push("      ExecStart=/usr/bin/chromium-browser --kiosk --noerrdialogs http://127.0.0.1:" + port);
      lines.push("      Restart=on-failure");
      lines.push("");
      lines.push("      [Install]");
      lines.push("      WantedBy=graphical.target");
    }

    var fstabEntry =
      "LABEL=PERGAMON " + fstabEscapePath(dest) + " auto defaults,nofail,noatime 0 2";
    var runcmds = [
      "mkdir -p " + shellQuote(dest) + " /etc/pergamon",
      'grep -q "LABEL=PERGAMON" /etc/fstab || printf \'%s\\n\' ' +
        shellQuote(fstabEntry) +
        " >> /etc/fstab",
      "mount -a || true",
      "systemctl daemon-reload",
      "systemctl enable --now avahi-daemon pergamon.service"
    ];
    if (keeperEnabled) {
      runcmds.push("systemctl enable --now pergamon-keeper.service");
    }
    if (state.enableKiosk) {
      runcmds.push("systemctl enable --now pergamon-kiosk.service");
    }
    if (state.enableHotspot) {
      runcmds.push("/usr/local/sbin/pergamon-hotspot-fallback.sh &");
    }
    runcmds.push(
      'echo "Pergamon Ark ready at http://' +
        host +
        ".local:" +
        port +
        " (profile: " +
        hw.profile +
        ')"'
    );

    lines.push("");
    lines.push("runcmd:");
    runcmds.forEach(function (cmd) {
      lines.push("  - " + yamlSingleQuote(cmd));
    });

    return lines.join("\n") + "\n";
  }

  function buildCliCommand() {
    var dest = sanitizeDestPath(state.destPath);
    return "pergamon-get --manifest ark-manifest.toml --dest " + shellQuote(dest);
  }

  /* ========================================================================
     RENDER FUNCTIONS
     ======================================================================== */
  function renderCapacityBar(usage) {
    var shell = document.getElementById("capacity-bar");
    var totalText = document.getElementById("cap-total-text");
    var statusBadge = document.getElementById("cap-status-badge");
    var progressbar = document.getElementById("cap-progressbar");
    var segPacks = document.getElementById("seg-packs");
    var segMaps = document.getElementById("seg-maps");
    var segAi = document.getElementById("seg-ai");
    var segHeadroom = document.getElementById("seg-headroom");

    var budgetLabel = formatBudgetLabel(state.storageBudgetGb);
    totalText.textContent = formatBytes(usage.totalBytes) + " / " + budgetLabel;

    var denom = Math.max(usage.budgetBytes, usage.totalBytes, 1);
    segPacks.style.width = ((usage.packsBytes / denom) * 100).toFixed(2) + "%";
    segMaps.style.width = ((usage.mapsBytes / denom) * 100).toFixed(2) + "%";
    segAi.style.width = ((usage.aiBytes / denom) * 100).toFixed(2) + "%";
    segHeadroom.style.width = ((usage.headroomBytes / denom) * 100).toFixed(2) + "%";

    var pct = Math.min(100, Math.round((usage.totalBytes / Math.max(usage.budgetBytes, 1)) * 100));
    progressbar.setAttribute("aria-valuenow", String(pct));

    if (usage.isOverBudget) {
      shell.classList.add("is-over-budget");
      statusBadge.textContent =
        "Over budget by " + formatBytes(usage.overBytes) + " — raise drive size, lower media tier, or trim packs";
    } else {
      shell.classList.remove("is-over-budget");
      var spare = usage.budgetBytes - usage.totalBytes;
      statusBadge.textContent = formatBytes(spare) + " spare capacity (" + pct + "% allocated)";
    }

    document.getElementById("leg-packs").textContent = formatBytes(usage.packsBytes);
    document.getElementById("leg-maps").textContent = formatBytes(usage.mapsBytes);
    document.getElementById("leg-ai").textContent = formatBytes(usage.aiBytes);
    document.getElementById("leg-headroom").textContent = formatBytes(usage.headroomBytes);
    document.getElementById("leg-files").textContent =
      usage.allFiles.length + (usage.allFiles.length === 1 ? " file" : " files");
  }

  function renderStepper() {
    var hw = getSelectedHardware();
    var model = getSelectedModel();
    var tierObj = catalog.media_tiers.filter(function (t) {
      return t.id === state.mediaTier;
    })[0];

    document.getElementById("stepper-val-1").textContent = hw.name + " (" + hw.ram_label + ")";
    document.getElementById("stepper-val-2").textContent = formatBudgetLabel(state.storageBudgetGb);
    document.getElementById("stepper-val-3").textContent =
      state.selectedPackIds.size + " packs · " + (tierObj ? tierObj.label : state.mediaTier);

    var regCount = state.selectedRegions.size;
    var langs = getOrderedLanguages();
    document.getElementById("stepper-val-4").textContent =
      regCount + (regCount === 1 ? " map" : " maps") + " · " + langs.join(", ");

    document.getElementById("stepper-val-5").textContent =
      model && model.filename ? model.name : "Tier 0 · Pure Index";

    var tabs = document.querySelectorAll("#wizard-stepper .step-tab");
    tabs.forEach(function (tab) {
      var stepNum = parseInt(tab.getAttribute("data-step"), 10);
      var isActive = stepNum === state.activeStep;
      tab.classList.toggle("is-active", isActive);
      tab.classList.toggle("is-complete", stepNum < state.activeStep);
      if (isActive) {
        tab.setAttribute("aria-current", "step");
      } else {
        tab.removeAttribute("aria-current");
      }
    });

    var panels = document.querySelectorAll(".step-panel");
    panels.forEach(function (panel) {
      var panelStep = parseInt(panel.getAttribute("data-step-panel"), 10);
      panel.hidden = panelStep !== state.activeStep;
    });
  }

  function renderStep1Hardware() {
    var container = document.getElementById("hardware-grid");
    clearNode(container);
    var selectedHw = getSelectedHardware();

    catalog.hardware_profiles.forEach(function (hw) {
      var isSel = hw.id === state.hardwareId;
      var card = el(
        "button",
        {
          type: "button",
          className: "choice-card" + (isSel ? " is-selected" : ""),
          role: "radio",
          "aria-checked": isSel ? "true" : "false",
          onClick: function () {
            selectHardware(hw.id);
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("span", { className: "choice-title", text: hw.name }),
            el("span", {
              className: "pill" + (isSel ? " pill-accent" : ""),
              text: hw.ram_label
            })
          ]),
          el("p", { className: "choice-sub", text: hw.summary }),
          el("div", { className: "choice-specs" }, [
            el("span", { className: "spec-chip", text: hw.arch }),
            el("span", { className: "spec-chip", text: "profile=" + hw.profile }),
            el("span", {
              className: "spec-chip",
              text: hw.worker_threads + (hw.worker_threads === 1 ? " thread" : " threads")
            }),
            el("span", {
              className: "spec-chip",
              text: "Tier " + hw.recommended_keeper_tier + " AI rec"
            })
          ])
        ]
      );
      container.appendChild(card);
    });

    document.getElementById("step-1-summary").textContent =
      "Profile: " +
      selectedHw.profile +
      " · " +
      selectedHw.worker_threads +
      " threads · " +
      Math.round(selectedHw.sqlite_cache_kb / 1024) +
      " MiB SQLite cache · " +
      selectedHw.max_open_packs +
      " max open packs";
  }

  function renderStep2Storage(usage) {
    var container = document.getElementById("storage-grid");
    clearNode(container);

    catalog.storage_budgets.forEach(function (budget) {
      var isSel = budget.gb === state.storageBudgetGb;
      var card = el(
        "button",
        {
          type: "button",
          className: "choice-card" + (isSel ? " is-selected" : ""),
          role: "radio",
          "aria-checked": isSel ? "true" : "false",
          onClick: function () {
            state.storageBudgetGb = budget.gb;
            renderAll();
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("span", { className: "choice-title num", text: budget.label }),
            el("span", {
              className: "pill" + (isSel ? " pill-accent" : ""),
              text: budget.tag
            })
          ]),
          el("p", { className: "choice-sub", text: budget.description }),
          el("div", { className: "choice-specs" }, [
            el("span", {
              className: "spec-chip",
              text: "+" + budget.headroom_gb + " GB local headroom"
            })
          ])
        ]
      );
      container.appendChild(card);
    });

    var feedback = document.getElementById("storage-feedback");
    clearNode(feedback);
    feedback.className = "notice-banner" + (usage.isOverBudget ? " is-warn" : "");

    if (usage.isOverBudget) {
      feedback.appendChild(
        el("span", {
          text:
            "Current selection needs " +
            formatBytes(usage.totalBytes) +
            " (over your " +
            formatBudgetLabel(state.storageBudgetGb) +
            " budget by " +
            formatBytes(usage.overBytes) +
            "). Click 'Apply Recommended Corpus for Budget' or adjust packs in Step 3."
        })
      );
    } else {
      feedback.appendChild(
        el("span", {
          text:
            "Current selection allocates " +
            formatBytes(usage.totalBytes) +
            " of " +
            formatBudgetLabel(state.storageBudgetGb) +
            " (" +
            formatBytes(usage.downloadBytes) +
            " downloads + " +
            formatBytes(usage.headroomBytes) +
            " reserved for local notes, wiki & uploads)."
        })
      );
    }
  }

  function renderStep3Corpus() {
    var presetsGrid = document.getElementById("presets-grid");
    clearNode(presetsGrid);

    catalog.presets.forEach(function (preset) {
      var isSel = state.activePresetId === preset.id;
      var card = el(
        "button",
        {
          type: "button",
          className: "choice-card" + (isSel ? " is-selected" : ""),
          onClick: function () {
            applyPreset(preset.id);
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("span", { className: "choice-title", text: preset.name }),
            el("span", {
              className: "pill" + (isSel ? " pill-accent" : ""),
              text: preset.approx_label
            })
          ]),
          el("p", { className: "choice-sub", text: preset.description }),
          el("div", { className: "choice-specs" }, [
            el("span", { className: "spec-chip", text: preset.pack_ids.length + " packs" }),
            el("span", { className: "spec-chip", text: "media=" + preset.media_tier })
          ])
        ]
      );
      presetsGrid.appendChild(card);
    });

    var mediaGrid = document.getElementById("media-tier-grid");
    clearNode(mediaGrid);

    catalog.media_tiers.forEach(function (tier) {
      var isSel = state.mediaTier === tier.id;
      var tierPackBytes = 0;
      catalog.pillars.forEach(function (pillar) {
        pillar.packs.forEach(function (pack) {
          if (state.selectedPackIds.has(pack.id)) {
            tierPackBytes += pack.sizes_bytes[tier.id] || pack.sizes_bytes.diagrams;
          }
        });
      });
      getOrderedLanguages().forEach(function (code) {
        for (var i = 0; i < catalog.languages.length; i++) {
          var lang = catalog.languages[i];
          if (lang.code === code && lang.pack) {
            tierPackBytes += lang.pack.sizes_bytes[tier.id] || lang.pack.sizes_bytes.diagrams;
          }
        }
      });

      var card = el(
        "button",
        {
          type: "button",
          className: "choice-card" + (isSel ? " is-selected" : ""),
          role: "radio",
          "aria-checked": isSel ? "true" : "false",
          onClick: function () {
            state.mediaTier = tier.id;
            state.activePresetId = null;
            renderAll();
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("span", { className: "choice-title", text: tier.label }),
            el("span", {
              className: "pill" + (isSel ? " pill-accent" : ""),
              text: formatBytes(tierPackBytes)
            })
          ]),
          el("p", { className: "choice-sub", text: tier.description }),
          el("div", { className: "choice-specs" }, [
            el("span", { className: "spec-chip", text: "media_tier=" + tier.id }),
            el("span", { className: "spec-chip", text: tier.short })
          ])
        ]
      );
      mediaGrid.appendChild(card);
    });

    var pillarsGrid = document.getElementById("pillars-grid");
    clearNode(pillarsGrid);

    catalog.pillars.forEach(function (pillar) {
      var selectedInPillar = 0;
      var pillarBytes = 0;
      pillar.packs.forEach(function (pack) {
        if (state.selectedPackIds.has(pack.id)) {
          selectedInPillar++;
          pillarBytes += pack.sizes_bytes[state.mediaTier] || pack.sizes_bytes.diagrams;
        }
      });

      var allSelected = selectedInPillar === pillar.packs.length;
      var someSelected = selectedInPillar > 0 && !allSelected;

      var pillarCheckbox = el("input", {
        type: "checkbox",
        className: "pillar-check",
        checked: allSelected,
        "aria-label": "Toggle all packs in Pillar " + pillar.id + ": " + pillar.title,
        onChange: function () {
          var shouldCheck = pillarCheckbox.checked;
          pillar.packs.forEach(function (pack) {
            if (shouldCheck) {
              state.selectedPackIds.add(pack.id);
            } else {
              state.selectedPackIds.delete(pack.id);
            }
          });
          state.activePresetId = null;
          renderAll();
        }
      });
      pillarCheckbox.indeterminate = someSelected;

      var packListEl = el("div", { className: "pillar-packs" });
      pillar.packs.forEach(function (pack) {
        var packSelected = state.selectedPackIds.has(pack.id);
        var packBytes = pack.sizes_bytes[state.mediaTier] || pack.sizes_bytes.diagrams;
        var checkboxId = "pack-cb-" + pack.id;

        var packCb = el("input", {
          id: checkboxId,
          type: "checkbox",
          className: "pack-check",
          checked: packSelected,
          onChange: function () {
            if (packCb.checked) {
              state.selectedPackIds.add(pack.id);
            } else {
              state.selectedPackIds.delete(pack.id);
            }
            state.activePresetId = null;
            renderAll();
          }
        });

        var row = el(
          "label",
          {
            htmlFor: checkboxId,
            className: "pack-row" + (packSelected ? " is-selected" : "")
          },
          [
            packCb,
            el("div", { className: "pack-body" }, [
              el("div", { className: "pack-head" }, [
                el("span", { className: "pack-title", text: pack.title }),
                el("span", { className: "pack-size", text: formatBytes(packBytes) })
              ]),
              el("div", { className: "pack-sources", text: pack.sources }),
              el("span", { className: "pack-license", text: pack.license + " · " + pack.filename })
            ])
          ]
        );
        packListEl.appendChild(row);
      });

      var card = el(
        "article",
        {
          className: "pillar-card" + (selectedInPillar > 0 ? " has-selected" : "")
        },
        [
          el("div", { className: "pillar-head" }, [
            pillarCheckbox,
            el("div", { className: "pillar-info" }, [
              el("div", { className: "pillar-title-row" }, [
                el("span", {
                  className: "pillar-name",
                  text: pillar.id + ". " + pillar.title
                }),
                el("span", {
                  className: "pillar-size",
                  text:
                    selectedInPillar > 0
                      ? formatBytes(pillarBytes)
                      : "0 GB (" + pillar.packs.length + " avail)"
                })
              ]),
              el("p", { className: "pillar-desc", text: pillar.description })
            ])
          ]),
          packListEl
        ]
      );
      pillarsGrid.appendChild(card);
    });
  }

  function renderStep4RegionAndLang() {
    var regionsGrid = document.getElementById("regions-grid");
    clearNode(regionsGrid);

    catalog.regions.forEach(function (reg) {
      var isSel = state.selectedRegions.has(reg.id);
      var card = el(
        "button",
        {
          type: "button",
          className: "choice-card" + (isSel ? " is-selected" : ""),
          "aria-pressed": isSel ? "true" : "false",
          onClick: function () {
            if (state.selectedRegions.has(reg.id)) {
              state.selectedRegions.delete(reg.id);
            } else {
              state.selectedRegions.add(reg.id);
            }
            state.activePresetId = null;
            renderAll();
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("span", { className: "choice-title", text: reg.name }),
            el("span", {
              className: "pill" + (isSel ? " pill-accent" : ""),
              text: formatBytes(reg.size_bytes)
            })
          ]),
          el("p", { className: "choice-sub", text: reg.detail }),
          el("div", { className: "choice-specs" }, [
            el("span", { className: "spec-chip", text: reg.filename }),
            el("span", { className: "spec-chip", text: reg.license })
          ])
        ]
      );
      regionsGrid.appendChild(card);
    });

    var primarySelect = document.getElementById("select-primary-lang");
    clearNode(primarySelect);
    catalog.languages.forEach(function (lang) {
      var opt = el("option", {
        value: lang.code,
        text: lang.name + " (" + lang.native + ") [" + lang.code + "]"
      });
      if (lang.code === state.primaryLang) {
        opt.selected = true;
      }
      primarySelect.appendChild(opt);
    });

    var langGrid = document.getElementById("languages-grid");
    clearNode(langGrid);
    catalog.languages.forEach(function (lang) {
      var isPrimary = lang.code === state.primaryLang;
      var isSelected = isPrimary || state.selectedLanguages.has(lang.code);
      var cbId = "lang-cb-" + lang.code;
      var sizeNote = lang.included_in_base
        ? "Included in base packs"
        : "+" + formatBytes(lang.pack.sizes_bytes[state.mediaTier] || lang.pack.sizes_bytes.diagrams);

      var cb = el("input", {
        id: cbId,
        type: "checkbox",
        checked: isSelected,
        disabled: isPrimary,
        onChange: function () {
          if (cb.checked) {
            state.selectedLanguages.add(lang.code);
          } else {
            state.selectedLanguages.delete(lang.code);
          }
          renderAll();
        }
      });

      var chip = el(
        "label",
        {
          htmlFor: cbId,
          className: "lang-chip" + (isSelected ? " is-selected" : "")
        },
        [
          cb,
          el("div", { className: "lang-chip-body" }, [
            el("span", {
              className: "lang-native",
              text: lang.native + (isPrimary ? " (Primary)" : "")
            }),
            el("span", {
              className: "lang-sub",
              text: lang.name + " [" + lang.code + "] · " + sizeNote
            })
          ])
        ]
      );
      langGrid.appendChild(chip);
    });
  }

  function renderStep5Keeper() {
    var hw = getSelectedHardware();
    var selectedModel = getSelectedModel();
    var banner = document.getElementById("keeper-hardware-banner");
    var note = document.getElementById("keeper-hardware-note");

    var modelExceedsRam = selectedModel && selectedModel.min_ram_gb > hw.ram_gb;
    banner.className = "notice-banner" + (modelExceedsRam ? " is-warn" : "");

    if (modelExceedsRam) {
      note.textContent =
        "Warning: " +
        selectedModel.name +
        " requires " +
        selectedModel.min_ram_gb +
        " GB+ RAM, which exceeds " +
        hw.name +
        " (" +
        hw.ram_label +
        "). Pick a fitting model or point the Keeper endpoint to a stronger LAN host.";
    } else {
      note.textContent =
        "Selected hardware: " +
        hw.name +
        " (" +
        hw.ram_label +
        " RAM) — Recommended ceiling: Tier " +
        hw.max_keeper_tier +
        ".";
    }

    var modelsGrid = document.getElementById("models-grid");
    clearNode(modelsGrid);

    catalog.keeper_models.forEach(function (model) {
      var fits = model.min_ram_gb <= hw.ram_gb;
      var isRecommended =
        (hw.recommended_model_id === null && model.id === "none") ||
        hw.recommended_model_id === model.id;
      var isSel = state.keeperModelId === model.id;

      if (state.fitHardwareOnly && !fits && !isSel) {
        return;
      }

      var statusPill;
      if (isRecommended) {
        statusPill = el("span", { className: "pill pill-ok", text: "Recommended" });
      } else if (fits) {
        statusPill = el("span", { className: "pill", text: "Fits " + hw.name });
      } else {
        statusPill = el("span", {
          className: "pill pill-warn",
          text: "Needs " + model.min_ram_gb + " GB+ RAM"
        });
      }

      var card = el(
        "button",
        {
          type: "button",
          className:
            "choice-card" +
            (isSel ? " is-selected" : "") +
            (!fits ? " is-incompatible" : ""),
          role: "radio",
          "aria-checked": isSel ? "true" : "false",
          onClick: function () {
            state.keeperModelId = model.id;
            renderAll();
          }
        },
        [
          el("div", { className: "choice-top" }, [
            el("div", null, [
              el("div", { className: "choice-title", text: model.name }),
              el("div", {
                className: "field-help",
                text: model.tier_label + " · " + model.quant
              })
            ]),
            statusPill
          ]),
          el("p", { className: "choice-sub", text: model.capability }),
          el("div", { className: "choice-specs" }, [
            el("span", { className: "spec-chip", text: model.ram_label }),
            el("span", { className: "spec-chip", text: model.tok_s }),
            el("span", {
              className: "spec-chip",
              text: model.size_bytes > 0 ? formatBytes(model.size_bytes) + " disk" : "0 MB download"
            }),
            model.filename ? el("span", { className: "spec-chip", text: model.filename }) : null
          ])
        ]
      );
      modelsGrid.appendChild(card);
    });

    var specsGrid = document.getElementById("specialists-grid");
    clearNode(specsGrid);

    catalog.keeper_specialists.forEach(function (spec) {
      var fits = spec.min_ram_gb <= hw.ram_gb;
      var isSel = state.selectedSpecialists.has(spec.id);
      var cbId = "spec-cb-" + spec.id;

      var cb = el("input", {
        id: cbId,
        type: "checkbox",
        checked: isSel,
        onChange: function () {
          if (cb.checked) {
            state.selectedSpecialists.add(spec.id);
          } else {
            state.selectedSpecialists.delete(spec.id);
          }
          renderAll();
        }
      });

      var card = el(
        "label",
        {
          htmlFor: cbId,
          className:
            "specialist-card" +
            (isSel ? " is-selected" : "") +
            (!fits ? " is-incompatible" : "")
        },
        [
          cb,
          el("div", { style: "flex:1; min-width:0; display:flex; flex-direction:column; gap:6px;" }, [
            el("div", { className: "choice-top" }, [
              el("span", { className: "choice-title", text: spec.name }),
              el("span", {
                className: "pill" + (fits ? "" : " pill-warn"),
                text: fits ? spec.ram_label : "Needs " + spec.min_ram_gb + " GB+"
              })
            ]),
            el("p", { className: "choice-sub", text: spec.role }),
            el("div", { className: "choice-specs" }, [
              el("span", { className: "spec-chip", text: formatBytes(spec.size_bytes) }),
              el("span", { className: "spec-chip", text: spec.tok_s }),
              el("span", { className: "spec-chip", text: spec.license })
            ])
          ])
        ]
      );
      specsGrid.appendChild(card);
    });
  }

  function renderOutputs(usage) {
    var hw = getSelectedHardware();
    var model = getSelectedModel();
    var summaryStrip = document.getElementById("summary-strip");
    clearNode(summaryStrip);

    var stats = [
      { label: "Hardware Profile", val: hw.name + " (" + hw.profile + ")" },
      { label: "Total Download", val: formatBytes(usage.downloadBytes) },
      {
        label: "Allocated / Budget",
        val: formatBytes(usage.totalBytes) + " / " + formatBudgetLabel(state.storageBudgetGb)
      },
      {
        label: "Manifest Files",
        val:
          usage.packFiles.length +
          " packs · " +
          usage.mapFiles.length +
          " maps · " +
          usage.modelFiles.length +
          " AI"
      },
      {
        label: "Keeper AI",
        val: model && model.filename ? model.tier + " (" + model.name + ")" : "tier0 (Pure Index)"
      }
    ];

    stats.forEach(function (st) {
      summaryStrip.appendChild(
        el("div", { className: "summary-stat" }, [
          el("div", { className: "summary-stat-label", text: st.label }),
          el("div", { className: "summary-stat-val", text: st.val })
        ])
      );
    });

    document.getElementById("cli-command-text").textContent = buildCliCommand();

    var tabManifest = document.getElementById("tab-manifest");
    var tabCloudInit = document.getElementById("tab-cloudinit");
    var cloudInitOpts = document.getElementById("cloud-init-options");
    var preview = document.getElementById("code-preview");

    var isManifest = state.activeOutputTab === "manifest";
    tabManifest.classList.toggle("is-active", isManifest);
    tabManifest.setAttribute("aria-selected", isManifest ? "true" : "false");
    tabCloudInit.classList.toggle("is-active", !isManifest);
    tabCloudInit.setAttribute("aria-selected", !isManifest ? "true" : "false");
    cloudInitOpts.hidden = isManifest;

    preview.textContent = isManifest ? generateManifestToml(usage) : generateCloudInitYaml();
  }

  function renderAll() {
    var usage = computeUsage();
    renderCapacityBar(usage);
    renderStepper();
    renderStep1Hardware();
    renderStep2Storage(usage);
    renderStep3Corpus();
    renderStep4RegionAndLang();
    renderStep5Keeper();
    renderOutputs(usage);
  }

  /* ========================================================================
     USER ACTIONS
     ======================================================================== */
  function selectHardware(hardwareId) {
    state.hardwareId = hardwareId;
    var hw = getSelectedHardware();
    state.keeperModelId = hw.recommended_model_id || "none";
    renderAll();
  }

  function applyPreset(presetId) {
    var preset = null;
    for (var i = 0; i < catalog.presets.length; i++) {
      if (catalog.presets[i].id === presetId) {
        preset = catalog.presets[i];
        break;
      }
    }
    if (!preset) {
      return;
    }
    state.activePresetId = preset.id;
    state.storageBudgetGb = preset.storage_budget_gb;
    state.mediaTier = preset.media_tier;
    state.selectedPackIds = new Set(preset.pack_ids);
    state.selectedRegions = new Set(preset.regions);
    renderAll();
    showToast("Applied preset: " + preset.name + " (" + preset.approx_label + ")");
  }

  function setStep(stepNum) {
    var clamped = Math.max(1, Math.min(5, stepNum));
    state.activeStep = clamped;
    renderStepper();
  }

  function setTheme(theme) {
    var valid = theme === "dark" || theme === "eink" ? theme : "light";
    document.body.classList.remove("theme-light", "theme-dark", "theme-eink");
    document.body.classList.add("theme-" + valid);

    var buttons = document.querySelectorAll(".theme-btn");
    buttons.forEach(function (btn) {
      var active = btn.getAttribute("data-theme") === valid;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", active ? "true" : "false");
    });

    try {
      window.localStorage.setItem("pergamon-ark-theme", valid);
    } catch (_err) {
      /* Ignore storage errors under restricted file:// or private browsing */
    }
  }

  function restoreTheme() {
    var saved = "light";
    try {
      saved = window.localStorage.getItem("pergamon-ark-theme") || "light";
    } catch (_err) {
      saved = "light";
    }
    setTheme(saved);
  }

  function showToast(message) {
    var node = document.getElementById("copy-status");
    node.textContent = message;
    if (toastTimer) {
      window.clearTimeout(toastTimer);
    }
    toastTimer = window.setTimeout(function () {
      node.textContent = "";
    }, 3500);
  }

  function copyText(text, successLabel) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      navigator.clipboard
        .writeText(text)
        .then(function () {
          showToast(successLabel);
        })
        .catch(function () {
          fallbackCopy(text, successLabel);
        });
    } else {
      fallbackCopy(text, successLabel);
    }
  }

  function fallbackCopy(text, successLabel) {
    var ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.left = "-9999px";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      showToast(successLabel);
    } catch (_err) {
      showToast("Select and copy from the preview box below.");
    }
    document.body.removeChild(ta);
  }

  function downloadFile(filename, content, mimeType) {
    var blob = new Blob([content], { type: mimeType });
    var url = URL.createObjectURL(blob);
    var link = document.createElement("a");
    link.href = url;
    link.download = filename;
    document.body.appendChild(link);
    link.click();
    document.body.removeChild(link);
    window.setTimeout(function () {
      URL.revokeObjectURL(url);
    }, 1000);
    showToast("Downloaded " + filename);
  }

  /* ========================================================================
     EVENT WIRING & INITIALIZATION
     ======================================================================== */
  function bindStaticControls() {
    document.querySelectorAll(".theme-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        setTheme(btn.getAttribute("data-theme"));
      });
    });

    document.querySelectorAll("#wizard-stepper .step-tab").forEach(function (tab) {
      tab.addEventListener("click", function () {
        setStep(parseInt(tab.getAttribute("data-step"), 10));
      });
    });

    document.querySelectorAll("[data-nav-step]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        setStep(parseInt(btn.getAttribute("data-nav-step"), 10));
        var stepper = document.getElementById("wizard-stepper");
        if (stepper && typeof stepper.scrollIntoView === "function") {
          stepper.scrollIntoView({ behavior: "smooth", block: "start" });
        }
      });
    });

    document.getElementById("btn-reset").addEventListener("click", function () {
      state = createDefaultState(catalog);
      syncInputsFromState();
      renderAll();
      showToast("Reset configuration to Pi 3 · 500 GB defaults.");
    });

    document.getElementById("btn-match-budget-preset").addEventListener("click", function () {
      var budget = getSelectedBudget();
      if (budget && budget.recommended_preset) {
        var keepBudget = budget.gb;
        applyPreset(budget.recommended_preset);
        state.storageBudgetGb = keepBudget;
        renderAll();
      }
    });

    document.getElementById("btn-select-all-packs").addEventListener("click", function () {
      catalog.pillars.forEach(function (pillar) {
        pillar.packs.forEach(function (pack) {
          state.selectedPackIds.add(pack.id);
        });
      });
      state.activePresetId = null;
      renderAll();
    });

    document.getElementById("btn-select-essential-packs").addEventListener("click", function () {
      state.selectedPackIds.clear();
      catalog.pillars.forEach(function (pillar) {
        pillar.packs.forEach(function (pack) {
          if (pack.essential) {
            state.selectedPackIds.add(pack.id);
          }
        });
      });
      state.activePresetId = null;
      renderAll();
    });

    document.getElementById("btn-clear-packs").addEventListener("click", function () {
      state.selectedPackIds.clear();
      state.activePresetId = null;
      renderAll();
    });

    document.getElementById("select-primary-lang").addEventListener("change", function (ev) {
      var code = ev.target.value;
      state.primaryLang = code;
      state.selectedLanguages.add(code);
      renderAll();
    });

    document.getElementById("toggle-fit-only").addEventListener("change", function (ev) {
      state.fitHardwareOnly = Boolean(ev.target.checked);
      renderStep5Keeper();
    });

    document.getElementById("input-port").addEventListener("input", function (ev) {
      state.serverPort = sanitizePort(ev.target.value);
      renderOutputs(computeUsage());
    });

    document.getElementById("input-dest").addEventListener("input", function (ev) {
      state.destPath = ev.target.value;
      renderOutputs(computeUsage());
    });

    document.getElementById("input-hostname").addEventListener("input", function (ev) {
      state.hostname = ev.target.value;
      renderOutputs(computeUsage());
    });

    document.getElementById("input-keeper-endpoint").addEventListener("input", function (ev) {
      state.keeperEndpoint = ev.target.value;
      renderOutputs(computeUsage());
    });

    document.querySelectorAll("[data-output-tab]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        state.activeOutputTab = btn.getAttribute("data-output-tab");
        renderOutputs(computeUsage());
      });
    });

    document.getElementById("toggle-kiosk").addEventListener("change", function (ev) {
      state.enableKiosk = Boolean(ev.target.checked);
      renderOutputs(computeUsage());
    });

    document.getElementById("toggle-hotspot").addEventListener("change", function (ev) {
      state.enableHotspot = Boolean(ev.target.checked);
      renderOutputs(computeUsage());
    });

    document.getElementById("btn-copy-cmd").addEventListener("click", function () {
      copyText(buildCliCommand(), "Copied pergamon-get command!");
    });

    document.getElementById("btn-copy-active").addEventListener("click", function () {
      var usage = computeUsage();
      if (state.activeOutputTab === "manifest") {
        copyText(generateManifestToml(usage), "Copied ark-manifest.toml!");
      } else {
        copyText(generateCloudInitYaml(), "Copied cloud-init.yaml!");
      }
    });

    document.getElementById("btn-download-manifest").addEventListener("click", function () {
      var usage = computeUsage();
      downloadFile("ark-manifest.toml", generateManifestToml(usage), "application/toml;charset=utf-8");
    });

    document.getElementById("btn-download-cloudinit").addEventListener("click", function () {
      downloadFile("cloud-init.yaml", generateCloudInitYaml(), "application/yaml;charset=utf-8");
    });
  }

  function syncInputsFromState() {
    document.getElementById("input-port").value = String(state.serverPort);
    document.getElementById("input-dest").value = state.destPath;
    document.getElementById("input-hostname").value = state.hostname;
    document.getElementById("input-keeper-endpoint").value = state.keeperEndpoint;
    document.getElementById("toggle-fit-only").checked = state.fitHardwareOnly;
    document.getElementById("toggle-kiosk").checked = state.enableKiosk;
    document.getElementById("toggle-hotspot").checked = state.enableHotspot;
  }

  function loadCatalogAndBoot() {
    restoreTheme();
    bindStaticControls();
    syncInputsFromState();
    renderAll();

    if (
      typeof window.fetch === "function" &&
      (window.location.protocol === "http:" || window.location.protocol === "https:")
    ) {
      window
        .fetch("./catalog.json", { cache: "no-cache" })
        .then(function (resp) {
          if (!resp.ok) {
            throw new Error("HTTP " + resp.status);
          }
          return resp.json();
        })
        .then(function (data) {
          if (data && Array.isArray(data.pillars) && Array.isArray(data.hardware_profiles)) {
            catalog = data;
            renderAll();
          }
        })
        .catch(function () {
          /* Embedded fallback catalog is already active */
        });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", loadCatalogAndBoot);
  } else {
    loadCatalogAndBoot();
  }
})();
