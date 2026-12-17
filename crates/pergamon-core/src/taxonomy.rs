//! Canonical 10-Pillar Civilization Taxonomy for Pergamon packs and documents.

use std::collections::HashMap;

/// Top-level civilization knowledge pillar.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Pillar {
    pub id: u8,
    pub slug: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub subtopics: &'static [Subtopic],
}

/// Curated subtopic within a [`Pillar`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Subtopic {
    pub slug: &'static str,
    pub title: &'static str,
    pub keywords: &'static [&'static str],
}

/// Canonical 10-Pillar Civilization Taxonomy.
pub const CIVILIZATION_PILLARS: &[Pillar] = &[
    Pillar {
        id: 1,
        slug: "medicine",
        title: "Medicine & Health",
        description: "First aid, trauma care, infectious disease, midwifery, sanitation, pharmacology, and field botany.",
        subtopics: &[
            Subtopic {
                slug: "medicine/first-aid",
                title: "First Aid & Trauma",
                keywords: &[
                    "tourniquet",
                    "bandage",
                    "wound",
                    "wounds",
                    "trauma",
                    "fracture",
                    "fractures",
                    "splint",
                    "bleeding",
                    "hemorrhage",
                    "cpr",
                    "burn",
                    "burns",
                    "antiseptic",
                    "suture",
                    "shock",
                    "sprain",
                    "emergency",
                    "resuscitation",
                    "injury",
                    "injuries",
                ],
            },
            Subtopic {
                slug: "medicine/infectious-disease",
                title: "Infectious Disease",
                keywords: &[
                    "infection",
                    "infectious",
                    "bacteria",
                    "bacterial",
                    "virus",
                    "viral",
                    "fever",
                    "sepsis",
                    "malaria",
                    "cholera",
                    "typhoid",
                    "tuberculosis",
                    "vaccine",
                    "immunity",
                    "quarantine",
                    "parasite",
                    "pathogen",
                    "diarrhea",
                    "pneumonia",
                    "epidemic",
                ],
            },
            Subtopic {
                slug: "medicine/midwifery",
                title: "Midwifery & Obstetrics",
                keywords: &[
                    "midwifery",
                    "midwife",
                    "childbirth",
                    "pregnancy",
                    "pregnant",
                    "obstetrics",
                    "neonatal",
                    "newborn",
                    "placenta",
                    "umbilical",
                    "gestation",
                    "postpartum",
                    "contraction",
                    "contractions",
                    "breastfeeding",
                    "infant",
                ],
            },
            Subtopic {
                slug: "medicine/sanitation",
                title: "Sanitation & Hygiene",
                keywords: &[
                    "sanitation",
                    "hygiene",
                    "latrine",
                    "sewage",
                    "sterilization",
                    "sterilize",
                    "disinfectant",
                    "disinfect",
                    "bleach",
                    "handwashing",
                    "soap",
                    "waste",
                    "vector",
                    "mosquito",
                    "rat",
                ],
            },
            Subtopic {
                slug: "medicine/pharmacology",
                title: "Pharmacology & Therapeutics",
                keywords: &[
                    "pharmacology",
                    "antibiotic",
                    "antibiotics",
                    "penicillin",
                    "analgesic",
                    "dosage",
                    "dose",
                    "medication",
                    "medicine",
                    "drug",
                    "drugs",
                    "pharmacy",
                    "clinical",
                    "patient",
                    "diagnosis",
                    "treatment",
                    "symptom",
                    "symptoms",
                    "ibuprofen",
                    "morphine",
                ],
            },
            Subtopic {
                slug: "medicine/botany",
                title: "Medical Botany & Herbalism",
                keywords: &[
                    "herbal",
                    "herb",
                    "herbs",
                    "poultice",
                    "tincture",
                    "medicinal",
                    "willow",
                    "bark",
                    "chamomile",
                    "yarrow",
                    "alkaloid",
                    "remedy",
                    "infusion",
                    "decoction",
                    "salve",
                ],
            },
            Subtopic {
                slug: "medicine/dentistry",
                title: "Dentistry & Oral Care",
                keywords: &[
                    "dentistry",
                    "dental",
                    "dentist",
                    "tooth",
                    "teeth",
                    "toothache",
                    "molar",
                    "abscess",
                    "extraction",
                    "filling",
                    "cavity",
                    "cavities",
                    "gum",
                    "gums",
                    "periodontal",
                    "oral",
                ],
            },
        ],
    },
    Pillar {
        id: 2,
        slug: "agriculture",
        title: "Water, Food & Agriculture",
        description: "Water purification, soil health, crops, seed saving, food preservation, livestock, and foraging.",
        subtopics: &[
            Subtopic {
                slug: "agriculture/water",
                title: "Water Purification & Wells",
                keywords: &[
                    "purification",
                    "filtration",
                    "filter",
                    "well",
                    "wells",
                    "aquifer",
                    "cistern",
                    "potable",
                    "chlorination",
                    "boiling",
                    "distillation",
                    "desalination",
                    "rainwater",
                    "irrigation",
                    "watershed",
                ],
            },
            Subtopic {
                slug: "agriculture/soil",
                title: "Soil Science & Composting",
                keywords: &[
                    "soil",
                    "compost",
                    "composting",
                    "humus",
                    "loam",
                    "nitrogen",
                    "phosphorus",
                    "potassium",
                    "fertilizer",
                    "manure",
                    "mulch",
                    "tillage",
                    "erosion",
                    "topsoil",
                    "biochar",
                ],
            },
            Subtopic {
                slug: "agriculture/crops",
                title: "Crops & Seed Saving",
                keywords: &[
                    "crop",
                    "crops",
                    "agriculture",
                    "farming",
                    "harvest",
                    "seed",
                    "seeds",
                    "germination",
                    "planting",
                    "grain",
                    "wheat",
                    "maize",
                    "corn",
                    "rice",
                    "potato",
                    "legume",
                    "orchard",
                    "grafting",
                    "pruning",
                ],
            },
            Subtopic {
                slug: "agriculture/preservation",
                title: "Food Preservation",
                keywords: &[
                    "preservation",
                    "canning",
                    "fermentation",
                    "ferment",
                    "dehydration",
                    "smoking",
                    "salting",
                    "curing",
                    "pickling",
                    "sourdough",
                    "pantry",
                    "spoilage",
                    "botulism",
                    "vinegar",
                ],
            },
            Subtopic {
                slug: "agriculture/livestock",
                title: "Livestock & Aquaculture",
                keywords: &[
                    "livestock",
                    "cattle",
                    "goat",
                    "goats",
                    "sheep",
                    "chicken",
                    "chickens",
                    "poultry",
                    "dairy",
                    "beekeeping",
                    "apiary",
                    "hive",
                    "pasture",
                    "veterinary",
                    "aquaculture",
                    "pig",
                ],
            },
            Subtopic {
                slug: "agriculture/foraging",
                title: "Foraging & Wild Edibles",
                keywords: &[
                    "foraging",
                    "forage",
                    "edible",
                    "mushroom",
                    "mushrooms",
                    "acorn",
                    "berry",
                    "berries",
                    "wildcraft",
                    "poisonous",
                    "fungus",
                    "fungi",
                    "dandelion",
                    "nettle",
                    "trapping",
                ],
            },
        ],
    },
    Pillar {
        id: 3,
        slug: "shelter",
        title: "Shelter, Construction & Craft",
        description: "Carpentry, masonry, plumbing, heating, metallurgy, blacksmithing, and textiles.",
        subtopics: &[
            Subtopic {
                slug: "shelter/carpentry",
                title: "Carpentry & Timber Framing",
                keywords: &[
                    "carpentry",
                    "timber",
                    "lumber",
                    "joinery",
                    "mortise",
                    "tenon",
                    "framing",
                    "rafter",
                    "joist",
                    "sawmill",
                    "woodworking",
                    "plywood",
                    "roofing",
                    "shingle",
                    "cabin",
                ],
            },
            Subtopic {
                slug: "shelter/masonry",
                title: "Masonry, Concrete & Earthworks",
                keywords: &[
                    "masonry",
                    "brick",
                    "bricks",
                    "mortar",
                    "cement",
                    "concrete",
                    "lime",
                    "kiln",
                    "stone",
                    "foundation",
                    "adobe",
                    "cob",
                    "rammed",
                    "plaster",
                    "chimney",
                ],
            },
            Subtopic {
                slug: "shelter/plumbing",
                title: "Plumbing, Heating & Insulation",
                keywords: &[
                    "plumbing",
                    "pipe",
                    "pipes",
                    "valve",
                    "solder",
                    "septic",
                    "drainage",
                    "stove",
                    "hearth",
                    "insulation",
                    "ventilation",
                    "flue",
                    "radiator",
                    "faucet",
                ],
            },
            Subtopic {
                slug: "shelter/metallurgy",
                title: "Metallurgy & Blacksmithing",
                keywords: &[
                    "metallurgy",
                    "blacksmith",
                    "blacksmithing",
                    "forge",
                    "anvil",
                    "smelting",
                    "foundry",
                    "steel",
                    "iron",
                    "tempering",
                    "annealing",
                    "quenching",
                    "welding",
                    "casting",
                    "alloy",
                ],
            },
            Subtopic {
                slug: "shelter/textiles",
                title: "Textiles, Leather & Soap",
                keywords: &[
                    "textile", "textiles", "weaving", "loom", "spinning", "wool", "cotton",
                    "linen", "sewing", "leather", "tanning", "rope", "cordage", "lye", "candle",
                ],
            },
        ],
    },
    Pillar {
        id: 4,
        slug: "energy",
        title: "Energy, Electronics & Comms",
        description: "Solar and wind generation, batteries, electronics, amateur radio, and repair.",
        subtopics: &[
            Subtopic {
                slug: "energy/solar-wind",
                title: "Solar, Wind & Micro-Hydro",
                keywords: &[
                    "solar",
                    "photovoltaic",
                    "panel",
                    "panels",
                    "inverter",
                    "mppt",
                    "wind",
                    "turbine",
                    "alternator",
                    "generator",
                    "dynamo",
                    "microhydro",
                    "micro-hydro",
                    "watt",
                    "kilowatt",
                ],
            },
            Subtopic {
                slug: "energy/batteries",
                title: "Batteries & Power Storage",
                keywords: &[
                    "battery",
                    "batteries",
                    "lithium",
                    "lifepo4",
                    "charger",
                    "charging",
                    "bms",
                    "electrolyte",
                    "ampere",
                    "storage",
                    "discharge",
                    "cell",
                    "cells",
                    "bank",
                ],
            },
            Subtopic {
                slug: "energy/electronics",
                title: "Electronics & Circuits",
                keywords: &[
                    "electronics",
                    "circuit",
                    "circuits",
                    "resistor",
                    "capacitor",
                    "inductor",
                    "transistor",
                    "mosfet",
                    "diode",
                    "voltage",
                    "current",
                    "pcb",
                    "schematic",
                    "multimeter",
                    "oscilloscope",
                    "soldering",
                    "breadboard",
                ],
            },
            Subtopic {
                slug: "energy/radio",
                title: "Radio & Telecommunications",
                keywords: &[
                    "radio",
                    "antenna",
                    "transceiver",
                    "vhf",
                    "uhf",
                    "shortwave",
                    "amateur",
                    "ham",
                    "morse",
                    "repeater",
                    "modulation",
                    "frequency",
                    "hertz",
                    "coax",
                    "telegraph",
                ],
            },
            Subtopic {
                slug: "energy/repair",
                title: "Electrical Wiring & Repair",
                keywords: &[
                    "wiring",
                    "breaker",
                    "fuse",
                    "grounding",
                    "relay",
                    "transformer",
                    "motor",
                    "brush",
                    "winding",
                    "troubleshoot",
                    "troubleshooting",
                    "repair",
                    "appliance",
                    "conduit",
                ],
            },
        ],
    },
    Pillar {
        id: 5,
        slug: "engineering",
        title: "Mechanical & Civil Engineering",
        description: "Hand and machine tools, engines, hydraulics, pumps, structures, and rigging.",
        subtopics: &[
            Subtopic {
                slug: "engineering/tools",
                title: "Machine & Hand Tools",
                keywords: &[
                    "lathe",
                    "milling",
                    "machining",
                    "drill",
                    "caliper",
                    "micrometer",
                    "gear",
                    "gears",
                    "bearing",
                    "bearings",
                    "thread",
                    "tolerance",
                    "fixture",
                    "chisel",
                    "workbench",
                ],
            },
            Subtopic {
                slug: "engineering/engines",
                title: "Engines & Thermodynamics",
                keywords: &[
                    "engine",
                    "engines",
                    "diesel",
                    "piston",
                    "carburetor",
                    "ignition",
                    "combustion",
                    "steam",
                    "boiler",
                    "crankshaft",
                    "camshaft",
                    "torque",
                    "flywheel",
                    "gasket",
                ],
            },
            Subtopic {
                slug: "engineering/hydraulics",
                title: "Hydraulics, Pumps & Pneumatics",
                keywords: &[
                    "hydraulic",
                    "hydraulics",
                    "pump",
                    "pumps",
                    "pneumatic",
                    "compressor",
                    "cylinder",
                    "siphon",
                    "impeller",
                    "pressure",
                    "manifold",
                    "ram",
                    "actuator",
                    "fluid",
                ],
            },
            Subtopic {
                slug: "engineering/structures",
                title: "Civil Structures & Rigging",
                keywords: &[
                    "bridge",
                    "truss",
                    "beam",
                    "cantilever",
                    "pulley",
                    "winch",
                    "rigging",
                    "hoist",
                    "surveying",
                    "theodolite",
                    "dam",
                    "culvert",
                    "retaining",
                    "load",
                    "structural",
                ],
            },
        ],
    },
    Pillar {
        id: 6,
        slug: "science",
        title: "Pure & Applied Sciences",
        description: "Mathematics, physics, chemistry, biology, earth science, and astronomy.",
        subtopics: &[
            Subtopic {
                slug: "science/mathematics",
                title: "Mathematics",
                keywords: &[
                    "mathematics",
                    "math",
                    "algebra",
                    "geometry",
                    "calculus",
                    "trigonometry",
                    "theorem",
                    "equation",
                    "matrix",
                    "derivative",
                    "integral",
                    "probability",
                    "statistics",
                    "logarithm",
                    "prime",
                ],
            },
            Subtopic {
                slug: "science/physics",
                title: "Physics",
                keywords: &[
                    "physics",
                    "quantum",
                    "relativity",
                    "thermodynamics",
                    "entropy",
                    "momentum",
                    "optics",
                    "electromagnetism",
                    "mechanics",
                    "gravity",
                    "photon",
                    "neutron",
                    "wavelength",
                    "velocity",
                ],
            },
            Subtopic {
                slug: "science/chemistry",
                title: "Chemistry",
                keywords: &[
                    "chemistry",
                    "molecule",
                    "molecular",
                    "atom",
                    "atomic",
                    "periodic",
                    "acid",
                    "alkali",
                    "titration",
                    "reagent",
                    "catalyst",
                    "oxidation",
                    "polymer",
                    "solvent",
                    "stoichiometry",
                ],
            },
            Subtopic {
                slug: "science/biology",
                title: "Biology & Ecology",
                keywords: &[
                    "biology",
                    "genetics",
                    "dna",
                    "rna",
                    "protein",
                    "photosynthesis",
                    "mitosis",
                    "ecology",
                    "ecosystem",
                    "evolution",
                    "species",
                    "taxonomy",
                    "microbiology",
                    "enzyme",
                    "organism",
                ],
            },
            Subtopic {
                slug: "science/earth",
                title: "Earth Science & Meteorology",
                keywords: &[
                    "geology",
                    "mineral",
                    "minerals",
                    "tectonic",
                    "earthquake",
                    "volcano",
                    "meteorology",
                    "barometer",
                    "climate",
                    "weather",
                    "glacier",
                    "strata",
                    "fossil",
                    "sediment",
                    "hydrology",
                ],
            },
            Subtopic {
                slug: "science/astronomy",
                title: "Astronomy & Navigation",
                keywords: &[
                    "astronomy",
                    "star",
                    "stars",
                    "planet",
                    "planets",
                    "galaxy",
                    "telescope",
                    "orbit",
                    "orbital",
                    "sextant",
                    "celestial",
                    "constellation",
                    "solar",
                    "eclipse",
                    "ephemeris",
                ],
            },
        ],
    },
    Pillar {
        id: 7,
        slug: "computing",
        title: "Computing & Software Bootstraps",
        description: "Operating systems, compilers, networking protocols, and hardware architectures.",
        subtopics: &[
            Subtopic {
                slug: "computing/systems",
                title: "Operating Systems & Tooling",
                keywords: &[
                    "kernel",
                    "linux",
                    "unix",
                    "posix",
                    "filesystem",
                    "syscall",
                    "scheduler",
                    "bash",
                    "daemon",
                    "bootloader",
                    "firmware",
                ],
            },
            Subtopic {
                slug: "computing/compilers",
                title: "Compilers & Programming Languages",
                keywords: &[
                    "compiler",
                    "compilers",
                    "parser",
                    "lexer",
                    "ast",
                    "bytecode",
                    "linker",
                    "assembler",
                    "algorithm",
                    "algorithms",
                    "programming",
                    "syntax",
                ],
            },
            Subtopic {
                slug: "computing/networking",
                title: "Networking & Protocols",
                keywords: &[
                    "tcp", "udp", "ip", "http", "dns", "tls", "ethernet", "router", "rfc",
                    "protocol", "subnet",
                ],
            },
            Subtopic {
                slug: "computing/hardware",
                title: "Hardware ISAs & Microcontrollers",
                keywords: &[
                    "cpu",
                    "gpu",
                    "risc",
                    "riscv",
                    "risc-v",
                    "microcontroller",
                    "fpga",
                    "uart",
                    "spi",
                    "i2c",
                    "gpio",
                    "silicon",
                    "transistors",
                ],
            },
        ],
    },
    Pillar {
        id: 8,
        slug: "culture",
        title: "Literature, History, Law & Languages",
        description: "Literature, world history, law and governance, philosophy, languages, and music.",
        subtopics: &[
            Subtopic {
                slug: "culture/literature",
                title: "Literature & Fiction",
                keywords: &[
                    "novel",
                    "novels",
                    "fiction",
                    "poetry",
                    "poem",
                    "poems",
                    "prose",
                    "chapter",
                    "chapters",
                    "author",
                    "literary",
                    "literature",
                    "playwright",
                    "tragedy",
                    "epic",
                    "sonnet",
                    "anthology",
                    "narrator",
                    "gutenberg",
                ],
            },
            Subtopic {
                slug: "culture/history",
                title: "World History",
                keywords: &[
                    "history",
                    "historical",
                    "century",
                    "empire",
                    "dynasty",
                    "civilization",
                    "revolution",
                    "treaty",
                    "archaeology",
                    "chronicle",
                    "medieval",
                    "renaissance",
                    "antiquity",
                    "republic",
                    "monarchy",
                ],
            },
            Subtopic {
                slug: "culture/law",
                title: "Law & Governance",
                keywords: &[
                    "law",
                    "legal",
                    "statute",
                    "constitution",
                    "court",
                    "jurisdiction",
                    "contract",
                    "treaty",
                    "governance",
                    "rights",
                    "parliament",
                    "charter",
                    "tribunal",
                    "legislation",
                    "jury",
                ],
            },
            Subtopic {
                slug: "culture/philosophy",
                title: "Philosophy & Ethics",
                keywords: &[
                    "philosophy",
                    "philosophical",
                    "ethics",
                    "logic",
                    "metaphysics",
                    "epistemology",
                    "stoicism",
                    "virtue",
                    "moral",
                    "reason",
                    "treatise",
                    "dialectic",
                    "aristotle",
                    "plato",
                ],
            },
            Subtopic {
                slug: "culture/languages",
                title: "Languages & Dictionaries",
                keywords: &[
                    "dictionary",
                    "grammar",
                    "vocabulary",
                    "etymology",
                    "linguistics",
                    "phonetics",
                    "translation",
                    "conjugation",
                    "alphabet",
                    "lexicon",
                    "syntax",
                    "pronunciation",
                    "glossary",
                    "idiom",
                ],
            },
            Subtopic {
                slug: "culture/music",
                title: "Music & Sheet Music",
                keywords: &[
                    "music",
                    "musical",
                    "melody",
                    "harmony",
                    "chord",
                    "chords",
                    "tempo",
                    "rhythm",
                    "symphony",
                    "sonata",
                    "instrument",
                    "notation",
                    "octave",
                    "counterpoint",
                    "choir",
                ],
            },
        ],
    },
    Pillar {
        id: 9,
        slug: "education",
        title: "Education & Teaching",
        description: "Textbooks, curricula, pedagogy, and general reference works.",
        subtopics: &[
            Subtopic {
                slug: "education/textbooks",
                title: "Textbooks & Curricula",
                keywords: &[
                    "textbook",
                    "textbooks",
                    "curriculum",
                    "syllabus",
                    "workbook",
                    "exercise",
                    "exercises",
                    "homework",
                    "lesson",
                    "lessons",
                    "course",
                    "grade",
                    "student",
                    "exam",
                ],
            },
            Subtopic {
                slug: "education/pedagogy",
                title: "Pedagogy & Literacy",
                keywords: &[
                    "pedagogy",
                    "teaching",
                    "teacher",
                    "literacy",
                    "phonics",
                    "reading",
                    "classroom",
                    "instruction",
                    "mentor",
                    "apprenticeship",
                    "didactic",
                    "learning",
                    "study",
                ],
            },
            Subtopic {
                slug: "education/reference",
                title: "Encyclopedias & Reference",
                keywords: &[
                    "encyclopedia",
                    "almanac",
                    "handbook",
                    "manual",
                    "reference",
                    "atlas",
                    "compendium",
                    "index",
                    "appendix",
                    "bibliography",
                    "tables",
                    "constants",
                ],
            },
        ],
    },
    Pillar {
        id: 10,
        slug: "local",
        title: "Local & Community",
        description: "Offline maps, local field notes, community wikis, and personal uploads.",
        subtopics: &[
            Subtopic {
                slug: "local/maps",
                title: "Offline Maps & Wayfinding",
                keywords: &[
                    "map",
                    "maps",
                    "topographic",
                    "contour",
                    "latitude",
                    "longitude",
                    "compass",
                    "trail",
                    "waypoint",
                    "terrain",
                    "elevation",
                    "cartography",
                    "coordinates",
                    "bearing",
                ],
            },
            Subtopic {
                slug: "local/field-notes",
                title: "Field Notes & Logs",
                keywords: &[
                    "logbook",
                    "journal",
                    "observation",
                    "observations",
                    "inventory",
                    "checklist",
                    "census",
                    "diary",
                    "ledger",
                    "notebook",
                    "survey",
                    "notes",
                ],
            },
            Subtopic {
                slug: "local/uploads",
                title: "Community & Personal Uploads",
                keywords: &[
                    "community",
                    "local",
                    "neighborhood",
                    "cooperative",
                    "upload",
                    "uploads",
                    "archive",
                    "minutes",
                    "bylaws",
                    "newsletter",
                    "bulletin",
                    "roster",
                ],
            },
        ],
    },
];

