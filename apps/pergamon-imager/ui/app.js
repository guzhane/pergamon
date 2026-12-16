(() => {
  "use strict";

  const GB = 1_000_000_000;
  const GIB = 1024 * 1024 * 1024;
  const OS_OVERHEAD_BYTES = 2_685_403_136;

  const isTauri = Boolean(window.__TAURI__ && window.__TAURI__.core);

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = String(text);
    return node;
  }

  async function invokeBackend(cmd, args = {}) {
    if (isTauri) {
      return window.__TAURI__.core.invoke(cmd, args);
    }
    return previewFallback(cmd, args);
  }

  // Clean browser preview fallback when opened outside Tauri
  const PREVIEW_CATALOG = {
    catalog_version: "2026.12-preview",
    imager_presets: [
      {
        key: "256",
        catalog_preset_id: "civilization-180",
        title: "256 GB Core",
        subtitle: "Text + diagrams",
        description: "All 10 Civilization Pillars in ultra-compressed text & diagrams mode, plus regional vector maps.",
        recommended_drive_gb: 256,
        media_tier: "diagrams",
        default_selection: {
          preset_id: "256",
          media_tier: "diagrams",
          regions: ["world-overview", "north-america"],
          languages: ["en"],
          pack_ids: ["open-trauma-midwifery", "wikimed-who", "wikipedia-full", "natural-earth-gazetteer"],
          keeper_model_id: "qwen2.5-1.5b",
          specialist_ids: [],
        },
        estimate: {
          content_bytes: 56_369_944_160,
          os_partitions_bytes: OS_OVERHEAD_BYTES,
          perg_data_bytes: 8 * GIB,
          total_required_bytes: 67_645_281_888,
          recommended_headroom_bytes: 12.8 * GB,
          target_drive_bytes: 256 * GB,
          remaining_bytes: 256 * GB - 67_645_281_888,
          fits_drive: true,
          fits_with_headroom: true,
          pack_count: 4,
          download_item_count: 7,
        },
      },
      {
        key: "512",
        catalog_preset_id: "stronghold-500",
        title: "512 GB With Photos",
        subtitle: "Essential ID photos",
        description: "Adds botany, clinical, and hardware repair identification photos across all 10 Pillars.",
        recommended_drive_gb: 512,
        media_tier: "standard",
        default_selection: {
          preset_id: "512",
          media_tier: "standard",
          regions: ["world-overview", "north-america"],
          languages: ["en"],
          pack_ids: ["open-trauma-midwifery", "wikimed-who", "wikipedia-full", "natural-earth-gazetteer"],
          keeper_model_id: "qwen2.5-1.5b",
          specialist_ids: [],
        },
        estimate: {
          content_bytes: 105_119_324_568,
          os_partitions_bytes: OS_OVERHEAD_BYTES,
          perg_data_bytes: 16 * GIB,
          total_required_bytes: 124_984_596_888,
          recommended_headroom_bytes: 25.6 * GB,
          target_drive_bytes: 512 * GB,
          remaining_bytes: 512 * GB - 124_984_596_888,
          fits_drive: true,
          fits_with_headroom: true,
          pack_count: 4,
          download_item_count: 7,
        },
      },
      {
        key: "1000",
        catalog_preset_id: "archive-1000",
        title: "1 TB With Video",
        subtitle: "Full video + multi-region",
        description: "Complete 10-Pillar corpus with 480p instructional video packs, multi-region maps, and Scholar AI.",
        recommended_drive_gb: 1000,
        media_tier: "full",
        default_selection: {
          preset_id: "1000",
          media_tier: "full",
          regions: ["world-overview", "north-america", "europe"],
          languages: ["en"],
          pack_ids: ["open-trauma-midwifery", "wikimed-who", "wikipedia-full", "open-skills-video", "natural-earth-gazetteer"],
          keeper_model_id: "qwen2.5-7b",
          specialist_ids: [],
        },
        estimate: {
          content_bytes: 349_374_114_691,
          os_partitions_bytes: OS_OVERHEAD_BYTES,
          perg_data_bytes: 32 * GIB,
          total_required_bytes: 386_419_256_211,
          recommended_headroom_bytes: 50 * GB,
          target_drive_bytes: 1000 * GB,
          remaining_bytes: 1000 * GB - 386_419_256_211,
          fits_drive: true,
          fits_with_headroom: true,
          pack_count: 5,
          download_item_count: 11,
        },
      },
    ],
    pillars: [
      {
        id: 1,
        slug: "medicine",
        title: "Medicine & Health",
        packs: [
          { id: "open-trauma-midwifery", title: "Open Field Medicine & Trauma", essential: true, sizes_bytes: { diagrams: 966_367_641, standard: 1_717_986_918, full: 2_576_980_377 }, media_files: [] },
          { id: "wikimed-who", title: "WikiMed & WHO Clinical Guidelines", essential: true, sizes_bytes: { diagrams: 7_301_444_403, standard: 14_495_514_624, full: 17_179_869_184 }, media_files: [] },
        ],
      },
      {
        id: 9,
        slug: "education",
        title: "Education & Reference",
        packs: [
          { id: "wikipedia-full", title: "Full Wikipedia & Sister Projects", essential: false, sizes_bytes: { diagrams: 23_085_449_216, standard: 62_277_025_792, full: 79_456_894_976 }, media_files: [] },
          { id: "open-skills-video", title: "Instructional Video + Transcripts", essential: false, sizes_bytes: { diagrams: 644_245_094, standard: 4_080_218_931, full: 198_642_237_440 }, media_files: [{ id: "m1" }, { id: "m2" }] },
        ],
      },
      {
        id: 10,
        slug: "local",
        title: "Local & Community",
        packs: [
          { id: "natural-earth-gazetteer", title: "Natural Earth Gazetteer", essential: true, sizes_bytes: { diagrams: 2_040_109_465, standard: 3_650_722_201, full: 5_153_960_755 }, media_files: [] },
        ],
      },
    ],
    regions: [
      { id: "world-overview", name: "World Overview Atlas", detail: "Global vector tiles", size_bytes: 4_080_218_931 },
      { id: "north-america", name: "North America", detail: "High-detail streets, trails & water", size_bytes: 17_716_740_096 },
      { id: "europe", name: "Europe", detail: "High-detail roads, footpaths & contours", size_bytes: 19_542_101_196 },
    ],
    languages: [
      { code: "en", name: "English", native: "English", included_in_base: true, pack: null },
      { code: "es", name: "Spanish", native: "Español", included_in_base: false, pack: { sizes_bytes: { diagrams: 9_126_805_504, standard: 15_247_133_900, full: 20_937_965_568 } } },
      { code: "fr", name: "French", native: "Français", included_in_base: false, pack: { sizes_bytes: { diagrams: 8_804_682_956, standard: 14_602_888_806, full: 19_864_223_744 } } },
    ],
    keeper_models: [
      { id: "none", name: "Tier 0: Pure Index (No AI)", tier_label: "Tier 0", ram_label: "0 MB AI", size_bytes: 0 },
      { id: "qwen2.5-1.5b", name: "Qwen2.5-1.5B", tier_label: "Tier 2 — Compact", ram_label: "~1.6 GB RAM", size_bytes: 1_181_116_006 },
      { id: "qwen2.5-7b", name: "Qwen2.5-7B", tier_label: "Tier 3 — Scholar", ram_label: "~5.8 GB RAM", size_bytes: 5_025_111_736 },
    ],
  };

  const PREVIEW_DRIVES = [
    {
      id: "preview-usb-1",
      name: "SanDisk Extreme Pro",
      capacity_bytes: 256 * GB,
      bus_type: "USB 3.2",
      removable: true,
      is_system_disk: false,
      mount_points: [],
      has_pergamon_partition: false,
    },
    {
      id: "preview-usb-2",
      name: "Samsung BAR Plus",
      capacity_bytes: 512 * GB,
      bus_type: "USB 3.1",
      removable: true,
      is_system_disk: false,
      mount_points: ["/media/PERGAMON"],
      has_pergamon_partition: true,
    },
  ];

  function computePreviewEstimate(selection, driveCapacityBytes) {
    const tier = selection?.media_tier || "diagrams";
    const packIds = new Set(selection?.pack_ids || []);
    const regionIds = new Set(selection?.regions || []);
    const langCodes = new Set(selection?.languages || []);

    let packsBytes = 0;
    let packCount = 0;
    let downloadItemCount = 0;
    for (const pillar of PREVIEW_CATALOG.pillars) {
      for (const pack of pillar.packs) {
        if (packIds.has(pack.id)) {
          packsBytes += pack.sizes_bytes[tier] || 0;
          packCount += 1;
          downloadItemCount += 1;
          if (tier === "full" && Array.isArray(pack.media_files)) {
            downloadItemCount += pack.media_files.length;
          }
        }
      }
    }

    let regionsBytes = 0;
    for (const region of PREVIEW_CATALOG.regions) {
      if (regionIds.has(region.id)) {
        regionsBytes += region.size_bytes;
        downloadItemCount += 1;
      }
    }

    let languagesBytes = 0;
    for (const lang of PREVIEW_CATALOG.languages) {
      if (!lang.included_in_base && langCodes.has(lang.code) && lang.pack) {
        languagesBytes += lang.pack.sizes_bytes[tier] || 0;
        downloadItemCount += 1;
      }
    }

    let modelsBytes = 0;
    const model = PREVIEW_CATALOG.keeper_models.find((m) => m.id === selection?.keeper_model_id);
    if (model && model.size_bytes > 0) {
      modelsBytes += model.size_bytes;
      downloadItemCount += 1;
    }

    const preset =
      PREVIEW_CATALOG.imager_presets.find(
        (p) => p.key === selection?.preset_id || p.catalog_preset_id === selection?.preset_id
      ) || PREVIEW_CATALOG.imager_presets[0];
    const driveBytes = driveCapacityBytes || preset.recommended_drive_gb * GB;
    const pergData = driveBytes < 384 * GB ? 8 * GIB : driveBytes < 768 * GB ? 16 * GIB : 32 * GIB;
    const contentBytes = packsBytes + regionsBytes + languagesBytes + modelsBytes;
    const totalRequired = contentBytes + OS_OVERHEAD_BYTES + pergData;
    const headroom = Math.max(Math.floor(driveBytes / 20), 4 * GIB);

    return {
      packs_bytes: packsBytes,
      regions_bytes: regionsBytes,
      languages_bytes: languagesBytes,
      models_bytes: modelsBytes,
      content_bytes: contentBytes,
      os_partitions_bytes: OS_OVERHEAD_BYTES,
      perg_data_bytes: pergData,
      total_required_bytes: totalRequired,
      recommended_headroom_bytes: headroom,
      target_drive_bytes: driveBytes,
      remaining_bytes: driveBytes - totalRequired,
      fits_drive: totalRequired <= driveBytes,
      fits_with_headroom: totalRequired + headroom <= driveBytes,
      pack_count: packCount,
      download_item_count: downloadItemCount,
    };
  }

  async function previewFallback(cmd, args) {
    if (cmd === "list_catalog") return PREVIEW_CATALOG;
    if (cmd === "list_drives") return PREVIEW_DRIVES;
    if (cmd === "estimate_vault") {
      return computePreviewEstimate(args.selection, args.driveCapacityBytes);
    }
    if (cmd === "decode_vault_code") {
      const text = (args.input || "").trim().toUpperCase();
      if (text.startsWith("512G")) return structuredClone(PREVIEW_CATALOG.imager_presets[1].default_selection);
      if (text.startsWith("1TB")) return structuredClone(PREVIEW_CATALOG.imager_presets[2].default_selection);
      if (text.startsWith("256G")) return structuredClone(PREVIEW_CATALOG.imager_presets[0].default_selection);
      throw new Error("Unrecognized vault code. Try 256G-NA-EN-ALL.");
    }
    if (
      cmd === "pause_download" ||
      cmd === "resume_download" ||
      cmd === "cancel_operation" ||
      cmd === "set_p2p_enabled"
    ) {
      return null;
    }
    throw new Error("Preview mode: connect a real USB drive inside the desktop app to flash.");
  }

  // Application state
  const state = {
    step: 1,
    catalog: null,
    selection: null,
    estimate: null,
    drives: [],
    selectedDriveId: null,
    paused: false,
    p2pEnabled: false,
  };

  // DOM references
  const els = {
    presetGrid: document.getElementById("preset-grid"),
    summarySize: document.getElementById("summary-size-label"),
    summaryFit: document.getElementById("summary-fit-badge"),
    vaultCodeInput: document.getElementById("vault-code-input"),
    vaultCodeFeedback: document.getElementById("vault-code-feedback"),
    driveList: document.getElementById("drive-list"),
    capacityBanner: document.getElementById("capacity-banner"),
    capacityBannerText: document.getElementById("capacity-banner-text"),
    btnStep1Next: document.getElementById("btn-step1-next"),
    btnStep2Back: document.getElementById("btn-step2-back"),
    btnStep2Next: document.getElementById("btn-step2-next"),
    btnRefreshDrives: document.getElementById("btn-refresh-drives"),
    btnCustomize: document.getElementById("btn-customize"),
    btnApplyCode: document.getElementById("btn-apply-code"),
    btnCloneStick: document.getElementById("btn-clone-stick"),
    btnUpdateStick: document.getElementById("btn-update-stick"),
    modalCustomize: document.getElementById("modal-customize"),
    sheetSizeSummary: document.getElementById("sheet-size-summary"),
    modalConfirm: document.getElementById("modal-confirm"),
    confirmDriveName: document.getElementById("confirm-drive-name"),
    confirmDriveSize: document.getElementById("confirm-drive-size"),
    toggleP2pConfirm: document.getElementById("toggle-p2p-confirm"),
    modalSecondary: document.getElementById("modal-secondary"),
    secondaryTitle: document.getElementById("secondary-title"),
    secondaryBody: document.getElementById("secondary-body"),
    progressPanel: document.getElementById("progress-panel"),
    donePanel: document.getElementById("done-panel"),
    progressTitle: document.getElementById("progress-title"),
    progressSubtitle: document.getElementById("progress-subtitle"),
    progressItemName: document.getElementById("progress-item-name"),
    progressPercent: document.getElementById("progress-percent"),
    progressBarTrack: document.getElementById("progress-bar-track"),
    progressBarFill: document.getElementById("progress-bar-fill"),
    progressBytes: document.getElementById("progress-bytes"),
    progressSpeed: document.getElementById("progress-speed"),
    progressEta: document.getElementById("progress-eta"),
    progressErrorBanner: document.getElementById("progress-error-banner"),
    progressLog: document.getElementById("progress-log"),
    toggleP2p: document.getElementById("toggle-p2p"),
    btnPauseResume: document.getElementById("btn-pause-resume"),
    btnCancelOp: document.getElementById("btn-cancel-op"),
    btnStartOver: document.getElementById("btn-start-over"),
  };

  function formatBytes(bytes) {
    const abs = Math.abs(bytes);
    if (abs >= 1_000_000_000_000) return `${(bytes / 1_000_000_000_000).toFixed(2)} TB`;
    if (abs >= 1_000_000_000) return `${(bytes / 1_000_000_000).toFixed(1)} GB`;
    if (abs >= 1_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`;
    if (abs >= 1_000) return `${(bytes / 1_000).toFixed(0)} KB`;
    return `${bytes} B`;
  }

  function formatGiB(bytes) {
    return `${Math.round(bytes / GIB)} GiB`;
  }

  function formatEta(secs) {
    if (secs == null) return "ETA —";
    if (secs < 60) return `ETA ${secs}s`;
    const mins = Math.floor(secs / 60);
    if (mins < 60) return `ETA ${mins}m`;
    const hrs = Math.floor(mins / 60);
    return `ETA ${hrs}h ${mins % 60}m`;
  }

  function setStep(stepNum) {
    state.step = stepNum;
    document.querySelectorAll(".step-view").forEach((view, idx) => {
      view.classList.toggle("active", idx + 1 === stepNum);
    });
    document.querySelectorAll("[data-step-pill]").forEach((pill) => {
      const n = Number(pill.dataset.stepPill);
      pill.classList.toggle("active", n === stepNum);
      pill.classList.toggle("done", n < stepNum);
    });
  }

  function syncP2pToggles(enabled) {
    state.p2pEnabled = Boolean(enabled);
    els.toggleP2p.checked = state.p2pEnabled;
    els.toggleP2pConfirm.checked = state.p2pEnabled;
  }

  function renderPresets() {
    if (!state.catalog) return;
    els.presetGrid.replaceChildren();
    for (const preset of state.catalog.imager_presets) {
      const selected =
        state.selection &&
        (state.selection.preset_id === preset.key ||
          state.selection.preset_id === preset.catalog_preset_id);

      const card = el("button", `preset-card${selected ? " selected" : ""}`);
      card.type = "button";
      card.setAttribute("role", "radio");
      card.setAttribute("aria-checked", String(Boolean(selected)));

      const top = el("div", "preset-top");
      top.append(
        el("div", "preset-title", preset.title),
        el("div", "preset-subtitle", preset.subtitle),
        el("p", "preset-desc", preset.description)
      );

      const foot = el("div", "preset-foot");
      foot.appendChild(el("span", "preset-size", formatBytes(preset.estimate.total_required_bytes)));

      const fitLabel = preset.estimate.fits_with_headroom
        ? `Fits ${preset.recommended_drive_gb >= 1000 ? "1 TB" : `${preset.recommended_drive_gb} GB`}`
        : "Tight fit";
      foot.appendChild(
        el("span", `badge ${preset.estimate.fits_with_headroom ? "badge-ok" : "badge-warn"}`, fitLabel)
      );

      card.append(top, foot);
      card.addEventListener("click", async () => {
        state.selection = structuredClone(preset.default_selection);
        renderPresets();
        await refreshEstimate();
      });
      els.presetGrid.appendChild(card);
    }
  }

  async function refreshEstimate() {
    if (!state.selection) return;
    const drive = getSelectedDrive();
    const driveCapacityBytes = drive ? drive.capacity_bytes : null;
    try {
      state.estimate = await invokeBackend("estimate_vault", {
        selection: state.selection,
        driveCapacityBytes,
      });
      renderSummaryStrip();
      renderCapacityBanner();
      if (!els.modalCustomize.classList.contains("hidden")) {
        els.sheetSizeSummary.textContent = `Total: ${formatBytes(state.estimate.total_required_bytes)} (incl. ${formatGiB(state.estimate.perg_data_bytes)} personal data)`;
      }
    } catch (err) {
      els.summarySize.textContent = `Estimate error: ${err}`;
    }
  }

  function renderSummaryStrip() {
    if (!state.estimate) return;
    const est = state.estimate;
    els.summarySize.textContent =
      `Est. ${formatBytes(est.total_required_bytes)} · ${est.pack_count} packs · ${formatGiB(est.perg_data_bytes)} data`;
    if (!est.fits_drive) {
      els.summaryFit.className = "badge badge-danger";
      els.summaryFit.textContent = `Needs ${formatBytes(-est.remaining_bytes)} more`;
    } else if (!est.fits_with_headroom) {
      els.summaryFit.className = "badge badge-warn";
      els.summaryFit.textContent = "Low headroom";
    } else {
      els.summaryFit.className = "badge badge-ok";
      els.summaryFit.textContent = `${formatBytes(est.remaining_bytes)} free`;
    }
  }

  function getSelectedDrive() {
    return state.drives.find((d) => d.id === state.selectedDriveId) || null;
  }

  async function refreshDrives() {
    try {
      state.drives = await invokeBackend("list_drives");
      if (state.selectedDriveId && !state.drives.some((d) => d.id === state.selectedDriveId)) {
        state.selectedDriveId = null;
      }
      renderDrives();
      await refreshEstimate();
    } catch (err) {
      const box = el("div", "empty-state");
      box.append(
        el("strong", "", "Unable to read USB drives"),
        el("span", "", String(err))
      );
      els.driveList.replaceChildren(box);
      els.btnStep2Next.disabled = true;
    }
  }

  function renderDrives() {
    els.driveList.replaceChildren();
    if (!state.drives.length) {
      const empty = el("div", "empty-state");
      empty.append(
        el("strong", "", "No removable USB drives detected"),
        el("span", "", "Plug in a 256 GB, 512 GB, or 1 TB USB drive and click Refresh.")
      );
      els.driveList.appendChild(empty);
      els.btnStep2Next.disabled = true;
      return;
    }

    for (const drive of state.drives) {
      const selected = drive.id === state.selectedDriveId;
      const row = el("button", `drive-row${selected ? " selected" : ""}`);
      row.type = "button";
      row.setAttribute("role", "option");
      row.setAttribute("aria-selected", String(selected));

      const info = el("div", "drive-info");
      info.append(
        el("span", "drive-name", drive.name),
        el("span", "drive-meta", `${formatBytes(drive.capacity_bytes)} · ${drive.bus_type}`)
      );

      const badges = el("div", "drive-badges");
      if (drive.has_pergamon_partition) {
        badges.appendChild(el("span", "badge badge-ok", "Existing Pergamon stick"));
      }
      badges.appendChild(el("span", "badge badge-neutral", formatBytes(drive.capacity_bytes)));

      row.append(info, badges);
      row.addEventListener("click", async () => {
        state.selectedDriveId = drive.id;
        renderDrives();
        await refreshEstimate();
      });
      els.driveList.appendChild(row);
    }
  }

  function renderCapacityBanner() {
    const drive = getSelectedDrive();
    if (!drive || !state.estimate) {
      els.capacityBanner.className = "banner hidden";
      els.btnStep2Next.disabled = true;
      return;
    }

    const est = state.estimate;
    if (!est.fits_drive) {
      els.capacityBanner.className = "banner danger";
      els.capacityBannerText.textContent =
        `${drive.name} (${formatBytes(drive.capacity_bytes)}) is too small for this vault (${formatBytes(est.total_required_bytes)} required). Choose a larger drive or customize your vault.`;
      els.btnStep2Next.disabled = true;
    } else if (!est.fits_with_headroom) {
      els.capacityBanner.className = "banner warn";
      els.capacityBannerText.textContent =
        `Fits on ${drive.name}, with ${formatBytes(est.remaining_bytes)} remaining (tight headroom for future local notes).`;
      els.btnStep2Next.disabled = false;
    } else {
      els.capacityBanner.className = "banner ok";
      els.capacityBannerText.textContent =
        `Ready: ${formatBytes(est.total_required_bytes)} fits on ${drive.name} with ${formatBytes(est.remaining_bytes)} free (includes ${formatGiB(est.perg_data_bytes)} personal data space).`;
      els.btnStep2Next.disabled = false;
    }
  }

  function buildCheckRow({ type, name, checked, disabled, title, subtitle, sizeLabel, onChange }) {
    const row = el("label", "check-row");
    const left = el("span", "check-left");

    const input = document.createElement("input");
    input.type = type;
    if (name) input.name = name;
    input.checked = Boolean(checked);
    input.disabled = Boolean(disabled);
    if (onChange) input.addEventListener("change", onChange);

    const textWrap = document.createElement("span");
    textWrap.append(
      el("div", "check-title", title),
      el("div", "check-sub", subtitle)
    );

    left.append(input, textWrap);
    row.append(left, el("span", "check-size", sizeLabel));
    return row;
  }

  function renderCustomizeModal() {
    if (!state.catalog || !state.selection) return;
    const tier = state.selection.media_tier;

    // Regions tab
    const regionsEl = document.getElementById("tab-regions");
    regionsEl.replaceChildren();
    for (const region of state.catalog.regions) {
      regionsEl.appendChild(
        buildCheckRow({
          type: "checkbox",
          checked: state.selection.regions.includes(region.id),
          title: region.name,
          subtitle: region.detail,
          sizeLabel: formatBytes(region.size_bytes),
          onChange: async (e) => {
            if (e.target.checked) {
              if (!state.selection.regions.includes(region.id)) state.selection.regions.push(region.id);
            } else {
              state.selection.regions = state.selection.regions.filter((r) => r !== region.id);
            }
            await refreshEstimate();
          },
        })
      );
    }

    // Languages tab
    const langsEl = document.getElementById("tab-languages");
    langsEl.replaceChildren();
    for (const lang of state.catalog.languages) {
      const sizeBytes = lang.pack ? lang.pack.sizes_bytes[tier] || 0 : 0;
      langsEl.appendChild(
        buildCheckRow({
          type: "checkbox",
          checked: lang.included_in_base || state.selection.languages.includes(lang.code),
          disabled: lang.included_in_base,
          title: `${lang.name} (${lang.native})`,
          subtitle: lang.included_in_base ? "Included in base vault" : "Additional offline language pack",
          sizeLabel: lang.included_in_base ? "Included" : formatBytes(sizeBytes),
          onChange: lang.included_in_base
            ? null
            : async (e) => {
                if (e.target.checked) {
                  if (!state.selection.languages.includes(lang.code)) state.selection.languages.push(lang.code);
                } else {
                  state.selection.languages = state.selection.languages.filter((l) => l !== lang.code);
                }
                await refreshEstimate();
              },
        })
      );
    }

    // Knowledge Packs tab
    const packsEl = document.getElementById("tab-packs");
    packsEl.replaceChildren();
    for (const pillar of state.catalog.pillars) {
      const group = el("div", "pillar-group");
      group.appendChild(el("div", "pillar-heading", `${pillar.id}. ${pillar.title}`));
      for (const pack of pillar.packs) {
        const sizeBytes = pack.sizes_bytes[tier] || 0;
        group.appendChild(
          buildCheckRow({
            type: "checkbox",
            checked: state.selection.pack_ids.includes(pack.id),
            title: pack.title,
            subtitle: pack.essential ? "Essential pillar pack" : "Optional pack",
            sizeLabel: formatBytes(sizeBytes),
            onChange: async (e) => {
              if (e.target.checked) {
                if (!state.selection.pack_ids.includes(pack.id)) state.selection.pack_ids.push(pack.id);
              } else {
                state.selection.pack_ids = state.selection.pack_ids.filter((id) => id !== pack.id);
              }
              await refreshEstimate();
            },
          })
        );
      }
      packsEl.appendChild(group);
    }

    // Keeper AI tab
    const keeperEl = document.getElementById("tab-keeper");
    keeperEl.replaceChildren();
    for (const model of state.catalog.keeper_models) {
      keeperEl.appendChild(
        buildCheckRow({
          type: "radio",
          name: "keeper-model",
          checked: state.selection.keeper_model_id === model.id,
          title: model.name,
          subtitle: `${model.tier_label} · ${model.ram_label}`,
          sizeLabel: model.size_bytes ? formatBytes(model.size_bytes) : "0 B",
          onChange: async () => {
            state.selection.keeper_model_id = model.id;
            await refreshEstimate();
          },
        })
      );
    }
  }

  function updateProgressView(ev) {
    const phases = ["os_download", "flashing", "packs", "done"];
    const currentIdx = phases.indexOf(ev.phase === "verifying" ? "packs" : ev.phase);
    document.querySelectorAll(".phase-item").forEach((item, idx) => {
      item.classList.toggle("done", currentIdx > idx || ev.phase === "done");
      item.classList.toggle("active", currentIdx === idx && ev.phase !== "done");
    });

    const pct = ev.total_bytes > 0 ? Math.min(100, Math.round((ev.completed_bytes / ev.total_bytes) * 100)) : 0;
    els.progressItemName.textContent = ev.current_item || ev.message || "Working…";
    els.progressPercent.textContent = `${pct}%`;
    els.progressBarFill.style.width = `${pct}%`;
    els.progressBarTrack.setAttribute("aria-valuenow", String(pct));
    els.progressBytes.textContent = `${formatBytes(ev.completed_bytes)} / ${formatBytes(ev.total_bytes)}`;
    els.progressSpeed.textContent = ev.speed_bps > 0 ? `${formatBytes(ev.speed_bps)}/s` : "—";
    els.progressEta.textContent = formatEta(ev.eta_secs);

    if (ev.phase === "error") {
      els.progressTitle.textContent = "Vault creation stopped";
      els.progressSubtitle.textContent = "Review the message below, then go back to retry or adjust settings.";
      els.progressErrorBanner.textContent = ev.message || "An unexpected error occurred.";
      els.progressErrorBanner.classList.remove("hidden");
    } else if (ev.phase === "paused") {
      els.progressTitle.textContent = "Download paused";
      els.progressSubtitle.textContent = "Your progress is saved on the USB drive. Resume whenever you are ready.";
      els.progressErrorBanner.classList.add("hidden");
    } else {
      els.progressTitle.textContent = "Creating your Pergamon vault";
      els.progressSubtitle.textContent = "Packs stream directly to the USB drive and are verified before completion.";
      els.progressErrorBanner.classList.add("hidden");
    }

    if (ev.message) {
      els.progressLog.textContent = `[${ev.phase}] ${ev.message}`;
    }

    if (ev.phase === "done") {
      els.progressPanel.classList.add("hidden");
      els.donePanel.classList.remove("hidden");
    } else {
      els.progressPanel.classList.remove("hidden");
      els.donePanel.classList.add("hidden");
    }
  }

  function showSecondaryModal(title, message) {
    els.secondaryTitle.textContent = title;
    const p = el("p", "", message);
    els.secondaryBody.replaceChildren(p);
    els.modalSecondary.classList.remove("hidden");
  }

  function closeOpenModals() {
    els.modalCustomize.classList.add("hidden");
    els.modalConfirm.classList.add("hidden");
    els.modalSecondary.classList.add("hidden");
  }

  function bindEvents() {
    // Suppress browser context menu on non-input chrome
    document.addEventListener("contextmenu", (e) => {
      if (e.target.tagName !== "INPUT" && e.target.tagName !== "TEXTAREA") {
        e.preventDefault();
      }
    });

    // Escape dismisses any open modal dialog
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        closeOpenModals();
      }
    });

    els.btnStep1Next.addEventListener("click", async () => {
      setStep(2);
      await refreshDrives();
    });

    els.btnStep2Back.addEventListener("click", () => setStep(1));
    els.btnRefreshDrives.addEventListener("click", () => refreshDrives());

    els.btnStep2Next.addEventListener("click", () => {
      const drive = getSelectedDrive();
      if (!drive) return;
      els.confirmDriveName.textContent = drive.name;
      els.confirmDriveSize.textContent = formatBytes(drive.capacity_bytes);
      els.toggleP2pConfirm.checked = state.p2pEnabled;
      els.modalConfirm.classList.remove("hidden");
    });

    document.getElementById("btn-close-confirm").addEventListener("click", () => {
      els.modalConfirm.classList.add("hidden");
    });
    document.getElementById("btn-cancel-confirm").addEventListener("click", () => {
      els.modalConfirm.classList.add("hidden");
    });

    els.toggleP2pConfirm.addEventListener("change", (e) => {
      syncP2pToggles(e.target.checked);
    });

    document.getElementById("btn-confirm-erase").addEventListener("click", async () => {
      const drive = getSelectedDrive();
      if (!drive) return;
      els.modalConfirm.classList.add("hidden");
      state.paused = false;
      els.btnPauseResume.textContent = "Pause";
      setStep(3);
      updateProgressView({
        phase: "os_download",
        current_item: "Preparing Pergamon Live OS…",
        completed_bytes: 0,
        total_bytes: state.estimate ? state.estimate.content_bytes : 0,
        speed_bps: 0,
        eta_secs: null,
        message: `Starting vault creation on ${drive.name}…`,
      });
      try {
        await invokeBackend("start_create_vault", {
          request: {
            selection: state.selection,
            drive_id: drive.id,
            drive_capacity_bytes: drive.capacity_bytes,
            enable_p2p: state.p2pEnabled,
            existing_mount_path: drive.mount_points[0] || null,
          },
        });
      } catch (err) {
        updateProgressView({
          phase: "error",
          current_item: "Action stopped",
          completed_bytes: 0,
          total_bytes: state.estimate ? state.estimate.content_bytes : 0,
          speed_bps: 0,
          eta_secs: null,
          message: String(err),
        });
      }
    });

    // Customize modal
    els.btnCustomize.addEventListener("click", async () => {
      renderCustomizeModal();
      els.modalCustomize.classList.remove("hidden");
      await refreshEstimate();
    });

    const closeCustomize = () => els.modalCustomize.classList.add("hidden");
    document.getElementById("btn-close-customize").addEventListener("click", closeCustomize);
    document.getElementById("btn-save-customize").addEventListener("click", closeCustomize);

    document.getElementById("btn-reset-preset").addEventListener("click", async () => {
      if (!state.catalog || !state.selection) return;
      const preset = state.catalog.imager_presets.find(
        (p) => p.key === state.selection.preset_id || p.catalog_preset_id === state.selection.preset_id
      );
      if (preset) {
        state.selection = structuredClone(preset.default_selection);
        renderCustomizeModal();
        await refreshEstimate();
      }
    });

    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.tab;
        document.querySelectorAll(".tab-btn").forEach((b) => {
          const isActive = b === btn;
          b.classList.toggle("active", isActive);
          b.setAttribute("aria-selected", String(isActive));
        });
        document.querySelectorAll(".tab-panel").forEach((p) => {
          p.classList.toggle("active", p.id === `tab-${target}`);
        });
      });
    });

    // Vault code apply
    els.btnApplyCode.addEventListener("click", async () => {
      const code = els.vaultCodeInput.value.trim();
      if (!code) return;
      try {
        const decoded = await invokeBackend("decode_vault_code", { input: code });
        state.selection = decoded;
        renderPresets();
        await refreshEstimate();
        els.vaultCodeFeedback.className = "inline-feedback ok";
        els.vaultCodeFeedback.textContent = `Applied vault code (${decoded.preset_id} preset).`;
      } catch (err) {
        els.vaultCodeFeedback.className = "inline-feedback error";
        els.vaultCodeFeedback.textContent = String(err);
      }
    });

    // Secondary actions
    els.btnCloneStick.addEventListener("click", () => {
      showSecondaryModal(
        "Clone an existing stick (Offline)",
        "Plug in your existing Pergamon USB stick alongside a blank USB drive of equal or larger capacity. Offline stick-to-stick cloning copies all verified packs with zero internet access."
      );
    });

    els.btnUpdateStick.addEventListener("click", () => {
      showSecondaryModal(
        "Update packs on an existing stick",
        "Insert your existing Pergamon USB stick and proceed to Choose Drive. Existing verified packs will be preserved and only missing or updated packs will be downloaded."
      );
    });

    const closeSecondary = () => els.modalSecondary.classList.add("hidden");
    document.getElementById("btn-close-secondary").addEventListener("click", closeSecondary);
    document.getElementById("btn-secondary-ok").addEventListener("click", closeSecondary);

    // Step 3 controls
    els.toggleP2p.addEventListener("change", async (e) => {
      syncP2pToggles(e.target.checked);
      try {
        await invokeBackend("set_p2p_enabled", { enabled: state.p2pEnabled });
      } catch (err) {
        console.error("Failed to update P2P toggle:", err);
      }
    });

    els.btnPauseResume.addEventListener("click", async () => {
      state.paused = !state.paused;
      els.btnPauseResume.textContent = state.paused ? "Resume" : "Pause";
      await invokeBackend(state.paused ? "pause_download" : "resume_download");
    });

    els.btnCancelOp.addEventListener("click", async () => {
      await invokeBackend("cancel_operation");
      setStep(2);
    });

    els.btnStartOver.addEventListener("click", () => {
      setStep(1);
    });
  }

  async function init() {
    bindEvents();

    if (isTauri && window.__TAURI__.event) {
      window.__TAURI__.event.listen("imager://progress", (event) => {
        if (event && event.payload) {
          updateProgressView(event.payload);
        }
      });
    }

    state.catalog = await invokeBackend("list_catalog");
    if (state.catalog.imager_presets.length > 0) {
      state.selection = structuredClone(state.catalog.imager_presets[0].default_selection);
    }
    renderPresets();
    await refreshEstimate();
  }

  init().catch((err) => {
    console.error("Failed to initialize Pergamon Imager UI:", err);
  });
})();
