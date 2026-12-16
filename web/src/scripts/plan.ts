import catalogData from '../data/catalog.json';

type MediaTier = 'diagrams' | 'standard' | 'full';

interface TieredSizes {
  diagrams: number;
  standard: number;
  full: number;
}

interface TieredHashes {
  diagrams: string;
  standard: string;
  full: string;
}

interface MediaFile {
  id: string;
  filename: string;
  size_bytes: number;
  blake3: string;
  urls: string[];
  torrent?: string | null;
}

interface CatalogPack {
  id: string;
  title: string;
  sources: string;
  license: string;
  essential: boolean;
  filename: string;
  sizes_bytes: TieredSizes;
  blake3: TieredHashes;
  urls: string[];
  torrent?: string | null;
  media_files?: MediaFile[];
}

interface CatalogPillar {
  id: number;
  slug: string;
  title: string;
  description: string;
  packs: CatalogPack[];
}

interface CatalogRegion {
  id: string;
  name: string;
  detail: string;
  license: string;
  filename: string;
  size_bytes: number;
  blake3: string;
  urls: string[];
  torrent?: string | null;
}

interface LanguagePack {
  id: string;
  filename: string;
  license: string;
  sizes_bytes: TieredSizes;
  blake3: TieredHashes;
  urls: string[];
  torrent?: string | null;
}

interface CatalogLanguage {
  code: string;
  name: string;
  native: string;
  included_in_base: boolean;
  pack: LanguagePack | null;
}

interface Catalog {
  pillars: CatalogPillar[];
  regions: CatalogRegion[];
  languages: CatalogLanguage[];
}

interface BuildTier {
  id: string;
  label: string;
  tag: string;
  driveGb: number;
  usableBytes: number;
  mediaTier: MediaTier;
  summary: string;
}

interface PlannerState {
  buildId: string;
  selectedPackIds: Set<string>;
  selectedRegions: Set<string>;
  selectedLanguages: Set<string>;
  expandedPillars: Set<number>;
}

interface ManifestFileEntry {
  id: string;
  kind: 'pack' | 'media' | 'map';
  filename: string;
  size_bytes: number;
  blake3: string;
  urls: string[];
  torrent: string | null;
}

interface UsageSummary {
  build: BuildTier;
  packBytes: number;
  mapBytes: number;
  langBytes: number;
  totalBytes: number;
  packCount: number;
  totalPackCount: number;
  fileCount: number;
  fitsDrive: boolean;
  isEmpty: boolean;
  allFiles: ManifestFileEntry[];
}

const GIB = 1073741824;
const MIB = 1048576;
const DEFAULT_BUILD_ID = '256';
const DEFAULT_PROFILE = 'pi3';
const DEFAULT_DEST = './pergamon-vault';

const BUILD_TIERS: BuildTier[] = [
  {
    id: '256',
    label: '256 GB',
    tag: 'Default',
    driveGb: 256,
    usableBytes: 238 * GIB,
    mediaTier: 'diagrams',
    summary: 'All ten pillars in text, schematics, and searchable video transcripts.',
  },
  {
    id: '512',
    label: '512 GB',
    tag: 'With photos',
    driveGb: 512,
    usableBytes: 476 * GIB,
    mediaTier: 'standard',
    summary: 'Adds essential botany, clinical, and hardware repair identification photos.',
  },
  {
    id: '1000',
    label: '1 TB',
    tag: 'With video',
    driveGb: 1000,
    usableBytes: 931 * GIB,
    mediaTier: 'full',
    summary: 'Adds 480p hands-on instructional videos for medical, repair, and craft skills.',
  },
];

const REGION_SHORT_CODES: Record<string, string> = {
  'north-america': 'NA',
  europe: 'EU',
  asia: 'AS',
  africa: 'AF',
  'south-america': 'SA',
  oceania: 'OC',
};

const catalog = catalogData as unknown as Catalog;

let toastTimer: number | null = null;
let vaultCodeToastTimer: number | null = null;
let cmdToastTimer: number | null = null;
let state: PlannerState = createDefaultState(catalog);

/* ========================================================================
   STATE HELPERS
   ======================================================================== */
function getAllPackIds(cat: Catalog): string[] {
  const ids: string[] = [];
  for (const pillar of cat.pillars || []) {
    for (const pack of pillar.packs || []) {
      ids.push(pack.id);
    }
  }
  return ids;
}

function getActiveBuild(): BuildTier {
  return BUILD_TIERS.find((tier) => tier.id === state.buildId) ?? BUILD_TIERS[0];
}

function getPackDisplay(pack: CatalogPack, mediaTier: MediaTier): { title: string; sources: string } {
  if (pack.id === 'open-skills-video') {
    if (mediaTier === 'diagrams') {
      return {
        title: 'Instructional Video Transcripts',
        sources:
          'Searchable VTT transcripts for STEM, clinical procedures, welding, carpentry, engine repair, and farming videos.',
      };
    }
    if (mediaTier === 'standard') {
      return {
        title: 'Instructional Video Transcripts & Keyframes',
        sources:
          'Searchable VTT transcripts paired with diagnostic keyframes for STEM, clinical, welding, carpentry, and repair skills.',
      };
    }
    return {
      title: 'Instructional Video Library (480p)',
      sources:
        'Hands-on 480p STEM, clinical procedures, welding, carpentry, engine repair, and farming videos with searchable transcripts.',
    };
  }
  return { title: pack.title, sources: pack.sources };
}