/// Looks up a [`Pillar`] by its canonical slug (e.g. `"medicine"`).
#[must_use]
pub fn find_pillar(slug: &str) -> Option<&'static Pillar> {
    CIVILIZATION_PILLARS
        .iter()
        .find(|pillar| pillar.slug == slug)
}

/// Returns `true` if `slug` matches any canonical pillar slug or subtopic slug.
#[must_use]
pub fn is_valid_taxon(slug: &str) -> bool {
    CIVILIZATION_PILLARS.iter().any(|pillar| {
        pillar.slug == slug
            || pillar
                .subtopics
                .iter()
                .any(|subtopic| subtopic.slug == slug)
    })
}

/// Extracts unique valid top-level pillar slugs from a list of taxonomy slugs
/// (e.g. `["culture", "culture/literature"]` -> `["culture"]`).
#[must_use]
pub fn extract_pillar_slugs(taxa: &[String]) -> Vec<&'static str> {
    let mut pillars = Vec::new();
    for taxon in taxa {
        let root = taxon.split('/').next().unwrap_or(taxon.as_str());
        if let Some(pillar) = find_pillar(root)
            && !pillars.contains(&pillar.slug)
        {
            pillars.push(pillar.slug);
        }
    }
    pillars
}

/// Classifies a document into up to 3 matching subtopics plus their parent pillar slugs.
///
/// Uses whole-word case-insensitive keyword scoring where `title` and `hints`
/// are weighted higher than `plain_text`. Output order is deterministic.
#[must_use]
pub fn classify_taxonomy(title: &str, hints: &[&str], plain_text: &str) -> Vec<String> {
    classify_taxonomy_scoped(title, hints, plain_text, None)
}

