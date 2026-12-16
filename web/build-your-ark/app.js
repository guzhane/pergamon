"use strict";

(function () {
  var GIB = 1073741824;
  var MIB = 1048576;
  var DEFAULT_BUILD_ID = "256";
  var DEFAULT_PROFILE = "pi3";
  var DEFAULT_DEST = "./pergamon-vault";

  var BUILD_TIERS = [
    {
      id: "256",
      label: "256 GB",
      tag: "Default",
      driveGb: 256,
      usableBytes: 238 * GIB,
      mediaTier: "diagrams",
      summary: "All ten pillars in text, schematics, and searchable video transcripts."
    },
    {
      id: "512",
      label: "512 GB",
      tag: "With photos",
      driveGb: 512,
      usableBytes: 476 * GIB,
      mediaTier: "standard",
      summary: "Adds essential botany, clinical, and hardware repair identification photos."
    },
    {
      id: "1000",
      label: "1 TB",
      tag: "With video",
      driveGb: 1000,
      usableBytes: 931 * GIB,
      mediaTier: "full",
      summary: "Adds 480p hands-on instructional videos for medical, repair, and craft skills."
    }
  ];

  /* Embedded fallback catalog so index.html works identically over file:// without CORS */
  var FALLBACK_CATALOG = {
    "schema_version": 1,
    "catalog_version": "2026.12",
    "description": "Curated Pergamon Build Your Vault catalog covering all 10 Civilization Pillars, regional OSM vector maps, multilingual packs, and Tier 0-4 offline Library Keeper GGUF models.",
    "hardware_profiles": [
      {
        "id": "pi-zero-2w",
        "name": "Pi Zero 2W",
        "profile": "pi-zero",
        "arch": "armv7 / aarch64",
        "primary_arch": "aarch64",
        "ram_gb": 0.5,
        "ram_label": "512 MB",
        "worker_threads": 1,
        "sqlite_cache_kb": 1024,
        "block_lru_mb": 2,
        "max_open_packs": 6,
        "memory_max": "128M",
        "max_keeper_tier": 1,
        "recommended_keeper_tier": 0,
        "recommended_model_id": null,
        "is_pi": true,
        "summary": "Ultra-low power pocket node (~2 W). Best with Tier 0 Pure Index (FTS5 + BM25) or a tight 360M micro-model."
      },
      {
        "id": "pi-3",
        "name": "Pi 3",
        "profile": "pi3",
        "arch": "armv7 / aarch64",
        "primary_arch": "aarch64",
        "ram_gb": 1,
        "ram_label": "1 GB",
        "worker_threads": 2,
        "sqlite_cache_kb": 2048,
        "block_lru_mb": 4,
        "max_open_packs": 10,
        "memory_max": "128M",
        "max_keeper_tier": 1,
        "recommended_keeper_tier": 1,
        "recommended_model_id": "qwen2.5-0.5b",
        "is_pi": true,
        "summary": "Frugal archival workhorse (<64 MB core RSS). Pairs cleanly with Tier 1 Micro Keeper models."
      },
      {
        "id": "pi-4",
        "name": "Pi 4",
        "profile": "pi4",
        "arch": "aarch64",
        "primary_arch": "aarch64",
        "ram_gb": 4,
        "ram_label": "4 GB",
        "worker_threads": 4,
        "sqlite_cache_kb": 8192,
        "block_lru_mb": 16,
        "max_open_packs": 24,
        "memory_max": "256M",
        "max_keeper_tier": 2,
        "recommended_keeper_tier": 2,
        "recommended_model_id": "qwen2.5-1.5b",
        "is_pi": true,
        "summary": "Balanced household Vault. Supports multi-passage RAG and reliable citations with Tier 2 Compact Keeper."
      },
      {
        "id": "pi-5",
        "name": "Pi 5",
        "profile": "pi5",
        "arch": "aarch64",
        "primary_arch": "aarch64",
        "ram_gb": 8,
        "ram_label": "8 GB",
        "worker_threads": 4,
        "sqlite_cache_kb": 16384,
        "block_lru_mb": 32,
        "max_open_packs": 32,
        "memory_max": "512M",
        "max_keeper_tier": 3,
        "recommended_keeper_tier": 3,
        "recommended_model_id": "qwen2.5-7b",
        "is_pi": true,
        "summary": "Fast ARM64 flagship. Drives Tier 3 Scholar Keeper, hybrid search, and concurrent LAN readers."
      },
      {
        "id": "mini-pc",
        "name": "Mini PC / Laptop",
        "profile": "desktop",
        "arch": "x86_64",
        "primary_arch": "x86_64",
        "ram_gb": 16,
        "ram_label": "16 GB",
        "worker_threads": 8,
        "sqlite_cache_kb": 32768,
        "block_lru_mb": 64,
        "max_open_packs": 64,
        "memory_max": "1G",
        "max_keeper_tier": 3,
        "recommended_keeper_tier": 3,
        "recommended_model_id": "qwen2.5-14b",
        "is_pi": false,
        "summary": "High-throughput x86_64 station for classrooms, clinics, and multi-hop Scholar research."
      },
      {
        "id": "homelab",
        "name": "Homelab Server",
        "profile": "desktop",
        "arch": "x86_64",
        "primary_arch": "x86_64",
        "ram_gb": 32,
        "ram_label": "32 GB+",
        "worker_threads": 8,
        "sqlite_cache_kb": 32768,
        "block_lru_mb": 64,
        "max_open_packs": 64,
        "memory_max": "2G",
        "max_keeper_tier": 4,
        "recommended_keeper_tier": 4,
        "recommended_model_id": "qwen2.5-32b",
        "is_pi": false,
        "summary": "Full Archivist Suite: 32B reasoning LLM alongside offline voice, translation, and vision specialists."
      }
    ],
    "storage_budgets": [
      {
        "gb": 64,
        "label": "64 GB",
        "tag": "Pocket Vault",
        "headroom_gb": 6,
        "recommended_preset": "essential-64",
        "description": "Fits on a single microSD card or rugged thumb drive. Essential survival manuals, medical guides, Simple Wikipedia, and world map."
      },
      {
        "gb": 256,
        "label": "256 GB",
        "tag": "Field Library",
        "headroom_gb": 18,
        "recommended_preset": "civilization-180",
        "description": "Complete 10-Pillar civilization text & diagram core, regional high-detail vector maps, and a compact Keeper AI."
      },
      {
        "gb": 500,
        "label": "500 GB",
        "tag": "Community Stronghold",
        "headroom_gb": 45,
        "recommended_preset": "stronghold-500",
        "description": "Full civilization corpus with essential botany/medical/repair ID photos, regional maps, and generous local wiki space."
      },
      {
        "gb": 1000,
        "label": "1 TB",
        "tag": "Full Stronghold",
        "headroom_gb": 100,
        "recommended_preset": "archive-1000",
        "description": "Comprehensive archive including 480p instructional video packs, multi-region maps, secondary languages, and Scholar AI."
      },
      {
        "gb": 2000,
        "label": "2 TB+",
        "tag": "Master Vault",
        "headroom_gb": 200,
        "recommended_preset": "archive-1000",
        "description": "Unconstrained vault for worldwide high-detail maps, full video libraries, multiple languages, 32B AI + specialists, and community uploads."
      }
    ],
    "media_tiers": [
      {
        "id": "diagrams",
        "label": "Diagrams Only",
        "short": "Text + SVG & 1-bit schematics",
        "description": "Maximum compression: strips decorative photo bloat while preserving technical schematics, medical diagrams, star charts, and searchable video transcripts."
      },
      {
        "id": "standard",
        "label": "+Essential ID Photos",
        "short": "+Botany, clinical & repair photos",
        "description": "Adds compact AVIF/WebP identification photos (edible/poisonous plants, skin & trauma care, open hardware repair steps, key encyclopedia imagery)."
      },
      {
        "id": "full",
        "label": "+Instructional Video",
        "short": "+360p-480p AV1/H.264 video packs",
        "description": "Adds curated hands-on instructional videos (public-domain & CC-BY STEM, medical procedures, welding, carpentry, engine repair) with full-text VTT transcripts."
      }
    ],
    "presets": [
      {
        "id": "essential-64",
        "name": "Essential Survival Core",
        "approx_label": "~64 GB",
        "storage_budget_gb": 64,
        "media_tier": "diagrams",
        "regions": ["world-overview"],
        "description": "Life-critical medical, water/food, pre-industrial craft, electronics, engineering constants, Simple Wikipedia, and world overview map.",
        "pack_ids": [
          "open-trauma-midwifery",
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
        "id": "civilization-180",
        "name": "Complete Civilization Core",
        "approx_label": "~180 GB",
        "storage_budget_gb": 256,
        "media_tier": "diagrams",
        "regions": ["world-overview", "north-america"],
        "description": "All 10 Civilization Pillars in ultra-compressed text + diagrams mode, plus regional high-detail OSM maps.",
        "pack_ids": [
          "open-trauma-midwifery",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "open-hardware-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "open-skills-video",
          "natural-earth-gazetteer"
        ]
      },
      {
        "id": "stronghold-500",
        "name": "Full 500 GB Stronghold",
        "approx_label": "~350 GB",
        "storage_budget_gb": 500,
        "media_tier": "standard",
        "regions": ["world-overview", "north-america"],
        "description": "All 10 Pillars with essential botany, clinical, and repair ID photos, regional maps, and 45 GB local wiki headroom.",
        "pack_ids": [
          "open-trauma-midwifery",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "open-hardware-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "open-skills-video",
          "natural-earth-gazetteer"
        ]
      },
      {
        "id": "archive-1000",
        "name": "Full 1 TB Archive",
        "approx_label": "~700 GB",
        "storage_budget_gb": 1000,
        "media_tier": "full",
        "regions": ["world-overview", "north-america", "europe"],
        "description": "Complete 10-Pillar corpus with full instructional video packs, essential photos, multi-region maps, and 100 GB local headroom.",
        "pack_ids": [
          "open-trauma-midwifery",
          "wikimed-who",
          "field-botany-mycology",
          "cd3wd-water-ag",
          "usda-preservation",
          "survivor-library-craft",
          "appropedia-ose",
          "electronics-radio-ref",
          "stackexchange-ee-diy",
          "mechanical-field-manuals",
          "open-hardware-repair",
          "openstax-libretexts-stem",
          "nist-pubchem-ephemeris",
          "bootstrap-os-compilers",
          "stackoverflow-unix-qa",
          "gutenberg-standard-ebooks",
          "wiktionary-fsi-music",
          "wikipedia-simple",
          "wikipedia-full",
          "open-skills-video",
          "natural-earth-gazetteer"
        ]
      }
    ],
    "pillars": [
      {
        "id": 1,
        "slug": "medicine",
        "title": "Medicine & Health",
        "description": "First aid, trauma care, infectious disease, midwifery, sanitation, pharmacology, and field botany.",
        "packs": [
          {
            "id": "open-trauma-midwifery",
            "title": "Open Field Medicine, Trauma & Midwifery Guides",
            "sources": "WHO Field Trauma & Maternal Care, WikiMed emergency first aid, dental emergencies, sanitation & public-domain clinical manuals",
            "license": "CC-BY-SA-4.0 / CC-BY-4.0",
            "essential": true,
            "filename": "open-trauma-midwifery.perg",
            "sizes_bytes": {
              "diagrams": 966367641,
              "standard": 1717986918,
              "full": 2576980377
            },
            "blake3": {
              "diagrams": "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0101",
              "standard": "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0102",
              "full": "1a01c4f9b7e2d3a85c9104f2a6d8e71234567890abcdef1234567890abcd0103"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/open-trauma-midwifery.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/open-trauma-midwifery.perg.torrent"
          },
          {
            "id": "wikimed-who",
            "title": "WikiMed, WHO Clinical Guidelines & Pharmacology",
            "sources": "MDWiki, WHO Essential Medicines & Clinical Care, curated PubMed Central Open Access trauma & infectious disease",
            "license": "CC-BY-SA-4.0 / CC-BY-4.0",
            "essential": true,
            "filename": "wikimed-who.perg",
            "sizes_bytes": {
              "diagrams": 7301444403,
              "standard": 14495514624,
              "full": 17179869184
            },
            "blake3": {
              "diagrams": "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0201",
              "standard": "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0202",
              "full": "2b02d5a0c8f3e4b96da21503b7e9f82345678901bcdefa2345678901bcde0203"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/wikimed-who.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/wikimed-who.perg.torrent"
          },
          {
            "id": "field-botany-mycology",
            "title": "Field Botany, Medicinal Flora & Mycology ID",
            "sources": "Edible, medicinal, and toxic wild plants & fungi keys with diagnostic morphology plates",
            "license": "CC-BY-SA-4.0 / CC0-1.0",
            "essential": true,
            "filename": "field-botany-mycology.perg",
            "sizes_bytes": {
              "diagrams": 1503238553,
              "standard": 6227702579,
              "full": 7730941132
            },
            "blake3": {
              "diagrams": "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0301",
              "standard": "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0302",
              "full": "3c03e6b1d904f5ca7eb32614c8fa093456789012cdefab3456789012cdef0303"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/field-botany-mycology.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/field-botany-mycology.perg.torrent"
          }
        ]
      },
      {
        "id": 2,
        "slug": "agriculture",
        "title": "Water, Food & Agriculture",
        "description": "Water purification, soil health, crops, seed saving, food preservation, livestock, and foraging.",
        "packs": [
          {
            "id": "cd3wd-water-ag",
            "title": "CD3WD Water, Sanitation & Sustainable Agriculture",
            "sources": "VITA, ITDG, FAO, and Peace Corps field manuals on wells, biosand filters, irrigation, soil, and animal husbandry",
            "license": "CC0-1.0 / CC-BY-4.0",
            "essential": true,
            "filename": "cd3wd-water-ag.perg",
            "sizes_bytes": {
              "diagrams": 4509715660,
              "standard": 8375186227,
              "full": 11274289152
            },
            "blake3": {
              "diagrams": "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0401",
              "standard": "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0402",
              "full": "4d04f7c2ea1506db8fc43725d90b1a4567890123defabc4567890123defa0403"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/cd3wd-water-ag.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/cd3wd-water-ag.perg.torrent"
          },
          {
            "id": "usda-preservation",
            "title": "USDA Food Preservation, Seed Saving & Orchards",
            "sources": "USDA Complete Guide to Home Canning, root cellaring, lacto-fermentation, grain storage, and seed saving",
            "license": "CC0-1.0",
            "essential": true,
            "filename": "usda-preservation.perg",
            "sizes_bytes": {
              "diagrams": 1932735283,
              "standard": 4187593113,
              "full": 5798205849
            },
            "blake3": {
              "diagrams": "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0501",
              "standard": "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0502",
              "full": "5e0508d3fb2617ec90d54836ea1c2b5678901234efabcd5678901234efab0503"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/usda-preservation.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/usda-preservation.perg.torrent"
          }
        ]
      },
      {
        "id": 3,
        "slug": "shelter",
        "title": "Shelter, Construction & Craft",
        "description": "Carpentry, masonry, plumbing, heating, metallurgy, blacksmithing, and textiles.",
        "packs": [
          {
            "id": "survivor-library-craft",
            "title": "Survivor Library Pre-Industrial Craft & Artisan Manuals",
            "sources": "10,000+ OCR'd 1830-1925 artisan manuals: blacksmithing, foundry, mills, timber framing, masonry, glass, soap, textiles",
            "license": "CC0-1.0",
            "essential": true,
            "filename": "survivor-library-craft.perg",
            "sizes_bytes": {
              "diagrams": 8160437862,
              "standard": 17716740096,
              "full": 22548578304
            },
            "blake3": {
              "diagrams": "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0601",
              "standard": "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0602",
              "full": "6f0619e40c3728fda1e65947fb2d3c6789012345fabcde6789012345fabc0603"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/survivor-library-craft.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/survivor-library-craft.perg.torrent"
          },
          {
            "id": "appropedia-ose",
            "title": "Appropedia, Practical Action & Open Source Ecology",
            "sources": "Appropriate technology blueprints, earthbag & timber shelter, rocket stoves, kilns, and Global Village Construction Set",
            "license": "CC-BY-SA-4.0",
            "essential": true,
            "filename": "appropedia-ose.perg",
            "sizes_bytes": {
              "diagrams": 3328599654,
              "standard": 7301444403,
              "full": 9878424780
            },
            "blake3": {
              "diagrams": "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0701",
              "standard": "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0702",
              "full": "70072af51d48390eb2f76a580c3e4d7890123456abcdef7890123456abcd0703"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/appropedia-ose.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/appropedia-ose.perg.torrent"
          }
        ]
      },
      {
        "id": 4,
        "slug": "energy",
        "title": "Energy, Electronics & Comms",
        "description": "Solar and wind generation, batteries, electronics, amateur radio, and repair.",
        "packs": [
          {
            "id": "electronics-radio-ref",
            "title": "Amateur Radio, Off-Grid Power & Electronics Databooks",
            "sources": "Open antenna & HF/VHF radio handbooks, solar/battery sizing, 7400-series, transistor & op-amp databooks",
            "license": "CC0-1.0 / CC-BY-SA-4.0",
            "essential": true,
            "filename": "electronics-radio-ref.perg",
            "sizes_bytes": {
              "diagrams": 3650722201,
              "standard": 6657199308,
              "full": 9019431321
            },
            "blake3": {
              "diagrams": "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0801",
              "standard": "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0802",
              "full": "81083b062e594a1fc3087b691d4f5e8901234567bcdefa8901234567bcde0803"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/electronics-radio-ref.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/electronics-radio-ref.perg.torrent"
          },
          {
            "id": "stackexchange-ee-diy",
            "title": "Stack Exchange: Electronics, Radio & Practical DIY",
            "sources": "Electrical Engineering, Amateur Radio, Home Improvement, Gardening, and Sustainable Living Q&A archives",
            "license": "CC-BY-SA-4.0",
            "essential": false,
            "filename": "stackexchange-ee-diy.perg",
            "sizes_bytes": {
              "diagrams": 6979321856,
              "standard": 10093173145,
              "full": 11811160064
            },
            "blake3": {
              "diagrams": "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0901",
              "standard": "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0902",
              "full": "92094c173f6a5b20d4198c7a2e506f9012345678cdefab9012345678cdef0903"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/stackexchange-ee-diy.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/stackexchange-ee-diy.perg.torrent"
          }
        ]
      },
      {
        "id": 5,
        "slug": "engineering",
        "title": "Mechanical & Civil Engineering",
        "description": "Hand and machine tools, engines, hydraulics, pumps, structures, and rigging.",
        "packs": [
          {
            "id": "mechanical-field-manuals",
            "title": "Mechanical, Engines, Hydraulics & Civil Field Manuals",
            "sources": "Public-domain engineering & military field manuals: machine shop, pumps, rigging, bridges, small engines, and steam",
            "license": "CC0-1.0",
            "essential": true,
            "filename": "mechanical-field-manuals.perg",
            "sizes_bytes": {
              "diagrams": 5153960755,
              "standard": 10200547328,
              "full": 13743895347
            },
            "blake3": {
              "diagrams": "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1001",
              "standard": "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1002",
              "full": "a3105d28407b6c31e52a9d8b3f61700123456789defabc0123456789defa1003"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/mechanical-field-manuals.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/mechanical-field-manuals.perg.torrent"
          },
          {
            "id": "open-hardware-repair",
            "title": "Open Hardware & Mechanical Repair Guides",
            "sources": "Appropedia, Open Source Ecology, and open-licensed repair manuals for bicycles, generators, power tools, pumps, laptops, and household appliances",
            "license": "CC-BY-SA-4.0",
            "essential": false,
            "filename": "open-hardware-repair.perg",
            "sizes_bytes": {
              "diagrams": 3865470566,
              "standard": 9556302233,
              "full": 12348030976
            },
            "blake3": {
              "diagrams": "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1101",
              "standard": "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1102",
              "full": "b4116e39518c7d42f63bae9c4072811234567890efabcd1234567890efab1103"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/open-hardware-repair.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/open-hardware-repair.perg.torrent"
          }
        ]
      },
      {
        "id": 6,
        "slug": "science",
        "title": "Pure & Applied Sciences",
        "description": "Mathematics, physics, chemistry, biology, earth science, and astronomy.",
        "packs": [
          {
            "id": "openstax-libretexts-stem",
            "title": "OpenStax, LibreTexts & Open STEM Science Core",
            "sources": "OpenStax university & high-school STEM textbooks, LibreTexts problem sets, PhET HTML5 simulations, and CC-BY arXiv reference papers",
            "license": "CC-BY-4.0",
            "essential": false,
            "filename": "openstax-libretexts-stem.perg",
            "sizes_bytes": {
              "diagrams": 12025908428,
              "standard": 17609365913,
              "full": 22011707392
            },
            "blake3": {
              "diagrams": "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1201",
              "standard": "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1202",
              "full": "c5127f4a629d8e53074cbfad5183922345678901fabcde2345678901fabc1203"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/openstax-libretexts-stem.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/openstax-libretexts-stem.perg.torrent"
          },
          {
            "id": "nist-pubchem-ephemeris",
            "title": "NIST Constants, Steam Tables, PubChem & Star Ephemeris",
            "sources": "NIST physical constants, thermodynamic tables, PubChem core hazards & syntheses, and celestial navigation star charts",
            "license": "CC0-1.0",
            "essential": true,
            "filename": "nist-pubchem-ephemeris.perg",
            "sizes_bytes": {
              "diagrams": 3113851289,
              "standard": 4080218931,
              "full": 4509715660
            },
            "blake3": {
              "diagrams": "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1301",
              "standard": "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1302",
              "full": "d613805b73ae9f64185dc0be6294a33456789012abcdef3456789012abcd1303"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/nist-pubchem-ephemeris.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/nist-pubchem-ephemeris.perg.torrent"
          }
        ]
      },
      {
        "id": 7,
        "slug": "computing",
        "title": "Computing & Software Bootstraps",
        "description": "Operating systems, compilers, networking protocols, and hardware architectures.",
        "packs": [
          {
            "id": "bootstrap-os-compilers",
            "title": "Collapse OS, Linux, GCC/LLVM/Rustc & POSIX Bootstrap Vault",
            "sources": "Collapse OS, Dusk OS, Linux LTS, GCC/LLVM/Rustc/Musl/BusyBox/SQLite/Git sources, man pages, IETF RFCs, ARM/x86/RISC-V ISAs",
            "license": "MIT / Apache-2.0 / CC0-1.0",
            "essential": false,
            "filename": "bootstrap-os-compilers.perg",
            "sizes_bytes": {
              "diagrams": 10522669875,
              "standard": 11166914969,
              "full": 12025908428
            },
            "blake3": {
              "diagrams": "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1401",
              "standard": "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1402",
              "full": "e714916c84bfa075296ed1cf73a5b44567890123bcdefa4567890123bcde1403"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/bootstrap-os-compilers.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/bootstrap-os-compilers.perg.torrent"
          },
          {
            "id": "stackoverflow-unix-qa",
            "title": "Stack Overflow, Server Fault & Unix/Linux Curated Q&A",
            "sources": "Curated systems programming, C/Rust/Python, networking, SQL, and Linux administration answers",
            "license": "CC-BY-SA-4.0",
            "essential": false,
            "filename": "stackoverflow-unix-qa.perg",
            "sizes_bytes": {
              "diagrams": 14495514624,
              "standard": 16106127360,
              "full": 16965120819
            },
            "blake3": {
              "diagrams": "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1501",
              "standard": "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1502",
              "full": "f815a27d95c0b1863a7fe2d084b6c55678901234cdefab5678901234cdef1503"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/stackoverflow-unix-qa.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/stackoverflow-unix-qa.perg.torrent"
          }
        ]
      },
      {
        "id": 8,
        "slug": "culture",
        "title": "Literature, History, Law & Languages",
        "description": "Literature, world history, law and governance, philosophy, languages, and music.",
        "packs": [
          {
            "id": "gutenberg-standard-ebooks",
            "title": "Project Gutenberg & Standard Ebooks World Library",
            "sources": "70,000+ classic books, world philosophy, history, sacred texts, constitutions, and foundational legal codes",
            "license": "CC0-1.0",
            "essential": false,
            "filename": "gutenberg-standard-ebooks.perg",
            "sizes_bytes": {
              "diagrams": 13314398617,
              "standard": 19542101196,
              "full": 24159191040
            },
            "blake3": {
              "diagrams": "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1601",
              "standard": "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1602",
              "full": "0916b38ea6d1c2974b80f3e195c7d66789012345defabc6789012345defa1603"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/gutenberg-standard-ebooks.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/gutenberg-standard-ebooks.perg.torrent"
          },
          {
            "id": "wiktionary-fsi-music",
            "title": "Wiktionary, FSI Language Courses & Sheet Music",
            "sources": "Multilingual Wiktionary lexicons, Foreign Service Institute language primers, Mutopia/IMSLP MusicXML & SVG scores",
            "license": "CC-BY-SA-4.0 / CC0-1.0",
            "essential": false,
            "filename": "wiktionary-fsi-music.perg",
            "sizes_bytes": {
              "diagrams": 4939212390,
              "standard": 8053063680,
              "full": 12670153523
            },
            "blake3": {
              "diagrams": "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1701",
              "standard": "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1702",
              "full": "1a17c49fb7e2d3a85c9104f2a6d8e77890123456efabcd7890123456efab1703"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/wiktionary-fsi-music.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/wiktionary-fsi-music.perg.torrent"
          }
        ]
      },
      {
        "id": 9,
        "slug": "education",
        "title": "Education & Teaching",
        "description": "Textbooks, curricula, pedagogy, and general reference works.",
        "packs": [
          {
            "id": "wikipedia-simple",
            "title": "Simple English Wikipedia & Pocket Reference",
            "sources": "Simple English Wikipedia distilled for rapid reading, youth education, and 64 GB Pocket Vaults",
            "license": "CC-BY-SA-4.0",
            "essential": true,
            "filename": "wikipedia-simple.perg",
            "sizes_bytes": {
              "diagrams": 2791728742,
              "standard": 5798205849,
              "full": 8375186227
            },
            "blake3": {
              "diagrams": "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1801",
              "standard": "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1802",
              "full": "2b18d5a0c8f3e4b96da21503b7e9f88901234567fabcde8901234567fabc1803"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/wikipedia-simple.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/wikipedia-simple.perg.torrent"
          },
          {
            "id": "wikipedia-full",
            "title": "Full Wikipedia, Wikibooks, Wikiversity & Wikivoyage",
            "sources": "Complete English Wikipedia + sister Wikimedia reference projects in topic-sorted solid Zstd blocks",
            "license": "CC-BY-SA-4.0",
            "essential": false,
            "filename": "wikipedia-full.perg",
            "sizes_bytes": {
              "diagrams": 23085449216,
              "standard": 62277025792,
              "full": 79456894976
            },
            "blake3": {
              "diagrams": "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1901",
              "standard": "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1902",
              "full": "3c19e6b1d904f5ca7eb32614c8fa099012345678abcdef9012345678abcd1903"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/wikipedia-full.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/wikipedia-full.perg.torrent"
          },
          {
            "id": "open-skills-video",
            "title": "Public-Domain & Open Instructional Video + Transcripts",
            "sources": "Public-domain & CC-BY hands-on STEM, clinical procedures, welding, carpentry, engine repair & farming videos (VTT transcripts in diagrams; 480p companion .media/*.mp4 in full)",
            "license": "CC-BY-4.0 / CC0-1.0",
            "essential": false,
            "filename": "open-skills-video.perg",
            "sizes_bytes": {
              "diagrams": 644245094,
              "standard": 4080218931,
              "full": 198642237440
            },
            "blake3": {
              "diagrams": "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2001",
              "standard": "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2002",
              "full": "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2003"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/open-skills-video.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/open-skills-video.perg.torrent",
            "media_files": [
              {
                "id": "open-skills-video-first-aid-tourniquet",
                "filename": "open-skills-video.media/first-aid-tourniquet-480p.mp4",
                "size_bytes": 18874368,
                "blake3": "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2011",
                "urls": [
                  "https://archive.org/download/pergamon-packs/open-skills-video.media/first-aid-tourniquet-480p.mp4"
                ],
                "torrent": "https://archive.org/download/pergamon-packs/open-skills-video.media-first-aid-tourniquet-480p.mp4.torrent"
              },
              {
                "id": "open-skills-video-biosand-water-filter",
                "filename": "open-skills-video.media/biosand-water-filter-480p.mp4",
                "size_bytes": 24117248,
                "blake3": "4d20f7c2ea1506db8fc43725d90b1a0123456789bcdefa0123456789bcde2012",
                "urls": [
                  "https://archive.org/download/pergamon-packs/open-skills-video.media/biosand-water-filter-480p.mp4"
                ],
                "torrent": "https://archive.org/download/pergamon-packs/open-skills-video.media-biosand-water-filter-480p.mp4.torrent"
              }
            ]
          }
        ]
      },
      {
        "id": 10,
        "slug": "local",
        "title": "Local & Community",
        "description": "Offline maps, local field notes, community wikis, and personal uploads.",
        "packs": [
          {
            "id": "natural-earth-gazetteer",
            "title": "Natural Earth Gazetteer & Emergency Field Sheets",
            "sources": "Global offline place gazetteer, elevation lookup, printable survival checklists, and local community wiki templates",
            "license": "CC0-1.0 / ODbL-1.0",
            "essential": true,
            "filename": "natural-earth-gazetteer.perg",
            "sizes_bytes": {
              "diagrams": 2040109465,
              "standard": 3650722201,
              "full": 5153960755
            },
            "blake3": {
              "diagrams": "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2101",
              "standard": "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2102",
              "full": "5e2108d3fb2617ec90d54836ea1c2b1234567890cdefab1234567890cdef2103"
            },
            "urls": [
              "https://archive.org/download/pergamon-packs/natural-earth-gazetteer.perg"
            ],
            "torrent": "https://archive.org/download/pergamon-packs/natural-earth-gazetteer.perg.torrent"
          }
        ]
      }
    ],
    "regions": [
      {
        "id": "world-overview",
        "name": "World Overview Atlas",
        "detail": "Zoom 0-10 global vector tiles, major highways, hydrography & coastlines",
        "license": "ODbL-1.0",
        "filename": "osm-world-overview.perg-map",
        "size_bytes": 4080218931,
        "blake3": "6f3019e40c3728fda1e65947fb2d3c2345678901defabc2345678901defa3001",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-world-overview.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-world-overview.perg-map.torrent"
      },
      {
        "id": "north-america",
        "name": "North America",
        "detail": "Zoom 0-14 streets, trails, water sources, hospitals & topographic contours",
        "license": "ODbL-1.0",
        "filename": "osm-north-america.perg-map",
        "size_bytes": 17716740096,
        "blake3": "70312af51d48390eb2f76a580c3e4d3456789012efabcd3456789012efab3101",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-north-america.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-north-america.perg-map.torrent"
      },
      {
        "id": "europe",
        "name": "Europe",
        "detail": "Zoom 0-14 roads, rail, rural footpaths, waterways & elevation contours",
        "license": "ODbL-1.0",
        "filename": "osm-europe.perg-map",
        "size_bytes": 19542101196,
        "blake3": "81323b062e594a1fc3087b691d4f5e4567890123fabcde4567890123fabc3201",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-europe.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-europe.perg-map.torrent"
      },
      {
        "id": "asia",
        "name": "Asia",
        "detail": "Zoom 0-14 settlements, transit corridors, rivers & mountain topography",
        "license": "ODbL-1.0",
        "filename": "osm-asia.perg-map",
        "size_bytes": 21260088115,
        "blake3": "92334c173f6a5b20d4198c7a2e506f5678901234abcdef5678901234abcd3301",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-asia.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-asia.perg-map.torrent"
      },
      {
        "id": "africa",
        "name": "Africa",
        "detail": "Zoom 0-14 towns, rural roads, wells, clinics & elevation contours",
        "license": "ODbL-1.0",
        "filename": "osm-africa.perg-map",
        "size_bytes": 7945689497,
        "blake3": "a3345d28407b6c31e52a9d8b3f61706789012345bcdefa6789012345bcde3401",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-africa.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-africa.perg-map.torrent"
      },
      {
        "id": "south-america",
        "name": "South America",
        "detail": "Zoom 0-14 cities, regional tracks, river basins & Andean contours",
        "license": "ODbL-1.0",
        "filename": "osm-south-america.perg-map",
        "size_bytes": 6657199308,
        "blake3": "b4356e39518c7d42f63bae9c4072817890123456cdefab7890123456cdef3501",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-south-america.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-south-america.perg-map.torrent"
      },
      {
        "id": "oceania",
        "name": "Oceania",
        "detail": "Zoom 0-14 Australia, New Zealand, Pacific islands, reefs & contours",
        "license": "ODbL-1.0",
        "filename": "osm-oceania.perg-map",
        "size_bytes": 3328599654,
        "blake3": "c5367f4a629d8e53074cbfad5183928901234567defabc8901234567defa3601",
        "urls": [
          "https://archive.org/download/pergamon-maps/osm-oceania.perg-map"
        ],
        "torrent": "https://archive.org/download/pergamon-maps/osm-oceania.perg-map.torrent"
      }
    ],
    "languages": [
      {
        "code": "en",
        "name": "English",
        "native": "English",
        "included_in_base": true,
        "pack": null
      },
      {
        "code": "es",
        "name": "Spanish",
        "native": "Español",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-es",
          "filename": "pergamon-core-es.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 9126805504,
            "standard": 15247133900,
            "full": 20937965568
          },
          "blake3": {
            "diagrams": "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4001",
            "standard": "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4002",
            "full": "d640805b73ae9f64185dc0be6294a39012345678efabcd9012345678efab4003"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-es.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-es.perg.torrent"
        }
      },
      {
        "code": "fr",
        "name": "French",
        "native": "Français",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-fr",
          "filename": "pergamon-core-fr.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 8804682956,
            "standard": 14602888806,
            "full": 19864223744
          },
          "blake3": {
            "diagrams": "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4101",
            "standard": "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4102",
            "full": "e741916c84bfa075296ed1cf73a5b40123456789fabcde0123456789fabc4103"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-fr.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-fr.perg.torrent"
        }
      },
      {
        "code": "de",
        "name": "German",
        "native": "Deutsch",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-de",
          "filename": "pergamon-core-de.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 9448928051,
            "standard": 15676630630,
            "full": 21260088115
          },
          "blake3": {
            "diagrams": "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4201",
            "standard": "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4202",
            "full": "f842a27d95c0b1863a7fe2d084b6c51234567890abcdef1234567890abcd4203"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-de.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-de.perg.torrent"
        }
      },
      {
        "code": "pt",
        "name": "Portuguese",
        "native": "Português",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-pt",
          "filename": "pergamon-core-pt.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 6120328396,
            "standard": 10307921510,
            "full": 14173392076
          },
          "blake3": {
            "diagrams": "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4301",
            "standard": "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4302",
            "full": "0943b38ea6d1c2974b80f3e195c7d62345678901bcdefa2345678901bcde4303"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-pt.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-pt.perg.torrent"
        }
      },
      {
        "code": "ar",
        "name": "Arabic",
        "native": "العربية",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-ar",
          "filename": "pergamon-core-ar.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 5583457484,
            "standard": 9341553868,
            "full": 12884901888
          },
          "blake3": {
            "diagrams": "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4401",
            "standard": "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4402",
            "full": "1a44c49fb7e2d3a85c9104f2a6d8e73456789012cdefab3456789012cdef4403"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-ar.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-ar.perg.torrent"
        }
      },
      {
        "code": "zh",
        "name": "Chinese",
        "native": "中文",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-zh",
          "filename": "pergamon-core-zh.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 7516192768,
            "standard": 12455405158,
            "full": 16857746636
          },
          "blake3": {
            "diagrams": "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4501",
            "standard": "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4502",
            "full": "2b45d5a0c8f3e4b96da21503b7e9f84567890123defabc4567890123defa4503"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-zh.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-zh.perg.torrent"
        }
      },
      {
        "code": "hi",
        "name": "Hindi",
        "native": "हिन्दी",
        "included_in_base": false,
        "pack": {
          "id": "lang-core-hi",
          "filename": "pergamon-core-hi.perg",
          "license": "CC-BY-SA-4.0",
          "sizes_bytes": {
            "diagrams": 4080218931,
            "standard": 6979321856,
            "full": 9663676416
          },
          "blake3": {
            "diagrams": "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4601",
            "standard": "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4602",
            "full": "3c46e6b1d904f5ca7eb32614c8fa095678901234efabcd5678901234efab4603"
          },
          "urls": [
            "https://archive.org/download/pergamon-packs/pergamon-core-hi.perg"
          ],
          "torrent": "https://archive.org/download/pergamon-packs/pergamon-core-hi.perg.torrent"
        }
      }
    ],
    "keeper_models": [
      {
        "id": "none",
        "name": "Tier 0: Pure Index (No AI)",
        "tier": "tier0",
        "tier_num": 0,
        "tier_label": "Tier 0 — Pure Index",
        "quant": "Deterministic FTS5 + BM25",
        "ram_label": "0 MB AI",
        "min_ram_gb": 0.5,
        "tok_s": "Instant",
        "capability": "Zero AI overhead. Full unified search, 10-Pillar taxonomy, maps, study notes, and local wiki on any hardware.",
        "license": "AGPL-3.0",
        "filename": null,
        "size_bytes": 0,
        "blake3": null,
        "urls": [],
        "torrent": null
      },
      {
        "id": "smollm2-360m",
        "name": "SmolLM2-360M",
        "tier": "tier1",
        "tier_num": 1,
        "tier_label": "Tier 1 — Micro Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~380 MB RAM",
        "min_ram_gb": 0.5,
        "tok_s": "~7-11 tok/s (Pi 3)",
        "capability": "Ultra-light query expansion, short paragraph summaries, and single-excerpt Q&A (512-1024 ctx).",
        "license": "Apache-2.0",
        "filename": "smollm2-360m-instruct-q4_k_m.gguf",
        "size_bytes": 284164096,
        "blake3": "4d50f7c2ea1506db8fc43725d90b1a6789012345fabcde6789012345fabc5001",
        "urls": [
          "https://archive.org/download/pergamon-models/smollm2-360m-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/smollm2-360m-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "qwen2.5-0.5b",
        "name": "Qwen2.5-0.5B",
        "tier": "tier1",
        "tier_num": 1,
        "tier_label": "Tier 1 — Micro Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~480 MB RAM",
        "min_ram_gb": 1,
        "tok_s": "~5-8 tok/s (Pi 3)",
        "capability": "Strong instruction following for 1 GB boards: grounded 1-passage Q&A, keyword extraction, and citation links.",
        "license": "Apache-2.0",
        "filename": "qwen2.5-0.5b-instruct-q4_k_m.gguf",
        "size_bytes": 438304768,
        "blake3": "5e5108d3fb2617ec90d54836ea1c2b7890123456abcdef7890123456abcd5101",
        "urls": [
          "https://archive.org/download/pergamon-models/qwen2.5-0.5b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/qwen2.5-0.5b-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "smollm2-1.7b",
        "name": "SmolLM2-1.7B",
        "tier": "tier2",
        "tier_num": 2,
        "tier_label": "Tier 2 — Compact Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~1.5 GB RAM",
        "min_ram_gb": 4,
        "tok_s": "~10-16 tok/s (Pi 4)",
        "capability": "Fast Apache-2.0 multi-passage synthesis across 3 retrieved excerpts with concise inline citations.",
        "license": "Apache-2.0",
        "filename": "smollm2-1.7b-instruct-q4_k_m.gguf",
        "size_bytes": 1116691496,
        "blake3": "6f5219e40c3728fda1e65947fb2d3c8901234567bcdefa8901234567bcde5201",
        "urls": [
          "https://archive.org/download/pergamon-models/smollm2-1.7b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/smollm2-1.7b-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "qwen2.5-1.5b",
        "name": "Qwen2.5-1.5B",
        "tier": "tier2",
        "tier_num": 2,
        "tier_label": "Tier 2 — Compact Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~1.6 GB RAM",
        "min_ram_gb": 4,
        "tok_s": "~9-14 tok/s (Pi 4)",
        "capability": "Step-by-step repair and clinical manual walkthroughs grounded across 3-5 passages with strict citations.",
        "license": "Apache-2.0",
        "filename": "qwen2.5-1.5b-instruct-q4_k_m.gguf",
        "size_bytes": 1181116006,
        "blake3": "70532af51d48390eb2f76a580c3e4d9012345678cdefab9012345678cdef5301",
        "urls": [
          "https://archive.org/download/pergamon-models/qwen2.5-1.5b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/qwen2.5-1.5b-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "qwen2.5-7b",
        "name": "Qwen2.5-7B",
        "tier": "tier3",
        "tier_num": 3,
        "tier_label": "Tier 3 — Scholar Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~5.8 GB RAM",
        "min_ram_gb": 8,
        "tok_s": "~8-14 tok/s (Pi 5) / 25+ tok/s (PC)",
        "capability": "Deep research librarian: multi-hop cross-pack synthesis, STEM tutoring, and drafting local community wiki pages.",
        "license": "Apache-2.0",
        "filename": "qwen2.5-7b-instruct-q4_k_m.gguf",
        "size_bytes": 5025111736,
        "blake3": "81543b062e594a1fc3087b691d4f5e0123456789defabc0123456789defa5401",
        "urls": [
          "https://archive.org/download/pergamon-models/qwen2.5-7b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/qwen2.5-7b-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "qwen2.5-14b",
        "name": "Qwen2.5-14B",
        "tier": "tier3",
        "tier_num": 3,
        "tier_label": "Tier 3 — Scholar Keeper",
        "quant": "Q4_K_M",
        "ram_label": "~10.2 GB RAM",
        "min_ram_gb": 16,
        "tok_s": "~12-24 tok/s (Mini PC)",
        "capability": "High-accuracy Apache-2.0 long-context RAG across medical, engineering, and historical packs with strong reasoning.",
        "license": "Apache-2.0",
        "filename": "qwen2.5-14b-instruct-q4_k_m.gguf",
        "size_bytes": 9663676416,
        "blake3": "92554c173f6a5b20d4198c7a2e506f1234567890efabcd1234567890efab5501",
        "urls": [
          "https://archive.org/download/pergamon-models/qwen2.5-14b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/qwen2.5-14b-instruct-q4_k_m.gguf.torrent"
      },
      {
        "id": "qwen2.5-32b",
        "name": "Qwen2.5-32B",
        "tier": "tier4",
        "tier_num": 4,
        "tier_label": "Tier 4 — Archivist Suite",
        "quant": "Q4_K_M",
        "ram_label": "~22.5 GB RAM",
        "min_ram_gb": 32,
        "tok_s": "~18-45 tok/s (Homelab / GPU)",
        "capability": "Full archival research station: complex multi-book synthesis, code bootstrapping, and deep technical verification.",
        "license": "Apache-2.0",
        "filename": "qwen2.5-32b-instruct-q4_k_m.gguf",
        "size_bytes": 21313775206,
        "blake3": "a3565d28407b6c31e52a9d8b3f61702345678901fabcde2345678901fabc5601",
        "urls": [
          "https://archive.org/download/pergamon-models/qwen2.5-32b-instruct-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/qwen2.5-32b-instruct-q4_k_m.gguf.torrent"
      }
    ],
    "keeper_specialists": [
      {
        "id": "whisper-base",
        "name": "Whisper-base",
        "role": "Offline Voice Search & Audio Transcription",
        "ram_label": "~350 MB RAM",
        "min_ram_gb": 4,
        "tok_s": "Real-time (CPU)",
        "license": "MIT",
        "filename": "whisper-base-q5_1.gguf",
        "size_bytes": 155189248,
        "blake3": "b4606e39518c7d42f63bae9c4072813456789012abcdef3456789012abcd6001",
        "urls": [
          "https://archive.org/download/pergamon-models/whisper-base-q5_1.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/whisper-base-q5_1.gguf.torrent"
      },
      {
        "id": "opus-mt",
        "name": "Opus-MT",
        "role": "Offline Pack & Passage Translation",
        "ram_label": "~900 MB RAM",
        "min_ram_gb": 4,
        "tok_s": "~40+ tok/s (CPU)",
        "license": "CC-BY-4.0 / MIT",
        "filename": "opus-mt-multi-q8_0.gguf",
        "size_bytes": 650117120,
        "blake3": "c5617f4a629d8e53074cbfad5183924567890123bcdefa4567890123bcde6101",
        "urls": [
          "https://archive.org/download/pergamon-models/opus-mt-multi-q8_0.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/opus-mt-multi-q8_0.gguf.torrent"
      },
      {
        "id": "moondream-vision",
        "name": "Moondream-Vision",
        "role": "Plant, Rash & Schematic Photo Identification",
        "ram_label": "~2.2 GB RAM",
        "min_ram_gb": 8,
        "tok_s": "~4-12 tok/s",
        "license": "Apache-2.0",
        "filename": "moondream2-vision-q4_k_m.gguf",
        "size_bytes": 1524713390,
        "blake3": "d662805b73ae9f64185dc0be6294a35678901234cdefab5678901234cdef6201",
        "urls": [
          "https://archive.org/download/pergamon-models/moondream2-vision-q4_k_m.gguf"
        ],
        "torrent": "https://archive.org/download/pergamon-models/moondream2-vision-q4_k_m.gguf.torrent"
      }
    ]
  };

  var catalog = FALLBACK_CATALOG;
  var toastTimer = null;
  var cmdToastTimer = null;

  var state = createDefaultState(catalog);

  /* ========================================================================
     STATE HELPERS
     ======================================================================== */
  function getAllPackIds(cat) {
    var ids = [];
    (cat.pillars || []).forEach(function (pillar) {
      (pillar.packs || []).forEach(function (pack) {
        ids.push(pack.id);
      });
    });
    return ids;
  }

  function getActiveBuild() {
    for (var i = 0; i < BUILD_TIERS.length; i++) {
      if (BUILD_TIERS[i].id === state.buildId) return BUILD_TIERS[i];
    }
    return BUILD_TIERS[0];
  }

  function getPackDisplay(pack, mediaTier) {
    if (pack.id === "open-skills-video") {
      if (mediaTier === "diagrams") {
        return {
          title: "Instructional Video Transcripts",
          sources:
            "Searchable VTT transcripts for STEM, clinical procedures, welding, carpentry, engine repair, and farming videos."
        };
      }
      if (mediaTier === "standard") {
        return {
          title: "Instructional Video Transcripts & Keyframes",
          sources:
            "Searchable VTT transcripts paired with diagnostic keyframes for STEM, clinical, welding, carpentry, and repair skills."
        };
      }
      return {
        title: "Instructional Video Library (480p)",
        sources:
          "Hands-on 480p STEM, clinical procedures, welding, carpentry, engine repair, and farming videos with searchable transcripts."
      };
    }
    return { title: pack.title, sources: pack.sources };
  }

  function createDefaultState(cat) {
    return {
      buildId: DEFAULT_BUILD_ID,
      selectedPackIds: new Set(getAllPackIds(cat)),
      selectedRegions: new Set(["world-overview", "north-america"]),
      selectedLanguages: new Set(["en"]),
      expandedPillars: new Set()
    };
  }

  function isDefaultState() {
    if (state.buildId !== DEFAULT_BUILD_ID) return false;
    var allPacks = getAllPackIds(catalog);
    if (state.selectedPackIds.size !== allPacks.length) return false;
    for (var i = 0; i < allPacks.length; i++) {
      if (!state.selectedPackIds.has(allPacks[i])) return false;
    }
    if (
      state.selectedRegions.size !== 2 ||
      !state.selectedRegions.has("world-overview") ||
      !state.selectedRegions.has("north-america")
    ) {
      return false;
    }
    if (state.selectedLanguages.size !== 1 || !state.selectedLanguages.has("en")) {
      return false;
    }
    return true;
  }

  function formatSize(bytes) {
    if (!bytes || bytes <= 0) return "0.0 GB";
    if (bytes < GIB) {
      return Math.round(bytes / MIB) + " MB";
    }
    var gb = bytes / GIB;
    return gb >= 100 ? gb.toFixed(1) + " GB" : gb.toFixed(1) + " GB";
  }

  function formatShortSize(bytes) {
    if (!bytes || bytes <= 0) return "0.0 GB";
    if (bytes < GIB) {
      return Math.round(bytes / MIB) + " MB";
    }
    return (bytes / GIB).toFixed(1) + " GB";
  }

  function getOrderedRegions() {
    var out = [];
    (catalog.regions || []).forEach(function (r) {
      if (state.selectedRegions.has(r.id)) out.push(r.id);
    });
    return out;
  }

  function getOrderedLanguages() {
    var out = ["en"];
    (catalog.languages || []).forEach(function (l) {
      if (l.code !== "en" && state.selectedLanguages.has(l.code)) {
        out.push(l.code);
      }
    });
    return out;
  }

  function computeUsageForBuild(build) {
    var mediaTier = build.mediaTier;
    var packBytes = 0;
    var mapBytes = 0;
    var langBytes = 0;
    var packCount = 0;
    var totalPackCount = 0;
    var files = [];

    (catalog.pillars || []).forEach(function (pillar) {
      (pillar.packs || []).forEach(function (pack) {
        totalPackCount += 1;
        if (!state.selectedPackIds.has(pack.id)) return;
        packCount += 1;
        var sz = (pack.sizes_bytes && pack.sizes_bytes[mediaTier]) || 0;
        var hash = (pack.blake3 && pack.blake3[mediaTier]) || "";
        packBytes += sz;
        files.push({
          id: pack.id,
          kind: "pack",
          filename: pack.filename,
          size_bytes: sz,
          blake3: hash,
          urls: pack.urls || [],
          torrent: pack.torrent || null
        });
        if (mediaTier === "full" && Array.isArray(pack.media_files)) {
          pack.media_files.forEach(function (mf) {
            files.push({
              id: mf.id,
              kind: "media",
              filename: mf.filename,
              size_bytes: mf.size_bytes || 0,
              blake3: mf.blake3 || "",
              urls: mf.urls || [],
              torrent: mf.torrent || null
            });
          });
        }
      });
    });

    (catalog.regions || []).forEach(function (region) {
      if (!state.selectedRegions.has(region.id)) return;
      mapBytes += region.size_bytes || 0;
      files.push({
        id: "map-" + region.id,
        kind: "map",
        filename: region.filename,
        size_bytes: region.size_bytes || 0,
        blake3: region.blake3 || "",
        urls: region.urls || [],
        torrent: region.torrent || null
      });
    });

    (catalog.languages || []).forEach(function (lang) {
      if (lang.included_in_base || !lang.pack) return;
      if (!state.selectedLanguages.has(lang.code)) return;
      var sz = (lang.pack.sizes_bytes && lang.pack.sizes_bytes[mediaTier]) || 0;
      var hash = (lang.pack.blake3 && lang.pack.blake3[mediaTier]) || "";
      langBytes += sz;
      files.push({
        id: lang.pack.id,
        kind: "pack",
        filename: lang.pack.filename,
        size_bytes: sz,
        blake3: hash,
        urls: lang.pack.urls || [],
        torrent: lang.pack.torrent || null
      });
    });

    var totalBytes = packBytes + mapBytes + langBytes;

    return {
      build: build,
      packBytes: packBytes,
      mapBytes: mapBytes,
      langBytes: langBytes,
      totalBytes: totalBytes,
      packCount: packCount,
      totalPackCount: totalPackCount,
      fileCount: files.length,
      fitsDrive: totalBytes <= build.usableBytes,
      isEmpty: files.length === 0,
      allFiles: files
    };
  }

  function computeUsage() {
    return computeUsageForBuild(getActiveBuild());
  }

  /* ========================================================================
     MANIFEST GENERATION (vault-manifest.toml v1)
     ======================================================================== */
  function tomlString(val) {
    return (
      '"' +
      String(val)
        .replace(/\\/g, "\\\\")
        .replace(/"/g, '\\"')
        .replace(/\n/g, "\\n")
        .replace(/\r/g, "\\r") +
      '"'
    );
  }

  function tomlStringArray(arr) {
    return "[" + arr.map(tomlString).join(", ") + "]";
  }

  function buildCliCommand() {
    return "pergamon-get --manifest vault-manifest.toml --dest " + DEFAULT_DEST;
  }

  function generateManifestToml(usage) {
    var langs = getOrderedLanguages();
    var regs = getOrderedRegions();
    var lines = [];

    lines.push("# Pergamon Vault Manifest — generated by Build your vault");
    lines.push("# Estimated download: " + formatSize(usage.totalBytes) + " (" + usage.fileCount + " files)");
    lines.push("# Run: " + buildCliCommand());
    lines.push("");
    var build = usage.build;
    lines.push("manifest_version = 1");
    lines.push("profile = " + tomlString(DEFAULT_PROFILE));
    lines.push("storage_budget_gb = " + build.driveGb);
    lines.push("media_tier = " + tomlString(build.mediaTier));
    lines.push("languages = " + tomlStringArray(langs));
    lines.push("regions = " + tomlStringArray(regs));
    lines.push("");
    lines.push("[keeper]");
    lines.push("enabled = false");
    lines.push('tier = "tier0"');

    if (usage.allFiles.length === 0) {
      lines.push("");
      lines.push("# No packs or maps selected.");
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
        if (file.torrent) {
          lines.push("torrent = " + tomlString(file.torrent));
        }
      });
    }

    return lines.join("\n") + "\n";
  }

  /* ========================================================================
     RENDERING
     ======================================================================== */
  function describeSelectedRegions() {
    var names = [];
    (catalog.regions || []).forEach(function (r) {
      if (state.selectedRegions.has(r.id)) {
        names.push(r.id === "world-overview" ? "World" : r.name);
      }
    });
    if (names.length === 0) return "None";
    if (names.length <= 2) return names.join(", ");
    return names.slice(0, 2).join(", ") + " +" + (names.length - 2);
  }

  function describeSelectedLanguages() {
    var names = [];
    (catalog.languages || []).forEach(function (l) {
      if (l.code === "en" || state.selectedLanguages.has(l.code)) {
        names.push(l.name);
      }
    });
    if (names.length <= 2) return names.join(", ");
    return names.slice(0, 2).join(", ") + " +" + (names.length - 2);
  }

  function renderBuilds() {
    var grid = document.getElementById("builds-grid");
    if (!grid) return;

    grid.textContent = "";

    BUILD_TIERS.forEach(function (build) {
      var selected = state.buildId === build.id;
      var est = computeUsageForBuild(build);

      var card = document.createElement("button");
      card.type = "button";
      card.className = "ark-build-card" + (selected ? " is-selected" : "");
      card.setAttribute("role", "radio");
      card.setAttribute("aria-checked", selected ? "true" : "false");

      var top = document.createElement("div");
      top.className = "ark-build-top";

      var sz = document.createElement("span");
      sz.className = "ark-build-size mono";
      sz.textContent = build.label;

      var tag = document.createElement("span");
      tag.className = "ark-build-tag mono";
      tag.textContent = selected ? "Selected" : build.tag;

      top.appendChild(sz);
      top.appendChild(tag);

      var summary = document.createElement("p");
      summary.className = "ark-build-summary";
      summary.textContent = build.summary;

      var estLine = document.createElement("div");
      estLine.className = "ark-build-est mono";
      estLine.textContent = "~" + formatSize(est.totalBytes) + " download";

      card.appendChild(top);
      card.appendChild(summary);
      card.appendChild(estLine);

      card.addEventListener("click", function () {
        state.buildId = build.id;
        renderAll();
      });

      grid.appendChild(card);
    });
  }

  var REGION_SHORT_CODES = {
    "north-america": "NA",
    "europe": "EU",
    "asia": "AS",
    "africa": "AF",
    "south-america": "SA",
    "oceania": "OC"
  };

  function encodeVaultCode(usage) {
    var buildId = usage.build.id;
    var sizeTag =
      buildId === "256"
        ? "256G"
        : buildId === "512"
          ? "512G"
          : buildId === "1000"
            ? "1TB"
            : "CUSTOM";

    var regs = getOrderedRegions().filter(function (id) {
      return id !== "world-overview";
    });
    var regionTag = regs.length ? REGION_SHORT_CODES[regs[0]] || "GLB" : "GLB";

    var langs = getOrderedLanguages();
    var extraLang = langs.find(function (code) {
      return code !== "en";
    });
    var langTag = (extraLang || langs[0] || "en").toUpperCase();

    var packTag =
      usage.packCount === 0 || usage.packCount >= 20
        ? "ALL"
        : "P" + String(usage.packCount);

    return sizeTag + "-" + regionTag + "-" + langTag + "-" + packTag;
  }

  function buildDeepLink(vaultCode) {
    return "pergamon://vault/" + vaultCode;
  }

  function detectHostOsLabel() {
    var ua = (navigator.userAgent || "").toLowerCase();
    var plat = (navigator.platform || "").toLowerCase();
    if (plat.indexOf("mac") !== -1 || ua.indexOf("mac os") !== -1) return "macOS";
    if (plat.indexOf("win") !== -1 || ua.indexOf("windows") !== -1) return "Windows";
    if (plat.indexOf("linux") !== -1 || ua.indexOf("linux") !== -1) return "Linux";
    return null;
  }

  function renderHeroAndSummary(usage) {
    var build = usage.build;
    var isDef = isDefaultState();
    var sizeText = formatSize(usage.totalBytes);
    var vaultCode = encodeVaultCode(usage);
    var deepLink = buildDeepLink(vaultCode);

    // Hero card
    var heroKicker = document.getElementById("hero-build-kicker");
    var heroSize = document.getElementById("hero-size");
    var heroCode = document.getElementById("hero-vault-code");
    var heroRegions = document.getElementById("hero-regions");
    var heroLangs = document.getElementById("hero-langs");
    var heroPacks = document.getElementById("hero-packs");
    var heroFit = document.getElementById("hero-fit-badge");
    var heroOpen = document.getElementById("btn-hero-open");

    if (heroKicker) {
      heroKicker.textContent = build.label + (isDef ? " default vault" : " vault plan");
    }
    if (heroSize) heroSize.textContent = sizeText;
    if (heroCode) heroCode.textContent = vaultCode;
    if (heroRegions) heroRegions.textContent = describeSelectedRegions();
    if (heroLangs) heroLangs.textContent = describeSelectedLanguages();
    if (heroPacks) heroPacks.textContent = usage.packCount + " of " + usage.totalPackCount + " selected";
    if (heroFit) {
      heroFit.textContent = usage.isEmpty
        ? "Nothing selected"
        : usage.fitsDrive
          ? "Fits " + build.label + " drive"
          : "Over " + build.label + " drive";
      heroFit.classList.toggle("is-over", !usage.fitsDrive && !usage.isEmpty);
    }
    if (heroOpen) {
      heroOpen.href = deepLink;
      heroOpen.setAttribute("aria-disabled", usage.isEmpty ? "true" : "false");
    }

    // Sidebar summary card
    var sumSize = document.getElementById("summary-size");
    var sumSub = document.getElementById("summary-sub");
    var sumPill = document.getElementById("summary-fit-pill");
    var sumPacks = document.getElementById("sum-packs");
    var sumMaps = document.getElementById("sum-maps");
    var sumLangs = document.getElementById("sum-langs");
    var sumFiles = document.getElementById("sum-files");
    var sumCode = document.getElementById("sum-vault-code");
    var resetBtn = document.getElementById("btn-reset-defaults");
    var sideOpen = document.getElementById("btn-sidebar-open");
    var sideCopyCode = document.getElementById("btn-sidebar-copy-code");
    var openImager = document.getElementById("btn-open-imager");
    var copyVaultCodeBtn = document.getElementById("btn-copy-vault-code");
    var dlBtn = document.getElementById("btn-download-manifest");
    var copyBtn = document.getElementById("btn-copy-manifest");

    if (sumSize) sumSize.textContent = sizeText;
    if (sumPacks) sumPacks.textContent = formatShortSize(usage.packBytes);
    if (sumMaps) sumMaps.textContent = formatShortSize(usage.mapBytes);
    if (sumLangs) sumLangs.textContent = formatShortSize(usage.langBytes);
    if (sumFiles) {
      sumFiles.textContent = usage.fileCount + (usage.fileCount === 1 ? " file" : " files");
    }
    if (sumCode) sumCode.textContent = vaultCode;

    if (sumPill && sumSub) {
      sumPill.classList.remove("is-over", "is-empty");
      if (usage.isEmpty) {
        sumPill.textContent = "Empty";
        sumPill.classList.add("is-empty");
        sumSub.textContent = "Select at least one pack or map to plan a vault.";
      } else if (usage.fitsDrive) {
        var remaining = Math.max(0, build.usableBytes - usage.totalBytes);
        sumPill.textContent = "Fits " + build.label + " drive";
        sumSub.textContent =
          "About " +
          formatShortSize(remaining) +
          " free on a " +
          build.label +
          " drive for notes and search index.";
      } else {
        sumPill.textContent = "Over " + build.label + " drive";
        sumPill.classList.add("is-over");
        sumSub.textContent =
          "Exceeds a " +
          build.label +
          " drive (~" +
          Math.round(build.usableBytes / GIB) +
          " GB usable). Trim a pack or pick a larger build.";
      }
    }

    // Meter bar
    var denom = Math.max(build.usableBytes, usage.totalBytes);
    var pPct = denom > 0 ? (usage.packBytes / denom) * 100 : 0;
    var mPct = denom > 0 ? (usage.mapBytes / denom) * 100 : 0;
    var lPct = denom > 0 ? (usage.langBytes / denom) * 100 : 0;
    var totalPct = Math.min(100, Math.round((usage.totalBytes / build.usableBytes) * 100));

    var elP = document.getElementById("meter-packs");
    var elM = document.getElementById("meter-maps");
    var elL = document.getElementById("meter-langs");
    var bar = document.getElementById("size-progressbar");

    if (elP) elP.style.width = pPct.toFixed(2) + "%";
    if (elM) elM.style.width = mPct.toFixed(2) + "%";
    if (elL) elL.style.width = lPct.toFixed(2) + "%";
    if (bar) {
      bar.setAttribute("aria-label", "Estimated size against " + build.label + " drive");
      bar.setAttribute("aria-valuenow", String(totalPct));
    }

    if (resetBtn) resetBtn.hidden = isDef;
    if (sideOpen) {
      sideOpen.href = deepLink;
      sideOpen.setAttribute("aria-disabled", usage.isEmpty ? "true" : "false");
    }
    if (openImager) {
      openImager.href = deepLink;
      openImager.setAttribute("aria-disabled", usage.isEmpty ? "true" : "false");
    }
    if (sideCopyCode) sideCopyCode.disabled = usage.isEmpty;
    if (copyVaultCodeBtn) copyVaultCodeBtn.disabled = usage.isEmpty;
    if (dlBtn) dlBtn.disabled = usage.isEmpty;
    if (copyBtn) copyBtn.disabled = usage.isEmpty;
  }

  function renderRegions() {
    var grid = document.getElementById("regions-grid");
    var worldToggle = document.getElementById("toggle-world-overview");
    var worldSize = document.getElementById("world-overview-size");
    if (!grid) return;

    grid.textContent = "";

    (catalog.regions || []).forEach(function (region) {
      if (region.id === "world-overview") {
        if (worldToggle) worldToggle.checked = state.selectedRegions.has("world-overview");
        if (worldSize) worldSize.textContent = formatShortSize(region.size_bytes);
        return;
      }

      var selected = state.selectedRegions.has(region.id);
      var btn = document.createElement("button");
      btn.type = "button";
      btn.className = "ark-choice" + (selected ? " is-selected" : "");
      btn.setAttribute("aria-pressed", selected ? "true" : "false");

      var top = document.createElement("div");
      top.className = "ark-choice-top";

      var name = document.createElement("span");
      name.className = "ark-choice-name";
      name.textContent = region.name;

      var sz = document.createElement("span");
      sz.className = "ark-choice-size mono";
      sz.textContent = formatShortSize(region.size_bytes);

      top.appendChild(name);
      top.appendChild(sz);

      var sub = document.createElement("span");
      sub.className = "ark-choice-sub";
      sub.textContent = selected ? "Included in archive" : "Streets, terrain, trails";

      btn.appendChild(top);
      btn.appendChild(sub);

      btn.addEventListener("click", function () {
        if (state.selectedRegions.has(region.id)) {
          state.selectedRegions.delete(region.id);
        } else {
          state.selectedRegions.add(region.id);
        }
        renderAll();
      });

      grid.appendChild(btn);
    });
  }

  function renderLanguages() {
    var grid = document.getElementById("languages-grid");
    if (!grid) return;

    var mediaTier = getActiveBuild().mediaTier;
    grid.textContent = "";

    (catalog.languages || []).forEach(function (lang) {
      var isBase = Boolean(lang.included_in_base);
      var selected = isBase || state.selectedLanguages.has(lang.code);
      var packSize =
        lang.pack && lang.pack.sizes_bytes
          ? lang.pack.sizes_bytes[mediaTier] || 0
          : 0;

      var btn = document.createElement("button");
      btn.type = "button";
      btn.className =
        "ark-choice" + (selected ? " is-selected" : "") + (isBase ? " is-locked" : "");
      btn.setAttribute("aria-pressed", selected ? "true" : "false");
      if (isBase) {
        btn.setAttribute("aria-disabled", "true");
      }

      var top = document.createElement("div");
      top.className = "ark-choice-top";

      var name = document.createElement("span");
      name.className = "ark-choice-name";
      name.textContent = lang.name;

      var sz = document.createElement("span");
      sz.className = "ark-choice-size mono";
      sz.textContent = isBase ? "Base" : "+" + formatShortSize(packSize);

      top.appendChild(name);
      top.appendChild(sz);

      var sub = document.createElement("span");
      sub.className = "ark-choice-sub";
      sub.textContent = isBase ? lang.native + " · Included" : lang.native;

      btn.appendChild(top);
      btn.appendChild(sub);

      if (!isBase) {
        btn.addEventListener("click", function () {
          if (state.selectedLanguages.has(lang.code)) {
            state.selectedLanguages.delete(lang.code);
          } else {
            state.selectedLanguages.add(lang.code);
          }
          renderAll();
        });
      }

      grid.appendChild(btn);
    });
  }

  function renderPillars() {
    var list = document.getElementById("pillars-list");
    if (!list) return;

    var mediaTier = getActiveBuild().mediaTier;
    list.textContent = "";

    (catalog.pillars || []).forEach(function (pillar) {
      var packs = pillar.packs || [];
      var selectedCount = 0;
      var selectedBytes = 0;

      packs.forEach(function (pk) {
        if (state.selectedPackIds.has(pk.id)) {
          selectedCount += 1;
          selectedBytes += (pk.sizes_bytes && pk.sizes_bytes[mediaTier]) || 0;
        }
      });

      var isAll = selectedCount === packs.length && packs.length > 0;
      var isNone = selectedCount === 0;
      var isPartial = !isAll && !isNone;
      var isOpen = state.expandedPillars.has(pillar.id);

      var item = document.createElement("article");
      item.className =
        "ark-pillar" + (isNone ? " is-empty" : "") + (isOpen ? " is-open" : "");

      var row = document.createElement("div");
      row.className = "ark-pillar-row";

      // Pillar master checkbox
      var toggleLabel = document.createElement("label");
      toggleLabel.className = "ark-pillar-toggle-label";
      toggleLabel.setAttribute("aria-label", "Toggle " + pillar.title);

      var cb = document.createElement("input");
      cb.type = "checkbox";
      cb.checked = isAll;
      cb.indeterminate = isPartial;
      cb.addEventListener("change", function () {
        if (isAll || isPartial) {
          packs.forEach(function (pk) {
            state.selectedPackIds.delete(pk.id);
          });
        } else {
          packs.forEach(function (pk) {
            state.selectedPackIds.add(pk.id);
          });
        }
        renderAll();
      });

      var box = document.createElement("span");
      box.className = "ark-check-box";
      box.setAttribute("aria-hidden", "true");

      toggleLabel.appendChild(cb);
      toggleLabel.appendChild(box);

      // Pillar info
      var info = document.createElement("div");
      info.className = "ark-pillar-info";

      var titleLine = document.createElement("div");
      titleLine.className = "ark-pillar-title-line";

      var num = document.createElement("span");
      num.className = "ark-pillar-num mono";
      num.textContent = pillar.id < 10 ? "0" + pillar.id : String(pillar.id);

      var title = document.createElement("span");
      title.className = "ark-pillar-name";
      title.textContent = pillar.title;

      titleLine.appendChild(num);
      titleLine.appendChild(title);

      var desc = document.createElement("p");
      desc.className = "ark-pillar-desc";
      desc.textContent = pillar.description;

      info.appendChild(titleLine);
      info.appendChild(desc);

      // Right meta: size + details toggle
      var meta = document.createElement("div");
      meta.className = "ark-pillar-meta";

      var szEl = document.createElement("span");
      szEl.className = "ark-pillar-size mono";
      szEl.textContent = formatShortSize(selectedBytes);

      var expandBtn = document.createElement("button");
      expandBtn.type = "button";
      expandBtn.className = "ark-expand-btn";
      expandBtn.setAttribute("aria-expanded", isOpen ? "true" : "false");
      expandBtn.innerHTML =
        "<span>" +
        selectedCount +
        "/" +
        packs.length +
        "</span>" +
        '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="square" stroke-linejoin="miter" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg>';

      expandBtn.addEventListener("click", function () {
        if (state.expandedPillars.has(pillar.id)) {
          state.expandedPillars.delete(pillar.id);
        } else {
          state.expandedPillars.add(pillar.id);
        }
        renderPillars();
      });

      meta.appendChild(szEl);
      meta.appendChild(expandBtn);

      row.appendChild(toggleLabel);
      row.appendChild(info);
      row.appendChild(meta);
      item.appendChild(row);

      // Expandable packs panel
      var panel = document.createElement("div");
      panel.className = "ark-packs-panel";
      panel.hidden = !isOpen;

      packs.forEach(function (pack) {
        var checked = state.selectedPackIds.has(pack.id);
        var packSz = (pack.sizes_bytes && pack.sizes_bytes[mediaTier]) || 0;
        var display = getPackDisplay(pack, mediaTier);

        var packRow = document.createElement("label");
        packRow.className = "ark-pack-item";

        var pcb = document.createElement("input");
        pcb.type = "checkbox";
        pcb.checked = checked;
        pcb.addEventListener("change", function () {
          if (pcb.checked) {
            state.selectedPackIds.add(pack.id);
          } else {
            state.selectedPackIds.delete(pack.id);
          }
          renderAll();
        });

        var pbox = document.createElement("span");
        pbox.className = "ark-check-box";
        pbox.setAttribute("aria-hidden", "true");

        var pcopy = document.createElement("span");
        pcopy.className = "ark-pack-copy";

        var ptitle = document.createElement("span");
        ptitle.className = "ark-pack-title";
        ptitle.textContent = display.title;

        var psrc = document.createElement("span");
        psrc.className = "ark-pack-sources";
        psrc.textContent = display.sources;

        pcopy.appendChild(ptitle);
        pcopy.appendChild(psrc);

        var psz = document.createElement("span");
        psz.className = "ark-pack-size mono";
        psz.textContent = formatShortSize(packSz);

        packRow.appendChild(pcb);
        packRow.appendChild(pbox);
        packRow.appendChild(pcopy);
        packRow.appendChild(psz);

        panel.appendChild(packRow);
      });

      item.appendChild(panel);
      list.appendChild(item);
    });
  }

  function renderOutputs(usage) {
    var vaultCode = encodeVaultCode(usage);
    var deepLink = buildDeepLink(vaultCode);
    var codeDisplayEl = document.getElementById("vault-code-display");
    var handoffPreviewEl = document.getElementById("imager-handoff-preview");
    var cmdEl = document.getElementById("cli-cmd");
    var manifestEl = document.getElementById("manifest-preview");

    if (codeDisplayEl) codeDisplayEl.textContent = vaultCode;

    if (handoffPreviewEl) {
      var regs = getOrderedRegions();
      var langs = getOrderedLanguages();
      handoffPreviewEl.textContent = [
        "Deep link: " + deepLink,
        "Estimate:  " + usage.fileCount + " files (" + formatSize(usage.totalBytes) + ")",
        "Regions:   " + (regs.length ? regs.join(", ") : "none"),
        "Languages: " + langs.join(", "),
        "Verify:    Direct to USB · BLAKE3 verified"
      ].join("\n");
    }

    if (cmdEl) cmdEl.textContent = buildCliCommand();

    if (manifestEl) {
      manifestEl.textContent = generateManifestToml(usage);
    }
  }

  function renderAll() {
    var usage = computeUsage();
    renderBuilds();
    renderHeroAndSummary(usage);
    renderRegions();
    renderLanguages();
    renderPillars();
    renderOutputs(usage);
  }

  /* ========================================================================
     CLIPBOARD, DOWNLOAD & FEEDBACK
     ======================================================================== */
  function showStatus(msg) {
    var el = document.getElementById("summary-status");
    if (!el) return;
    el.textContent = msg;
    if (toastTimer) window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(function () {
      el.textContent = "";
      toastTimer = null;
    }, 3000);
  }

  var vaultCodeToastTimer = null;

  function showVaultCodeStatus(msg) {
    var el = document.getElementById("vault-code-status");
    if (!el) return;
    el.textContent = msg;
    if (vaultCodeToastTimer) window.clearTimeout(vaultCodeToastTimer);
    vaultCodeToastTimer = window.setTimeout(function () {
      el.textContent = "";
      vaultCodeToastTimer = null;
    }, 2500);
  }

  function showCmdStatus(msg) {
    var el = document.getElementById("cmd-copy-status");
    if (!el) return;
    el.textContent = msg;
    if (cmdToastTimer) window.clearTimeout(cmdToastTimer);
    cmdToastTimer = window.setTimeout(function () {
      el.textContent = "";
      cmdToastTimer = null;
    }, 2500);
  }

  function copyText(text, onDone) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      navigator.clipboard
        .writeText(text)
        .then(function () {
          onDone(true);
        })
        .catch(function () {
          onDone(fallbackCopy(text));
        });
    } else {
      onDone(fallbackCopy(text));
    }
  }

  function fallbackCopy(text) {
    var ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.left = "-9999px";
    document.body.appendChild(ta);
    ta.select();
    var ok = false;
    try {
      ok = document.execCommand("copy");
    } catch (_err) {
      ok = false;
    }
    document.body.removeChild(ta);
    return ok;
  }

  function triggerManifestDownload(scrollToDownload) {
    var usage = computeUsage();
    if (usage.isEmpty) {
      showStatus("Select at least one pack or map first.");
      return;
    }

    var content = generateManifestToml(usage);
    var blob = new Blob([content], { type: "application/toml;charset=utf-8" });
    var url = URL.createObjectURL(blob);
    var link = document.createElement("a");
    link.href = url;
    link.download = "vault-manifest.toml";
    document.body.appendChild(link);
    link.click();
    document.body.removeChild(link);
    window.setTimeout(function () {
      URL.revokeObjectURL(url);
    }, 1000);

    showStatus("Downloaded vault-manifest.toml");
    showCmdStatus("Downloaded vault-manifest.toml");

    if (scrollToDownload) {
      var target = document.getElementById("download");
      if (target && typeof target.scrollIntoView === "function") {
        target.scrollIntoView({ behavior: "smooth", block: "start" });
      }
    }
  }

  /* ========================================================================
     SHARED LANDING PAGE CHROME (Mobile Menu + Footer Horizon)
     ======================================================================== */
  function initMobileMenu() {
    var trigger = document.getElementById("menu-trigger");
    var drawer = document.getElementById("menu-drawer");
    if (!trigger || !drawer) return;

    var setOpen = function (open, restoreFocus) {
      trigger.setAttribute("aria-expanded", open ? "true" : "false");
      drawer.hidden = !open;
      if (!open && restoreFocus) trigger.focus();
    };

    trigger.addEventListener("click", function () {
      setOpen(trigger.getAttribute("aria-expanded") !== "true", false);
    });

    drawer.addEventListener("click", function (e) {
      if (e.target.closest("a")) setOpen(false, false);
    });

    document.addEventListener("keydown", function (e) {
      if (e.key === "Escape" && !drawer.hidden) setOpen(false, true);
    });

    if (typeof window.matchMedia === "function") {
      var mq = window.matchMedia("(min-width: 768px)");
      if (typeof mq.addEventListener === "function") {
        mq.addEventListener("change", function (e) {
          if (e.matches && !drawer.hidden) setOpen(false, false);
        });
      }
    }
  }

  function initCtaHorizon() {
    var canvas = document.getElementById("cta-horizon");
    if (!canvas) return;
    var ctx = canvas.getContext("2d", { alpha: false });
    if (!ctx) return;

    var BAYER = [
      [0 / 16, 8 / 16, 2 / 16, 10 / 16],
      [12 / 16, 4 / 16, 14 / 16, 6 / 16],
      [3 / 16, 11 / 16, 1 / 16, 9 / 16],
      [15 / 16, 7 / 16, 13 / 16, 5 / 16]
    ];

    var SCALE = 4;
    var PAL = [
      [9, 22, 17],
      [12, 28, 22],
      [18, 41, 32],
      [25, 56, 44],
      [34, 72, 57]
    ];

    var hash = function (n) {
      var x = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
      return x - Math.floor(x);
    };

    var render = function () {
      var rect = canvas.getBoundingClientRect();
      var pw = Math.max(160, Math.ceil((rect.width || window.innerWidth) / SCALE));
      var ph = Math.max(64, Math.ceil((rect.height || 240) / SCALE));
      canvas.width = pw;
      canvas.height = ph;
      var img = ctx.createImageData(pw, ph);
      var data = img.data;

      var set = function (x, y, idx) {
        if (x < 0 || x >= pw || y < 0 || y >= ph) return;
        var c = PAL[Math.max(0, Math.min(PAL.length - 1, idx))];
        var o = (y * pw + x) * 4;
        data[o] = c[0];
        data[o + 1] = c[1];
        data[o + 2] = c[2];
        data[o + 3] = 255;
      };

      for (var y = 0; y < ph; y += 1) {
        var ny = y / ph;
        for (var x = 0; x < pw; x += 1) {
          var val = 3.0;
          if (ny > 0.35 && ny < 0.72) {
            var haze = 1 - Math.abs(ny - 0.54) / 0.19;
            val += Math.max(0, haze) * 0.55;
          } else if (ny >= 0.72) {
            val = 1.0 - ((ny - 0.72) / 0.28) * 0.8;
          }
          var lo = Math.floor(val);
          var idx = val - lo > BAYER[y & 3][x & 3] ? Math.min(4, lo + 1) : lo;
          set(x, y, idx);
        }
      }

      var backBase = Math.round(ph * 0.7);
      for (var bx = 0; bx < pw; bx += 6) {
        var bh = 10 + Math.floor(hash(bx * 13.3) * 18);
        var br = Math.max(2, Math.round(bh * 0.24));
        var bcx = bx + Math.floor(hash(bx * 7.1) * 3);
        for (var bdy = 0; bdy < bh; bdy += 1) {
          var by = backBase - bdy;
          var bhw = Math.round((1 - bdy / bh) * br + (bdy % 2 === 0 ? 0.5 : 0));
          for (var btx = bcx - bhw; btx <= bcx + bhw; btx += 1) {
            set(btx, by, 2);
          }
        }
      }

      var fgBase = Math.round(ph * 0.76);
      for (var fx = 0; fx < pw; fx += 5) {
        var fh = 9 + Math.floor(hash(fx * 23.7 + 4) * 20);
        var fr = Math.max(2, Math.round(fh * 0.26));
        var fcx = fx + Math.floor(hash(fx * 11.9) * 3);
        for (var fdy = 0; fdy < fh; fdy += 1) {
          var fy = fgBase - fdy;
          var fhw = Math.round((1 - fdy / fh) * fr + (fdy % 3 === 0 ? 0.6 : 0));
          for (var ftx = fcx - fhw; ftx <= fcx + fhw; ftx += 1) {
            set(ftx, fy, 1);
          }
        }
      }

      for (var gy = fgBase; gy < ph; gy += 1) {
        var f = (gy - fgBase) / Math.max(ph - fgBase, 1);
        for (var gx = 0; gx < pw; gx += 1) {
          var gv = 1.0 - f * 0.9;
          set(gx, gy, gv > BAYER[gy & 3][gx & 3] ? 1 : 0);
        }
      }

      ctx.putImageData(img, 0, 0);
    };

    render();
    window.addEventListener("resize", render, { passive: true });
  }

  /* ========================================================================
     EVENT WIRING & BOOT
     ======================================================================== */
  function bindEvents() {
    var dlImagerBtn = document.getElementById("btn-download-imager");
    if (dlImagerBtn) {
      var osLabel = detectHostOsLabel();
      if (osLabel) {
        dlImagerBtn.textContent = "Download Imager for " + osLabel;
      }
    }

    var handleOpenImagerClick = function (e, scrollToHandoff) {
      var usage = computeUsage();
      if (usage.isEmpty) {
        e.preventDefault();
        showStatus("Select at least one pack or map first.");
        return;
      }
      var code = encodeVaultCode(usage);
      showStatus("Opening " + code + " in Pergamon Imager");
      showVaultCodeStatus("Launched " + code);
      if (scrollToHandoff) {
        var target = document.getElementById("download");
        if (target && typeof target.scrollIntoView === "function") {
          target.scrollIntoView({ behavior: "smooth", block: "start" });
        }
      }
    };

    var heroOpen = document.getElementById("btn-hero-open");
    if (heroOpen) {
      heroOpen.addEventListener("click", function (e) {
        handleOpenImagerClick(e, true);
      });
    }

    var sideOpen = document.getElementById("btn-sidebar-open");
    if (sideOpen) {
      sideOpen.addEventListener("click", function (e) {
        handleOpenImagerClick(e, true);
      });
    }

    var openImager = document.getElementById("btn-open-imager");
    if (openImager) {
      openImager.addEventListener("click", function (e) {
        handleOpenImagerClick(e, false);
      });
    }

    var copyVaultCode = function () {
      var usage = computeUsage();
      if (usage.isEmpty) return;
      var code = encodeVaultCode(usage);
      copyText(code, function (ok) {
        var msg = ok ? "Copied " + code : "Copy failed. Select the code manually.";
        showStatus(msg);
        showVaultCodeStatus(msg);
      });
    };

    var sideCopyCode = document.getElementById("btn-sidebar-copy-code");
    if (sideCopyCode) {
      sideCopyCode.addEventListener("click", copyVaultCode);
    }

    var copyVaultCodeBtn = document.getElementById("btn-copy-vault-code");
    if (copyVaultCodeBtn) {
      copyVaultCodeBtn.addEventListener("click", copyVaultCode);
    }

    var dlBtn = document.getElementById("btn-download-manifest");
    if (dlBtn) {
      dlBtn.addEventListener("click", function () {
        triggerManifestDownload(false);
      });
    }

    var copyManifestBtn = document.getElementById("btn-copy-manifest");
    if (copyManifestBtn) {
      copyManifestBtn.addEventListener("click", function () {
        var usage = computeUsage();
        if (usage.isEmpty) return;
        copyText(generateManifestToml(usage), function (ok) {
          showCmdStatus(ok ? "Manifest copied to clipboard" : "Copy failed. Inspect below.");
        });
      });
    }

    var copyCmdBtn = document.getElementById("btn-copy-cmd");
    if (copyCmdBtn) {
      copyCmdBtn.addEventListener("click", function () {
        copyText(buildCliCommand(), function (ok) {
          showCmdStatus(ok ? "Copied to clipboard" : "Copy failed. Select the command manually.");
        });
      });
    }

    var resetBtn = document.getElementById("btn-reset-defaults");
    if (resetBtn) {
      resetBtn.addEventListener("click", function () {
        state = createDefaultState(catalog);
        renderAll();
        showStatus("Restored default selections");
      });
    }

    var worldToggle = document.getElementById("toggle-world-overview");
    if (worldToggle) {
      worldToggle.addEventListener("change", function () {
        if (worldToggle.checked) {
          state.selectedRegions.add("world-overview");
        } else {
          state.selectedRegions.delete("world-overview");
        }
        renderAll();
      });
    }

    var allBtn = document.getElementById("btn-packs-all");
    if (allBtn) {
      allBtn.addEventListener("click", function () {
        state.selectedPackIds = new Set(getAllPackIds(catalog));
        renderAll();
      });
    }

    var essBtn = document.getElementById("btn-packs-essential");
    if (essBtn) {
      essBtn.addEventListener("click", function () {
        state.selectedPackIds.clear();
        (catalog.pillars || []).forEach(function (pillar) {
          (pillar.packs || []).forEach(function (pack) {
            if (pack.essential) state.selectedPackIds.add(pack.id);
          });
        });
        renderAll();
      });
    }
  }

  function reconcileStateWithCatalog(cat) {
    var validPackIds = new Set(getAllPackIds(cat));
    var nextPacks = new Set();
    state.selectedPackIds.forEach(function (id) {
      if (validPackIds.has(id)) nextPacks.add(id);
    });
    if (nextPacks.size === 0) {
      validPackIds.forEach(function (id) {
        nextPacks.add(id);
      });
    }
    state.selectedPackIds = nextPacks;

    var validRegions = new Set(
      (cat.regions || []).map(function (r) {
        return r.id;
      })
    );
    var nextRegions = new Set();
    state.selectedRegions.forEach(function (id) {
      if (validRegions.has(id)) nextRegions.add(id);
    });
    state.selectedRegions = nextRegions;

    var validLangs = new Set(
      (cat.languages || []).map(function (l) {
        return l.code;
      })
    );
    var nextLangs = new Set(["en"]);
    state.selectedLanguages.forEach(function (code) {
      if (validLangs.has(code)) nextLangs.add(code);
    });
    state.selectedLanguages = nextLangs;
  }

  function boot() {
    initMobileMenu();
    initCtaHorizon();
    bindEvents();
    renderAll();

    if (
      typeof window.fetch === "function" &&
      (window.location.protocol === "http:" || window.location.protocol === "https:")
    ) {
      window
        .fetch("./catalog.json", { cache: "no-cache" })
        .then(function (resp) {
          if (!resp.ok) throw new Error("HTTP " + resp.status);
          return resp.json();
        })
        .then(function (data) {
          if (data && Array.isArray(data.pillars) && Array.isArray(data.regions)) {
            catalog = data;
            reconcileStateWithCatalog(catalog);
            renderAll();
          }
        })
        .catch(function () {
          /* Embedded fallback catalog is already active */
        });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot, { once: true });
  } else {
    boot();
  }
})();