function createDefaultState(cat: Catalog): PlannerState {
  return {
    buildId: DEFAULT_BUILD_ID,
    selectedPackIds: new Set(getAllPackIds(cat)),
    selectedRegions: new Set(['world-overview', 'north-america']),
    selectedLanguages: new Set(['en']),
    expandedPillars: new Set(),
  };
}

function isDefaultState(): boolean {
  if (state.buildId !== DEFAULT_BUILD_ID) return false;
  const allPacks = getAllPackIds(catalog);
  if (state.selectedPackIds.size !== allPacks.length) return false;
  for (const id of allPacks) {
    if (!state.selectedPackIds.has(id)) return false;
  }
  if (
    state.selectedRegions.size !== 2 ||
    !state.selectedRegions.has('world-overview') ||
    !state.selectedRegions.has('north-america')
  ) {
    return false;
  }
  if (state.selectedLanguages.size !== 1 || !state.selectedLanguages.has('en')) {
    return false;
  }
  return true;
}

function formatSize(bytes: number): string {
  if (!bytes || bytes <= 0) return '0.0 GB';
  if (bytes < GIB) {
    return `${Math.round(bytes / MIB)} MB`;
  }
  return `${(bytes / GIB).toFixed(1)} GB`;
}

function formatShortSize(bytes: number): string {
  if (!bytes || bytes <= 0) return '0.0 GB';
  if (bytes < GIB) {
    return `${Math.round(bytes / MIB)} MB`;
  }
  return `${(bytes / GIB).toFixed(1)} GB`;
}

function getOrderedRegions(): string[] {
  const out: string[] = [];
  for (const region of catalog.regions || []) {
    if (state.selectedRegions.has(region.id)) out.push(region.id);
  }
  return out;
}

function getOrderedLanguages(): string[] {
  const out: string[] = ['en'];
  for (const lang of catalog.languages || []) {
    if (lang.code !== 'en' && state.selectedLanguages.has(lang.code)) {
      out.push(lang.code);
    }
  }
  return out;
}

function computeUsageForBuild(build: BuildTier): UsageSummary {
  const mediaTier = build.mediaTier;
  let packBytes = 0;
  let mapBytes = 0;
  let langBytes = 0;
  let packCount = 0;
  let totalPackCount = 0;
  const files: ManifestFileEntry[] = [];

  for (const pillar of catalog.pillars || []) {
    for (const pack of pillar.packs || []) {
      totalPackCount += 1;
      if (!state.selectedPackIds.has(pack.id)) continue;
      packCount += 1;
      const sz = pack.sizes_bytes?.[mediaTier] || 0;
      const hash = pack.blake3?.[mediaTier] || '';
      packBytes += sz;
      files.push({
        id: pack.id,
        kind: 'pack',
        filename: pack.filename,
        size_bytes: sz,
        blake3: hash,
        urls: pack.urls || [],
        torrent: pack.torrent || null,
      });
      if (mediaTier === 'full' && Array.isArray(pack.media_files)) {
        for (const mf of pack.media_files) {
          files.push({
            id: mf.id,
            kind: 'media',
            filename: mf.filename,
            size_bytes: mf.size_bytes || 0,
            blake3: mf.blake3 || '',
            urls: mf.urls || [],
            torrent: mf.torrent || null,
          });
        }
      }
    }
  }

  for (const region of catalog.regions || []) {
    if (!state.selectedRegions.has(region.id)) continue;
    mapBytes += region.size_bytes || 0;
    files.push({
      id: `map-${region.id}`,
      kind: 'map',
      filename: region.filename,
      size_bytes: region.size_bytes || 0,
      blake3: region.blake3 || '',
      urls: region.urls || [],
      torrent: region.torrent || null,
    });
  }

  for (const lang of catalog.languages || []) {
    if (lang.included_in_base || !lang.pack) continue;
    if (!state.selectedLanguages.has(lang.code)) continue;
    const sz = lang.pack.sizes_bytes?.[mediaTier] || 0;
    const hash = lang.pack.blake3?.[mediaTier] || '';
    langBytes += sz;
    files.push({
      id: lang.pack.id,
      kind: 'pack',
      filename: lang.pack.filename,
      size_bytes: sz,
      blake3: hash,
      urls: lang.pack.urls || [],
      torrent: lang.pack.torrent || null,
    });
  }

  const totalBytes = packBytes + mapBytes + langBytes;

  return {
    build,
    packBytes,
    mapBytes,
    langBytes,
    totalBytes,
    packCount,
    totalPackCount,
    fileCount: files.length,
    fitsDrive: totalBytes <= build.usableBytes,
    isEmpty: files.length === 0,
    allFiles: files,
  };
}

function computeUsage(): UsageSummary {
  return computeUsageForBuild(getActiveBuild());
}

/* ========================================================================
   MANIFEST GENERATION (vault-manifest.toml v1)
   ======================================================================== */
function tomlString(val: string): string {
  return `"${String(val)
    .replace(/\\/g, '\\\\')
    .replace(/"/g, '\\"')
    .replace(/\n/g, '\\n')
    .replace(/\r/g, '\\r')}"`;
}

function tomlStringArray(arr: string[]): string {
  return `[${arr.map(tomlString).join(', ')}]`;
}

function buildCliCommand(): string {
  return `pergamon-get --manifest vault-manifest.toml --dest ${DEFAULT_DEST}`;
}