/// Returns the curated keyword list for a pillar or subtopic slug.
#[must_use]
pub fn taxon_keywords(taxon_slug: &str) -> Vec<&'static str> {
    let mut kws = Vec::new();
    for pillar in CIVILIZATION_PILLARS {
        if pillar.slug == taxon_slug {
            for sub in pillar.subtopics {
                for &kw in sub.keywords {
                    if !kws.contains(&kw) {
                        kws.push(kw);
                    }
                }
            }
            return kws;
        }
        for sub in pillar.subtopics {
            if sub.slug == taxon_slug {
                return sub.keywords.to_vec();
            }
        }
    }
    kws
}

/// Classifies a document into up to 3 matching subtopics plus their parent pillar slugs,
/// optionally restricted to subtopics belonging to `allowed_pillars`.
///
/// Passing `Some(&["culture"])` ensures a pack explicitly declared under Pillar 8
/// only auto-classifies into `culture/*` subtopics and never leaks into unrelated
/// pillars due to incidental body-text keywords.
///
/// The `local` pillar (`local/wiki`, `local/uploads`, `local/field-notes`) is reserved
/// for user-created local content and is never auto-assigned unless explicitly listed
/// in `allowed_pillars`.
#[must_use]
pub fn classify_taxonomy_scoped(
    title: &str,
    hints: &[&str],
    plain_text: &str,
    allowed_pillars: Option<&[&str]>,
) -> Vec<String> {
    const TITLE_WEIGHT: u32 = 8;
    const HINT_WEIGHT: u32 = 4;
    const BODY_WEIGHT: u32 = 1;
    const MAX_BODY_HITS_PER_KW: u32 = 5;
    const MAX_SUBTOPICS: usize = 3;

    let title_counts = count_words(title);
    let mut hint_counts: HashMap<String, u32> = HashMap::new();
    for hint in hints {
        for (word, count) in count_words(hint) {
            *hint_counts.entry(word).or_insert(0) += count;
        }
    }
    let body_counts = count_words(plain_text);
    let total_body_words: u32 = body_counts.values().copied().sum();
    // Scale the body-only threshold gently with document length so 30,000-word
    // episode lists or statutes don't leak into unrelated pillars on incidental mentions.
    let min_body_only_score: u32 = (total_body_words / 1200).clamp(4, 16);
    let explicit_local = allowed_pillars.is_some_and(|a| a.contains(&"local"));

    let mut scored: Vec<(&'static str, &'static str, u32)> = Vec::new();
    for pillar in CIVILIZATION_PILLARS {
        if pillar.slug == "local" && !explicit_local {
            continue;
        }
        if let Some(allowed) = allowed_pillars
            && !allowed.is_empty()
            && !allowed.contains(&pillar.slug)
        {
            continue;
        }
        for subtopic in pillar.subtopics {
            let mut title_or_hint_score = 0u32;
            let mut body_score = 0u32;
            let mut body_distinct_kws = 0u32;
            for &kw in subtopic.keywords {
                if let Some(&c) = title_counts.get(kw) {
                    title_or_hint_score += c * TITLE_WEIGHT;
                }
                if let Some(&c) = hint_counts.get(kw) {
                    title_or_hint_score += c * HINT_WEIGHT;
                }
                if let Some(&c) = body_counts.get(kw) {
                    body_score += c.min(MAX_BODY_HITS_PER_KW) * BODY_WEIGHT;
                    body_distinct_kws += 1;
                }
            }
            let qualifies = title_or_hint_score > 0
                || (body_distinct_kws >= 2 && body_score >= min_body_only_score);
            if qualifies {
                scored.push((subtopic.slug, pillar.slug, title_or_hint_score + body_score));
            }
        }
    }

    scored.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(b.0)));

    let mut result = Vec::new();
    let mut parent_pillars = Vec::new();
    for (sub_slug, pillar_slug, _) in scored.into_iter().take(MAX_SUBTOPICS) {
        result.push(sub_slug.to_string());
        if !parent_pillars.contains(&pillar_slug) {
            parent_pillars.push(pillar_slug);
        }
    }
    for pillar_slug in parent_pillars {
        result.push(pillar_slug.to_string());
    }
    result
}