function generateManifestToml(usage: UsageSummary): string {
  const langs = getOrderedLanguages();
  const regs = getOrderedRegions();
  const lines: string[] = [];

  lines.push('# Pergamon Vault Manifest — generated by Build your vault');
  lines.push(`# Estimated download: ${formatSize(usage.totalBytes)} (${usage.fileCount} files)`);
  lines.push(`# Run: ${buildCliCommand()}`);
  lines.push('');
  const build = usage.build;
  lines.push('manifest_version = 1');
  lines.push(`profile = ${tomlString(DEFAULT_PROFILE)}`);
  lines.push(`storage_budget_gb = ${build.driveGb}`);
  lines.push(`media_tier = ${tomlString(build.mediaTier)}`);
  lines.push(`languages = ${tomlStringArray(langs)}`);
  lines.push(`regions = ${tomlStringArray(regs)}`);
  lines.push('');
  lines.push('[keeper]');
  lines.push('enabled = false');
  lines.push('tier = "tier0"');

  if (usage.allFiles.length === 0) {
    lines.push('');
    lines.push('# No packs or maps selected.');
  } else {
    for (const file of usage.allFiles) {
      lines.push('');
      lines.push('[[files]]');
      lines.push(`id = ${tomlString(file.id)}`);
      lines.push(`kind = ${tomlString(file.kind)}`);
      lines.push(`filename = ${tomlString(file.filename)}`);
      lines.push(`size_bytes = ${file.size_bytes}`);
      lines.push(`blake3 = ${tomlString(file.blake3)}`);
      lines.push(`urls = ${tomlStringArray(file.urls)}`);
      if (file.torrent) {
        lines.push(`torrent = ${tomlString(file.torrent)}`);
      }
    }
  }

  return `${lines.join('\n')}\n`;
}

/* ========================================================================
   RENDERING
   ======================================================================== */
function describeSelectedRegions(): string {
  const names: string[] = [];
  for (const r of catalog.regions || []) {
    if (state.selectedRegions.has(r.id)) {
      names.push(r.id === 'world-overview' ? 'World' : r.name);
    }
  }
  if (names.length === 0) return 'None';
  if (names.length <= 2) return names.join(', ');
  return `${names.slice(0, 2).join(', ')} +${names.length - 2}`;
}

function describeSelectedLanguages(): string {
  const names: string[] = [];
  for (const l of catalog.languages || []) {
    if (l.code === 'en' || state.selectedLanguages.has(l.code)) {
      names.push(l.name);
    }
  }
  if (names.length <= 2) return names.join(', ');
  return `${names.slice(0, 2).join(', ')} +${names.length - 2}`;
}

function renderBuilds(): void {
  const grid = document.getElementById('builds-grid');
  if (!grid) return;

  grid.textContent = '';

  for (const build of BUILD_TIERS) {
    const selected = state.buildId === build.id;
    const est = computeUsageForBuild(build);

    const card = document.createElement('button');
    card.type = 'button';
    card.className = `ark-build-card${selected ? ' is-selected' : ''}`;
    card.setAttribute('role', 'radio');
    card.setAttribute('aria-checked', selected ? 'true' : 'false');

    const top = document.createElement('div');
    top.className = 'ark-build-top';

    const sz = document.createElement('span');
    sz.className = 'ark-build-size mono';
    sz.textContent = build.label;

    const tag = document.createElement('span');
    tag.className = 'ark-build-tag mono';
    tag.textContent = selected ? 'Selected' : build.tag;

    top.appendChild(sz);
    top.appendChild(tag);

    const summary = document.createElement('p');
    summary.className = 'ark-build-summary';
    summary.textContent = build.summary;

    const estLine = document.createElement('div');
    estLine.className = 'ark-build-est mono';
    estLine.textContent = `~${formatSize(est.totalBytes)} download`;

    card.appendChild(top);
    card.appendChild(summary);
    card.appendChild(estLine);

    card.addEventListener('click', () => {
      state.buildId = build.id;
      renderAll();
    });

    grid.appendChild(card);
  }
}

function encodeVaultCode(usage: UsageSummary): string {
  const buildId = usage.build.id;
  const sizeTag =
    buildId === '256'
      ? '256G'
      : buildId === '512'
        ? '512G'
        : buildId === '1000'
          ? '1TB'
          : 'CUSTOM';

  const regs = getOrderedRegions().filter((id) => id !== 'world-overview');
  const regionTag = regs.length ? REGION_SHORT_CODES[regs[0]] || 'GLB' : 'GLB';

  const langs = getOrderedLanguages();
  const extraLang = langs.find((code) => code !== 'en');
  const langTag = (extraLang || langs[0] || 'en').toUpperCase();

  const packTag =
    usage.packCount === 0 || usage.packCount >= 20 ? 'ALL' : `P${String(usage.packCount)}`;

  return `${sizeTag}-${regionTag}-${langTag}-${packTag}`;
}

function buildDeepLink(vaultCode: string): string {
  return `pergamon://vault/${vaultCode}`;
}

function detectHostOsLabel(): string | null {
  const ua = (navigator.userAgent || '').toLowerCase();
  const plat = (navigator.platform || '').toLowerCase();
  if (plat.includes('mac') || ua.includes('mac os')) return 'macOS';
  if (plat.includes('win') || ua.includes('windows')) return 'Windows';
  if (plat.includes('linux') || ua.includes('linux')) return 'Linux';
  return null;
}

function renderHeroAndSummary(usage: UsageSummary): void {
  const build = usage.build;
  const isDef = isDefaultState();
  const sizeText = formatSize(usage.totalBytes);
  const vaultCode = encodeVaultCode(usage);
  const deepLink = buildDeepLink(vaultCode);

  const heroKicker = document.getElementById('hero-build-kicker');
  const heroSize = document.getElementById('hero-size');
  const heroCode = document.getElementById('hero-vault-code');
  const heroRegions = document.getElementById('hero-regions');
  const heroLangs = document.getElementById('hero-langs');
  const heroPacks = document.getElementById('hero-packs');
  const heroFit = document.getElementById('hero-fit-badge');
  const heroOpen = document.getElementById('btn-hero-open') as HTMLAnchorElement | null;

  if (heroKicker) {
    heroKicker.textContent = `${build.label}${isDef ? ' default vault' : ' vault plan'}`;
  }
  if (heroSize) heroSize.textContent = sizeText;
  if (heroCode) heroCode.textContent = vaultCode;
  if (heroRegions) heroRegions.textContent = describeSelectedRegions();
  if (heroLangs) heroLangs.textContent = describeSelectedLanguages();
  if (heroPacks) heroPacks.textContent = `${usage.packCount} of ${usage.totalPackCount} selected`;
  if (heroFit) {
    heroFit.textContent = usage.isEmpty
      ? 'Nothing selected'
      : usage.fitsDrive
        ? `Fits ${build.label} drive`
        : `Over ${build.label} drive`;
    heroFit.classList.toggle('is-over', !usage.fitsDrive && !usage.isEmpty);
  }
  if (heroOpen) {
    heroOpen.href = deepLink;
    heroOpen.setAttribute('aria-disabled', usage.isEmpty ? 'true' : 'false');
  }

  const sumSize = document.getElementById('summary-size');
  const sumSub = document.getElementById('summary-sub');
  const sumPill = document.getElementById('summary-fit-pill');
  const sumPacks = document.getElementById('sum-packs');
  const sumMaps = document.getElementById('sum-maps');
  const sumLangs = document.getElementById('sum-langs');
  const sumFiles = document.getElementById('sum-files');
  const sumCode = document.getElementById('sum-vault-code');
  const resetBtn = document.getElementById('btn-reset-defaults') as HTMLButtonElement | null;
  const sideOpen = document.getElementById('btn-sidebar-open') as HTMLAnchorElement | null;
  const sideCopyCode = document.getElementById('btn-sidebar-copy-code') as HTMLButtonElement | null;
  const openImager = document.getElementById('btn-open-imager') as HTMLAnchorElement | null;
  const copyVaultCodeBtn = document.getElementById('btn-copy-vault-code') as HTMLButtonElement | null;
  const dlBtn = document.getElementById('btn-download-manifest') as HTMLButtonElement | null;
  const copyBtn = document.getElementById('btn-copy-manifest') as HTMLButtonElement | null;

  if (sumSize) sumSize.textContent = sizeText;
  if (sumPacks) sumPacks.textContent = formatShortSize(usage.packBytes);
  if (sumMaps) sumMaps.textContent = formatShortSize(usage.mapBytes);
  if (sumLangs) sumLangs.textContent = formatShortSize(usage.langBytes);
  if (sumFiles) {
    sumFiles.textContent = `${usage.fileCount}${usage.fileCount === 1 ? ' file' : ' files'}`;
  }
  if (sumCode) sumCode.textContent = vaultCode;

  if (sumPill && sumSub) {
    sumPill.classList.remove('is-over', 'is-empty');
    if (usage.isEmpty) {
      sumPill.textContent = 'Empty';
      sumPill.classList.add('is-empty');
      sumSub.textContent = 'Select at least one pack or map to plan a vault.';
    } else if (usage.fitsDrive) {
      const remaining = Math.max(0, build.usableBytes - usage.totalBytes);
      sumPill.textContent = `Fits ${build.label} drive`;
      sumSub.textContent = `About ${formatShortSize(remaining)} free on a ${build.label} drive for notes and search index.`;
    } else {
      sumPill.textContent = `Over ${build.label} drive`;
      sumPill.classList.add('is-over');
      sumSub.textContent = `Exceeds a ${build.label} drive (~${Math.round(build.usableBytes / GIB)} GB usable). Trim a pack or pick a larger build.`;
    }
  }

  const denom = Math.max(build.usableBytes, usage.totalBytes);
  const pPct = denom > 0 ? (usage.packBytes / denom) * 100 : 0;
  const mPct = denom > 0 ? (usage.mapBytes / denom) * 100 : 0;
  const lPct = denom > 0 ? (usage.langBytes / denom) * 100 : 0;
  const totalPct = Math.min(100, Math.round((usage.totalBytes / build.usableBytes) * 100));

  const elP = document.getElementById('meter-packs');
  const elM = document.getElementById('meter-maps');
  const elL = document.getElementById('meter-langs');
  const bar = document.getElementById('size-progressbar');

  if (elP) elP.style.width = `${pPct.toFixed(2)}%`;
  if (elM) elM.style.width = `${mPct.toFixed(2)}%`;
  if (elL) elL.style.width = `${lPct.toFixed(2)}%`;
  if (bar) {
    bar.setAttribute('aria-label', `Estimated size against ${build.label} drive`);
    bar.setAttribute('aria-valuenow', String(totalPct));
  }

  if (resetBtn) resetBtn.hidden = isDef;
  if (sideOpen) {
    sideOpen.href = deepLink;
    sideOpen.setAttribute('aria-disabled', usage.isEmpty ? 'true' : 'false');
  }
  if (openImager) {
    openImager.href = deepLink;
    openImager.setAttribute('aria-disabled', usage.isEmpty ? 'true' : 'false');
  }
  if (sideCopyCode) sideCopyCode.disabled = usage.isEmpty;
  if (copyVaultCodeBtn) copyVaultCodeBtn.disabled = usage.isEmpty;
  if (dlBtn) dlBtn.disabled = usage.isEmpty;
  if (copyBtn) copyBtn.disabled = usage.isEmpty;
}