fn count_words(text: &str) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();

    let flush_compound = |parts: &mut Vec<String>, counts: &mut HashMap<String, u32>| {
        if parts.len() >= 2 {
            let hyphenated = parts.join("-");
            let concatenated = parts.concat();
            *counts.entry(hyphenated).or_insert(0) += 1;
            *counts.entry(concatenated).or_insert(0) += 1;
        }
        for part in parts.drain(..) {
            *counts.entry(part).or_insert(0) += 1;
        }
    };

    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if ch == '-' && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        } else {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            if !parts.is_empty() {
                flush_compound(&mut parts, &mut counts);
            }
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if !parts.is_empty() {
        flush_compound(&mut parts, &mut counts);
    }
    counts
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_ten_pillars_have_unique_slugs_and_ids() {
        assert_eq!(CIVILIZATION_PILLARS.len(), 10);
        let mut ids = HashSet::new();
        let mut slugs = HashSet::new();
        let mut sub_slugs = HashSet::new();
        for pillar in CIVILIZATION_PILLARS {
            assert!(ids.insert(pillar.id), "duplicate id {}", pillar.id);
            assert!(slugs.insert(pillar.slug), "duplicate slug {}", pillar.slug);
            assert!(
                !pillar.subtopics.is_empty(),
                "pillar {} has no subtopics",
                pillar.slug
            );
            for sub in pillar.subtopics {
                assert!(
                    sub.slug.starts_with(&format!("{}/", pillar.slug)),
                    "subtopic {} does not start with {}/",
                    sub.slug,
                    pillar.slug
                );
                assert!(
                    sub_slugs.insert(sub.slug),
                    "duplicate subtopic slug {}",
                    sub.slug
                );
            }
        }
    }

    #[test]
    fn find_pillar_and_is_valid_taxon_work() {
        assert_eq!(find_pillar("medicine").map(|p| p.id), Some(1));
        assert_eq!(find_pillar("local").map(|p| p.id), Some(10));
        assert!(find_pillar("nonexistent").is_none());

        assert!(is_valid_taxon("medicine"));
        assert!(is_valid_taxon("medicine/first-aid"));
        assert!(is_valid_taxon("computing/compilers"));
        assert!(!is_valid_taxon("medicine/unknown"));
        assert!(!is_valid_taxon(""));
    }

    #[test]
    fn classify_medical_document() {
        let taxa = classify_taxonomy(
            "Emergency Tourniquet and Wound Care",
            &["trauma"],
            "Apply a tourniquet above the bleeding wound and use an antiseptic bandage to prevent infection.",
        );
        assert!(taxa.contains(&"medicine/first-aid".to_string()));
        assert!(taxa.contains(&"medicine".to_string()));
    }

    #[test]
    fn classify_agriculture_document() {
        let taxa = classify_taxonomy(
            "Rainwater Filtration and Soil Composting",
            &["water"],
            "Build a slow sand filter for potable water and enrich topsoil with nitrogen-rich compost for wheat crops.",
        );
        assert!(taxa.contains(&"agriculture/water".to_string()));
        assert!(taxa.contains(&"agriculture".to_string()));
    }

    #[test]
    fn classify_electronics_document() {
        let taxa = classify_taxonomy(
            "Transistor Amplifier Circuit Repair",
            &["electronics"],
            "Check the resistor, capacitor, and diode voltage with a multimeter on the schematic.",
        );
        assert!(taxa.contains(&"energy/electronics".to_string()));
        assert!(taxa.contains(&"energy".to_string()));
    }

    #[test]
    fn classify_literature_document() {
        let taxa = classify_taxonomy(
            "Collected Poems and Sonnets",
            &["gutenberg", "poetry"],
            "This literary anthology gathers classic chapters of prose, fiction, and epic poetry.",
        );
        assert!(taxa.contains(&"culture/literature".to_string()));
        assert!(taxa.contains(&"culture".to_string()));
    }

    #[test]
    fn classify_respects_max_three_subtopics_and_is_deterministic() {
        let title = "Solar Battery Circuit Lathe Engine Kernel";
        let body = "solar battery circuit lathe engine kernel compiler tcp";
        let a = classify_taxonomy(title, &[], body);
        let b = classify_taxonomy(title, &[], body);
        assert_eq!(a, b);
        let subtopic_count = a.iter().filter(|s| s.contains('/')).count();
        assert!(subtopic_count <= 3);
    }

    #[test]
    fn classify_preserves_hyphenated_tokens_and_dentistry_terms() {
        let hydro = classify_taxonomy(
            "Micro-Hydro Penstock Guide",
            &[],
            "Build a micro-hydro intake.",
        );
        assert!(
            hydro.contains(&"energy/solar-wind".to_string()),
            "{hydro:?}"
        );

        let riscv = classify_taxonomy("RISC-V Bootloader Reference", &[], "Compact risc-v core.");
        assert!(
            riscv.contains(&"computing/hardware".to_string()),
            "{riscv:?}"
        );

        let dental = classify_taxonomy(
            "Where There Is No Dentist",
            &["dentistry"],
            "Treating a toothache, dental abscess, cavity filling, and molar extraction.",
        );
        assert!(
            dental.contains(&"medicine/dentistry".to_string()),
            "{dental:?}"
        );
        assert!(dental.contains(&"medicine".to_string()), "{dental:?}");
        assert!(is_valid_taxon("medicine/dentistry"));
    }

    #[test]
    fn classify_scoped_stays_within_declared_pillars_and_avoids_generic_computing_false_positives() {
        let novel_body = "He raised his arm as the rusty packet ship crossed the assembly of shells and threads.";
        let unscoped = classify_taxonomy("Twenty Thousand Leagues Under the Sea", &[], novel_body);
        assert!(
            !unscoped.iter().any(|t| t.starts_with("computing")),
            "generic novel words must not trigger computing: {unscoped:?}"
        );

        let scoped = classify_taxonomy_scoped(
            "Emergency Tourniquet and Wound Care",
            &["trauma"],
            "Apply a tourniquet above the bleeding wound and read classic poetry.",
            Some(&["culture"]),
        );
        assert!(
            scoped.iter().all(|t| t == "culture" || t.starts_with("culture/")),
            "scoped classification must stay inside declared pillars: {scoped:?}"
        );
    }

    #[test]
    fn classify_never_auto_assigns_local_and_ignores_incidental_mentions_in_long_lists() {
        let filler = "episode character plot season cast television broadcast network ".repeat(400);
        let body = format!(
            "{filler} In episode 12 a character visits a farm and drinks water. In episode 44 someone goes to a hospital and uploads a note."
        );
        let taxa = classify_taxonomy("List of Example Sitcom episodes", &[], &body);
        assert!(
            !taxa.iter().any(|t| t == "local" || t.starts_with("local/")),
            "auto-classification must never assign local/*: {taxa:?}"
        );
        assert!(
            !taxa.iter().any(|t| t == "medicine" || t.starts_with("medicine/")),
            "incidental mention in long list must not assign medicine: {taxa:?}"
        );
        assert!(
            !taxa.iter().any(|t| t == "agriculture" || t.starts_with("agriculture/")),
            "incidental mention in long list must not assign agriculture: {taxa:?}"
        );
    }
}