function renderRegions(): void {
  const grid = document.getElementById('regions-grid');
  const worldToggle = document.getElementById('toggle-world-overview') as HTMLInputElement | null;
  const worldSize = document.getElementById('world-overview-size');
  if (!grid) return;

  grid.textContent = '';

  for (const region of catalog.regions || []) {
    if (region.id === 'world-overview') {
      if (worldToggle) worldToggle.checked = state.selectedRegions.has('world-overview');
      if (worldSize) worldSize.textContent = formatShortSize(region.size_bytes);
      continue;
    }

    const selected = state.selectedRegions.has(region.id);
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `ark-choice${selected ? ' is-selected' : ''}`;
    btn.setAttribute('aria-pressed', selected ? 'true' : 'false');

    const top = document.createElement('div');
    top.className = 'ark-choice-top';

    const name = document.createElement('span');
    name.className = 'ark-choice-name';
    name.textContent = region.name;

    const sz = document.createElement('span');
    sz.className = 'ark-choice-size mono';
    sz.textContent = formatShortSize(region.size_bytes);

    top.appendChild(name);
    top.appendChild(sz);

    const sub = document.createElement('span');
    sub.className = 'ark-choice-sub';
    sub.textContent = selected ? 'Included in archive' : 'Streets, terrain, trails';

    btn.appendChild(top);
    btn.appendChild(sub);

    btn.addEventListener('click', () => {
      if (state.selectedRegions.has(region.id)) {
        state.selectedRegions.delete(region.id);
      } else {
        state.selectedRegions.add(region.id);
      }
      renderAll();
    });

    grid.appendChild(btn);
  }
}

function renderLanguages(): void {
  const grid = document.getElementById('languages-grid');
  if (!grid) return;

  const mediaTier = getActiveBuild().mediaTier;
  grid.textContent = '';

  for (const lang of catalog.languages || []) {
    const isBase = Boolean(lang.included_in_base);
    const selected = isBase || state.selectedLanguages.has(lang.code);
    const packSize = lang.pack?.sizes_bytes?.[mediaTier] || 0;

    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `ark-choice${selected ? ' is-selected' : ''}${isBase ? ' is-locked' : ''}`;
    btn.setAttribute('aria-pressed', selected ? 'true' : 'false');
    if (isBase) {
      btn.setAttribute('aria-disabled', 'true');
    }

    const top = document.createElement('div');
    top.className = 'ark-choice-top';

    const name = document.createElement('span');
    name.className = 'ark-choice-name';
    name.textContent = lang.name;

    const sz = document.createElement('span');
    sz.className = 'ark-choice-size mono';
    sz.textContent = isBase ? 'Base' : `+${formatShortSize(packSize)}`;

    top.appendChild(name);
    top.appendChild(sz);

    const sub = document.createElement('span');
    sub.className = 'ark-choice-sub';
    sub.textContent = isBase ? `${lang.native} · Included` : lang.native;

    btn.appendChild(top);
    btn.appendChild(sub);

    if (!isBase) {
      btn.addEventListener('click', () => {
        if (state.selectedLanguages.has(lang.code)) {
          state.selectedLanguages.delete(lang.code);
        } else {
          state.selectedLanguages.add(lang.code);
        }
        renderAll();
      });
    }

    grid.appendChild(btn);
  }
}

function renderPillars(): void {
  const list = document.getElementById('pillars-list');
  if (!list) return;

  const mediaTier = getActiveBuild().mediaTier;
  list.textContent = '';

  for (const pillar of catalog.pillars || []) {
    const packs = pillar.packs || [];
    let selectedCount = 0;
    let selectedBytes = 0;

    for (const pk of packs) {
      if (state.selectedPackIds.has(pk.id)) {
        selectedCount += 1;
        selectedBytes += pk.sizes_bytes?.[mediaTier] || 0;
      }
    }

    const isAll = selectedCount === packs.length && packs.length > 0;
    const isNone = selectedCount === 0;
    const isPartial = !isAll && !isNone;
    const isOpen = state.expandedPillars.has(pillar.id);

    const item = document.createElement('article');
    item.className = `ark-pillar${isNone ? ' is-empty' : ''}${isOpen ? ' is-open' : ''}`;

    const row = document.createElement('div');
    row.className = 'ark-pillar-row';

    const toggleLabel = document.createElement('label');
    toggleLabel.className = 'ark-pillar-toggle-label';
    toggleLabel.setAttribute('aria-label', `Toggle ${pillar.title}`);

    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.checked = isAll;
    cb.indeterminate = isPartial;
    cb.addEventListener('change', () => {
      if (isAll || isPartial) {
        for (const pk of packs) {
          state.selectedPackIds.delete(pk.id);
        }
      } else {
        for (const pk of packs) {
          state.selectedPackIds.add(pk.id);
        }
      }
      renderAll();
    });

    const box = document.createElement('span');
    box.className = 'ark-check-box';
    box.setAttribute('aria-hidden', 'true');

    toggleLabel.appendChild(cb);
    toggleLabel.appendChild(box);

    const info = document.createElement('div');
    info.className = 'ark-pillar-info';

    const titleLine = document.createElement('div');
    titleLine.className = 'ark-pillar-title-line';

    const num = document.createElement('span');
    num.className = 'ark-pillar-num mono';
    num.textContent = pillar.id < 10 ? `0${pillar.id}` : String(pillar.id);

    const title = document.createElement('span');
    title.className = 'ark-pillar-name';
    title.textContent = pillar.title;

    titleLine.appendChild(num);
    titleLine.appendChild(title);

    const desc = document.createElement('p');
    desc.className = 'ark-pillar-desc';
    desc.textContent = pillar.description;

    info.appendChild(titleLine);
    info.appendChild(desc);

    const meta = document.createElement('div');
    meta.className = 'ark-pillar-meta';

    const szEl = document.createElement('span');
    szEl.className = 'ark-pillar-size mono';
    szEl.textContent = formatShortSize(selectedBytes);

    const expandBtn = document.createElement('button');
    expandBtn.type = 'button';
    expandBtn.className = 'ark-expand-btn';
    expandBtn.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
    expandBtn.innerHTML =
      `<span>${selectedCount}/${packs.length}</span>` +
      '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="square" stroke-linejoin="miter" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg>';

    expandBtn.addEventListener('click', () => {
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

    const panel = document.createElement('div');
    panel.className = 'ark-packs-panel';
    panel.hidden = !isOpen;

    for (const pack of packs) {
      const checked = state.selectedPackIds.has(pack.id);
      const packSz = pack.sizes_bytes?.[mediaTier] || 0;
      const display = getPackDisplay(pack, mediaTier);

      const packRow = document.createElement('label');
      packRow.className = 'ark-pack-item';

      const pcb = document.createElement('input');
      pcb.type = 'checkbox';
      pcb.checked = checked;
      pcb.addEventListener('change', () => {
        if (pcb.checked) {
          state.selectedPackIds.add(pack.id);
        } else {
          state.selectedPackIds.delete(pack.id);
        }
        renderAll();
      });

      const pbox = document.createElement('span');
      pbox.className = 'ark-check-box';
      pbox.setAttribute('aria-hidden', 'true');

      const pcopy = document.createElement('span');
      pcopy.className = 'ark-pack-copy';

      const ptitle = document.createElement('span');
      ptitle.className = 'ark-pack-title';
      ptitle.textContent = display.title;

      const psrc = document.createElement('span');
      psrc.className = 'ark-pack-sources';
      psrc.textContent = display.sources;

      pcopy.appendChild(ptitle);
      pcopy.appendChild(psrc);

      const psz = document.createElement('span');
      psz.className = 'ark-pack-size mono';
      psz.textContent = formatShortSize(packSz);

      packRow.appendChild(pcb);
      packRow.appendChild(pbox);
      packRow.appendChild(pcopy);
      packRow.appendChild(psz);

      panel.appendChild(packRow);
    }

    item.appendChild(panel);
    list.appendChild(item);
  }
}

function renderOutputs(usage: UsageSummary): void {
  const vaultCode = encodeVaultCode(usage);
  const deepLink = buildDeepLink(vaultCode);
  const codeDisplayEl = document.getElementById('vault-code-display');
  const handoffPreviewEl = document.getElementById('imager-handoff-preview');
  const cmdEl = document.getElementById('cli-cmd');
  const manifestEl = document.getElementById('manifest-preview');

  if (codeDisplayEl) codeDisplayEl.textContent = vaultCode;

  if (handoffPreviewEl) {
    const regs = getOrderedRegions();
    const langs = getOrderedLanguages();
    handoffPreviewEl.textContent = [
      `Deep link: ${deepLink}`,
      `Estimate:  ${usage.fileCount} files (${formatSize(usage.totalBytes)})`,
      `Regions:   ${regs.length ? regs.join(', ') : 'none'}`,
      `Languages: ${langs.join(', ')}`,
      'Verify:    Direct to USB · BLAKE3 verified',
    ].join('\n');
  }

  if (cmdEl) cmdEl.textContent = buildCliCommand();

  if (manifestEl) {
    manifestEl.textContent = generateManifestToml(usage);
  }
}

function renderAll(): void {
  const usage = computeUsage();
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
function showStatus(msg: string): void {
  const el = document.getElementById('summary-status');
  if (!el) return;
  el.textContent = msg;
  if (toastTimer !== null) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    el.textContent = '';
    toastTimer = null;
  }, 3000);
}

function showVaultCodeStatus(msg: string): void {
  const el = document.getElementById('vault-code-status');
  if (!el) return;
  el.textContent = msg;
  if (vaultCodeToastTimer !== null) window.clearTimeout(vaultCodeToastTimer);
  vaultCodeToastTimer = window.setTimeout(() => {
    el.textContent = '';
    vaultCodeToastTimer = null;
  }, 2500);
}

function showCmdStatus(msg: string): void {
  const el = document.getElementById('cmd-copy-status');
  if (!el) return;
  el.textContent = msg;
  if (cmdToastTimer !== null) window.clearTimeout(cmdToastTimer);
  cmdToastTimer = window.setTimeout(() => {
    el.textContent = '';
    cmdToastTimer = null;
  }, 2500);
}

function fallbackCopy(text: string): boolean {
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.setAttribute('readonly', '');
  ta.style.position = 'fixed';
  ta.style.left = '-9999px';
  document.body.appendChild(ta);
  ta.select();
  let ok = false;
  try {
    ok = document.execCommand('copy');
  } catch {
    ok = false;
  }
  document.body.removeChild(ta);
  return ok;
}

function copyText(text: string, onDone: (ok: boolean) => void): void {
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    navigator.clipboard
      .writeText(text)
      .then(() => {
        onDone(true);
      })
      .catch(() => {
        onDone(fallbackCopy(text));
      });
  } else {
    onDone(fallbackCopy(text));
  }
}

function triggerManifestDownload(scrollToDownload: boolean): void {
  const usage = computeUsage();
  if (usage.isEmpty) {
    showStatus('Select at least one pack or map first.');
    return;
  }

  const content = generateManifestToml(usage);
  const blob = new Blob([content], { type: 'application/toml;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = url;
  link.download = 'vault-manifest.toml';
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  window.setTimeout(() => {
    URL.revokeObjectURL(url);
  }, 1000);

  showStatus('Downloaded vault-manifest.toml');
  showCmdStatus('Downloaded vault-manifest.toml');

  if (scrollToDownload) {
    const target = document.getElementById('download');
    if (target && typeof target.scrollIntoView === 'function') {
      target.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }
  }
}

/* ========================================================================
   SHARED LANDING PAGE CHROME (Mobile Menu + Footer Horizon)
   ======================================================================== */
function initMobileMenu(): void {
  const trigger = document.getElementById('menu-trigger');
  const drawer = document.getElementById('menu-drawer');
  if (!trigger || !drawer) return;

  const setOpen = (open: boolean, restoreFocus: boolean): void => {
    trigger.setAttribute('aria-expanded', open ? 'true' : 'false');
    drawer.hidden = !open;
    if (!open && restoreFocus) trigger.focus();
  };

  trigger.addEventListener('click', () => {
    setOpen(trigger.getAttribute('aria-expanded') !== 'true', false);
  });

  drawer.addEventListener('click', (e) => {
    const target = e.target as Element | null;
    if (target?.closest('a')) setOpen(false, false);
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && !drawer.hidden) setOpen(false, true);
  });

  if (typeof window.matchMedia === 'function') {
    const mq = window.matchMedia('(min-width: 768px)');
    if (typeof mq.addEventListener === 'function') {
      mq.addEventListener('change', (e) => {
        if (e.matches && !drawer.hidden) setOpen(false, false);
      });
    }
  }
}

function initCtaHorizon(): void {
  const canvas = document.getElementById('cta-horizon') as HTMLCanvasElement | null;
  if (!canvas) return;
  const ctx = canvas.getContext('2d', { alpha: false });
  if (!ctx) return;

  const BAYER = [
    [0 / 16, 8 / 16, 2 / 16, 10 / 16],
    [12 / 16, 4 / 16, 14 / 16, 6 / 16],
    [3 / 16, 11 / 16, 1 / 16, 9 / 16],
    [15 / 16, 7 / 16, 13 / 16, 5 / 16],
  ];

  const SCALE = 4;
  const PAL: [number, number, number][] = [
    [9, 22, 17],
    [12, 28, 22],
    [18, 41, 32],
    [25, 56, 44],
    [34, 72, 57],
  ];

  const hash = (n: number): number => {
    const x = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
    return x - Math.floor(x);
  };

  const render = (): void => {
    const rect = canvas.getBoundingClientRect();
    const pw = Math.max(160, Math.ceil((rect.width || window.innerWidth) / SCALE));
    const ph = Math.max(64, Math.ceil((rect.height || 240) / SCALE));
    canvas.width = pw;
    canvas.height = ph;
    const img = ctx.createImageData(pw, ph);
    const data = img.data;

    const set = (x: number, y: number, idx: number): void => {
      if (x < 0 || x >= pw || y < 0 || y >= ph) return;
      const c = PAL[Math.max(0, Math.min(PAL.length - 1, idx))];
      const o = (y * pw + x) * 4;
      data[o] = c[0];
      data[o + 1] = c[1];
      data[o + 2] = c[2];
      data[o + 3] = 255;
    };

    for (let y = 0; y < ph; y += 1) {
      const ny = y / ph;
      for (let x = 0; x < pw; x += 1) {
        let val = 3.0;
        if (ny > 0.35 && ny < 0.72) {
          const haze = 1 - Math.abs(ny - 0.54) / 0.19;
          val += Math.max(0, haze) * 0.55;
        } else if (ny >= 0.72) {
          val = 1.0 - ((ny - 0.72) / 0.28) * 0.8;
        }
        const lo = Math.floor(val);
        const idx = val - lo > BAYER[y & 3][x & 3] ? Math.min(4, lo + 1) : lo;
        set(x, y, idx);
      }
    }

    const backBase = Math.round(ph * 0.7);
    for (let bx = 0; bx < pw; bx += 6) {
      const bh = 10 + Math.floor(hash(bx * 13.3) * 18);
      const br = Math.max(2, Math.round(bh * 0.24));
      const bcx = bx + Math.floor(hash(bx * 7.1) * 3);
      for (let bdy = 0; bdy < bh; bdy += 1) {
        const by = backBase - bdy;
        const bhw = Math.round((1 - bdy / bh) * br + (bdy % 2 === 0 ? 0.5 : 0));
        for (let btx = bcx - bhw; btx <= bcx + bhw; btx += 1) {
          set(btx, by, 2);
        }
      }
    }

    const fgBase = Math.round(ph * 0.76);
    for (let fx = 0; fx < pw; fx += 5) {
      const fh = 9 + Math.floor(hash(fx * 23.7 + 4) * 20);
      const fr = Math.max(2, Math.round(fh * 0.26));
      const fcx = fx + Math.floor(hash(fx * 11.9) * 3);
      for (let fdy = 0; fdy < fh; fdy += 1) {
        const fy = fgBase - fdy;
        const fhw = Math.round((1 - fdy / fh) * fr + (fdy % 3 === 0 ? 0.6 : 0));
        for (let ftx = fcx - fhw; ftx <= fcx + fhw; ftx += 1) {
          set(ftx, fy, 1);
        }
      }
    }

    for (let gy = fgBase; gy < ph; gy += 1) {
      const f = (gy - fgBase) / Math.max(ph - fgBase, 1);
      for (let gx = 0; gx < pw; gx += 1) {
        const gv = 1.0 - f * 0.9;
        set(gx, gy, gv > BAYER[gy & 3][gx & 3] ? 1 : 0);
      }
    }

    ctx.putImageData(img, 0, 0);
  };

  render();
  window.addEventListener('resize', render, { passive: true });
}

/* ========================================================================
   EVENT WIRING & BOOT
   ======================================================================== */
function bindEvents(): void {
  const dlImagerBtn = document.getElementById('btn-download-imager');
  if (dlImagerBtn) {
    const osLabel = detectHostOsLabel();
    if (osLabel) {
      dlImagerBtn.textContent = `Download Imager for ${osLabel}`;
    }
  }

  const handleOpenImagerClick = (e: MouseEvent, scrollToHandoff: boolean): void => {
    const usage = computeUsage();
    if (usage.isEmpty) {
      e.preventDefault();
      showStatus('Select at least one pack or map first.');
      return;
    }
    const code = encodeVaultCode(usage);
    showStatus(`Opening ${code} in Pergamon Imager`);
    showVaultCodeStatus(`Launched ${code}`);
    if (scrollToHandoff) {
      const target = document.getElementById('download');
      if (target && typeof target.scrollIntoView === 'function') {
        target.scrollIntoView({ behavior: 'smooth', block: 'start' });
      }
    }
  };

  const heroOpen = document.getElementById('btn-hero-open');
  if (heroOpen) {
    heroOpen.addEventListener('click', (e) => {
      handleOpenImagerClick(e, true);
    });
  }

  const sideOpen = document.getElementById('btn-sidebar-open');
  if (sideOpen) {
    sideOpen.addEventListener('click', (e) => {
      handleOpenImagerClick(e, true);
    });
  }

  const openImager = document.getElementById('btn-open-imager');
  if (openImager) {
    openImager.addEventListener('click', (e) => {
      handleOpenImagerClick(e, false);
    });
  }

  const copyVaultCode = (): void => {
    const usage = computeUsage();
    if (usage.isEmpty) return;
    const code = encodeVaultCode(usage);
    copyText(code, (ok) => {
      const msg = ok ? `Copied ${code}` : 'Copy failed. Select the code manually.';
      showStatus(msg);
      showVaultCodeStatus(msg);
    });
  };

  const sideCopyCode = document.getElementById('btn-sidebar-copy-code');
  if (sideCopyCode) {
    sideCopyCode.addEventListener('click', copyVaultCode);
  }

  const copyVaultCodeBtn = document.getElementById('btn-copy-vault-code');
  if (copyVaultCodeBtn) {
    copyVaultCodeBtn.addEventListener('click', copyVaultCode);
  }

  const dlBtn = document.getElementById('btn-download-manifest');
  if (dlBtn) {
    dlBtn.addEventListener('click', () => {
      triggerManifestDownload(false);
    });
  }

  const copyManifestBtn = document.getElementById('btn-copy-manifest');
  if (copyManifestBtn) {
    copyManifestBtn.addEventListener('click', () => {
      const usage = computeUsage();
      if (usage.isEmpty) return;
      copyText(generateManifestToml(usage), (ok) => {
        showCmdStatus(ok ? 'Manifest copied to clipboard' : 'Copy failed. Inspect below.');
      });
    });
  }

  const copyCmdBtn = document.getElementById('btn-copy-cmd');
  if (copyCmdBtn) {
    copyCmdBtn.addEventListener('click', () => {
      copyText(buildCliCommand(), (ok) => {
        showCmdStatus(ok ? 'Copied to clipboard' : 'Copy failed. Select the command manually.');
      });
    });
  }

  const resetBtn = document.getElementById('btn-reset-defaults');
  if (resetBtn) {
    resetBtn.addEventListener('click', () => {
      state = createDefaultState(catalog);
      renderAll();
      showStatus('Restored default selections');
    });
  }

  const worldToggle = document.getElementById('toggle-world-overview') as HTMLInputElement | null;
  if (worldToggle) {
    worldToggle.addEventListener('change', () => {
      if (worldToggle.checked) {
        state.selectedRegions.add('world-overview');
      } else {
        state.selectedRegions.delete('world-overview');
      }
      renderAll();
    });
  }

  const allBtn = document.getElementById('btn-packs-all');
  if (allBtn) {
    allBtn.addEventListener('click', () => {
      state.selectedPackIds = new Set(getAllPackIds(catalog));
      renderAll();
    });
  }

  const essBtn = document.getElementById('btn-packs-essential');
  if (essBtn) {
    essBtn.addEventListener('click', () => {
      state.selectedPackIds.clear();
      for (const pillar of catalog.pillars || []) {
        for (const pack of pillar.packs || []) {
          if (pack.essential) state.selectedPackIds.add(pack.id);
        }
      }
      renderAll();
    });
  }
}

function boot(): void {
  initMobileMenu();
  initCtaHorizon();
  bindEvents();
  renderAll();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', boot, { once: true });
} else {
  boot();
}
