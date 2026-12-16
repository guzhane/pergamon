(function () {
  "use strict";

  var root = document.getElementById("book-reader-root");
  if (!root) return;

  var packId = root.getAttribute("data-pack-id") || "";
  var slug = root.getAttribute("data-slug") || "";
  var isBookMode = root.getAttribute("data-book-mode") === "1";
  var hasPages = root.getAttribute("data-has-pages") === "1";
  var section = parseInt(root.getAttribute("data-page") || "1", 10) || 1;
  var totalSections = parseInt(root.getAttribute("data-total-pages") || "1", 10) || 1;
  var explicitPage = root.getAttribute("data-explicit-page") === "1";
  var serverResumed = root.getAttribute("data-server-resumed") === "1";
  var prevSectionHref = root.getAttribute("data-prev-href") || "";
  var nextSectionHref = root.getAttribute("data-next-href") || "";

  var posKey = "pergamon_book_pos:" + packId + ":" + slug;
  var prefsKey = "pergamon_reader_prefs";
  var urlParams = new URLSearchParams(window.location.search);
  var startAtEnd = urlParams.get("end") === "1";
  var requestedSubPage = parseInt(urlParams.get("sp") || "", 10);

  // 1. Auto-resume saved section + screen page from localStorage
  if (isBookMode && hasPages && packId && slug) {
    try {
      if (!explicitPage && !serverResumed) {
        var raw = localStorage.getItem(posKey);
        if (raw) {
          var saved = JSON.parse(raw);
          var savedSec = parseInt(saved && saved.section, 10) || parseInt(saved && saved.page, 10) || 1;
          var savedSub = parseInt(saved && saved.subPage, 10) || 0;
          if ((savedSec > 1 || savedSub > 0) && savedSec <= totalSections) {
            var baseUrl = "/read/" + encodeURIComponent(packId) + "/" + encodeURIComponent(slug);
            window.location.replace(baseUrl + "?p=" + savedSec + "&sp=" + savedSub + "&resumed=1");
            return;
          }
        }
      }
    } catch (_) {}
  }

  // 2. Reader typography preferences
  var sheet = document.querySelector(".reader-sheet");
  var prose = document.querySelector(".prose");
  var viewport = document.getElementById("kindle-viewport");
  var columns = document.getElementById("kindle-columns");
  var prevBtn = document.getElementById("kindle-prev-btn");
  var nextBtn = document.getElementById("kindle-next-btn");
  var mobilePrevBtn = document.getElementById("kindle-mobile-prev");
  var mobileNextBtn = document.getElementById("kindle-mobile-next");
  var subpageLabel = document.getElementById("kindle-subpage-label");
  var percentLabel = document.getElementById("kindle-percent-label");
  var progressEl = document.getElementById("kindle-progress");

  var scales = [0.9, 1.0, 1.12, 1.25, 1.4];
  var widths = ["narrow", "medium", "wide"];
  var prefs = { scaleIdx: 1, widthIdx: 1 };

  try {
    var rawPrefs = localStorage.getItem(prefsKey);
    if (rawPrefs) {
      var parsed = JSON.parse(rawPrefs);
      if (typeof parsed.scaleIdx === "number" && parsed.scaleIdx >= 0 && parsed.scaleIdx < scales.length) {
        prefs.scaleIdx = parsed.scaleIdx;
      }
      if (typeof parsed.widthIdx === "number" && parsed.widthIdx >= 0 && parsed.widthIdx < widths.length) {
        prefs.widthIdx = parsed.widthIdx;
      }
    }
  } catch (_) {}

  function savePrefs() {
    try {
      localStorage.setItem(prefsKey, JSON.stringify(prefs));
    } catch (_) {}
  }

  // 3. Pixel-exact CSS multi-column pagination (zero inner scrollbars!)
  var COL_GAP = 48;
  var subPage = 0;
  var totalSubPages = 1;
  var pageStride = 1;
  var initialized = false;

  function savePosition() {
    if (!isBookMode || !hasPages || !packId || !slug) return;
    try {
      var frac = (section - 1 + (subPage + 1) / Math.max(1, totalSubPages)) / Math.max(1, totalSections);
      var pct = Math.max(1, Math.min(100, Math.round(frac * 100)));
      localStorage.setItem(
        posKey,
        JSON.stringify({
          section: section,
          page: section,
          subPage: subPage,
          totalSections: totalSections,
          percent: pct,
          updatedAt: Date.now()
        })
      );
    } catch (_) {}
  }

  function updateNavAndMeta() {
    var canPrev = subPage > 0 || !!prevSectionHref;
    var canNext = subPage + 1 < totalSubPages || !!nextSectionHref;

    [prevBtn, mobilePrevBtn].forEach(function (el) {
      if (!el) return;
      el.classList.toggle("is-disabled", !canPrev);
      el.setAttribute("aria-disabled", canPrev ? "false" : "true");
    });
    [nextBtn, mobileNextBtn].forEach(function (el) {
      if (!el) return;
      el.classList.toggle("is-disabled", !canNext);
      el.setAttribute("aria-disabled", canNext ? "false" : "true");
    });

    if (subpageLabel) {
      subpageLabel.textContent = "Page " + (subPage + 1) + " of " + totalSubPages + " · ";
    }
    var frac = (section - 1 + (subPage + 1) / Math.max(1, totalSubPages)) / Math.max(1, totalSections);
    var pct = Math.max(1, Math.min(100, Math.round(frac * 100)));
    if (percentLabel) {
      percentLabel.textContent = pct + "%";
    }
    if (progressEl) {
      progressEl.value = pct;
    }
    savePosition();
  }

  function layoutColumns(preserveRatio) {
    if (!isBookMode || !viewport || !columns) return;
    var w = viewport.clientWidth;
    var h = viewport.clientHeight;
    if (w < 40 || h < 40) return;

    var prevRatio = preserveRatio && totalSubPages > 1 ? subPage / (totalSubPages - 1) : null;

    columns.style.transition = "none";
    columns.style.transform = "translateX(0px)";
    columns.style.columnWidth = w + "px";
    columns.style.columnGap = COL_GAP + "px";
    columns.style.width = w + "px";
    columns.style.height = h + "px";

    pageStride = w + COL_GAP;
    var scrollW = columns.scrollWidth;
    totalSubPages = Math.max(1, Math.round((scrollW + COL_GAP) / pageStride));

    if (!initialized) {
      initialized = true;
      if (startAtEnd) {
        subPage = totalSubPages - 1;
      } else if (!isNaN(requestedSubPage) && requestedSubPage >= 0) {
        subPage = Math.min(requestedSubPage, totalSubPages - 1);
      } else if (window.location.hash) {
        var targetId = window.location.hash.slice(1);
        var anchor = document.getElementById(targetId);
        if (anchor) {
          var anchorLeft = anchor.getBoundingClientRect().left - viewport.getBoundingClientRect().left;
          subPage = Math.max(0, Math.min(totalSubPages - 1, Math.floor(anchorLeft / pageStride)));
        }
      }
    } else if (prevRatio !== null) {
      subPage = Math.max(0, Math.min(totalSubPages - 1, Math.round(prevRatio * (totalSubPages - 1))));
    } else {
      subPage = Math.max(0, Math.min(totalSubPages - 1, subPage));
    }

    columns.style.transform = "translateX(" + (-subPage * pageStride) + "px)";
    // Re-enable smooth slide transition after layout settles
    requestAnimationFrame(function () {
      columns.style.transition = "";
    });
    updateNavAndMeta();
  }

  function goNext() {
    if (!isBookMode || !hasPages) return;
    if (subPage + 1 < totalSubPages) {
      subPage += 1;
      columns.style.transform = "translateX(" + (-subPage * pageStride) + "px)";
      updateNavAndMeta();
    } else if (nextSectionHref) {
      window.location.href = nextSectionHref;
    }
  }

  function goPrev() {
    if (!isBookMode || !hasPages) return;
    if (subPage > 0) {
      subPage -= 1;
      columns.style.transform = "translateX(" + (-subPage * pageStride) + "px)";
      updateNavAndMeta();
    } else if (prevSectionHref) {
      var sep = prevSectionHref.indexOf("?") >= 0 ? "&" : "?";
      window.location.href = prevSectionHref + sep + "end=1";
    }
  }

  var fontDecBtn = document.getElementById("reader-font-dec");
  var fontIncBtn = document.getElementById("reader-font-inc");
  var widthBtn = document.getElementById("reader-width-btn");

  function applyPrefs(preserveRatio) {
    if (prose) {
      prose.style.fontSize = scales[prefs.scaleIdx] + "rem";
    }
    if (sheet) {
      sheet.classList.remove("measure-narrow", "measure-medium", "measure-wide");
      sheet.classList.add("measure-" + widths[prefs.widthIdx]);
    }
    if (widthBtn) {
      var labels = ["Narrow", "Medium", "Wide"];
      widthBtn.textContent = "Width: " + labels[prefs.widthIdx];
    }
    layoutColumns(!!preserveRatio);
  }

  applyPrefs(false);

  if (typeof ResizeObserver !== "undefined" && viewport) {
    var ro = new ResizeObserver(function () {
      layoutColumns(true);
    });
    ro.observe(viewport);
  } else {
    window.addEventListener("resize", function () {
      layoutColumns(true);
    });
  }

  if (fontDecBtn) {
    fontDecBtn.addEventListener("click", function () {
      if (prefs.scaleIdx > 0) {
        prefs.scaleIdx -= 1;
        applyPrefs(true);
        savePrefs();
      }
    });
  }
  if (fontIncBtn) {
    fontIncBtn.addEventListener("click", function () {
      if (prefs.scaleIdx < scales.length - 1) {
        prefs.scaleIdx += 1;
        applyPrefs(true);
        savePrefs();
      }
    });
  }
  if (widthBtn) {
    widthBtn.addEventListener("click", function () {
      prefs.widthIdx = (prefs.widthIdx + 1) % widths.length;
      applyPrefs(true);
      savePrefs();
    });
  }

  [prevBtn, mobilePrevBtn].forEach(function (el) {
    if (!el) return;
    el.addEventListener("click", function (e) {
      e.preventDefault();
      goPrev();
    });
  });
  [nextBtn, mobileNextBtn].forEach(function (el) {
    if (!el) return;
    el.addEventListener("click", function (e) {
      e.preventDefault();
      goNext();
    });
  });

  // 4. Keyboard navigation
  document.addEventListener("keydown", function (e) {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    var tag = (e.target && e.target.tagName) ? e.target.tagName.toUpperCase() : "";
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || (e.target && e.target.isContentEditable)) {
      return;
    }

    if (e.key === "Escape") {
      document.querySelectorAll("details.kindle-menu[open]").forEach(function (d) {
        d.removeAttribute("open");
      });
      return;
    }

    if (!isBookMode || !hasPages) return;

    if (e.key === "ArrowRight" || e.key === "j" || e.key === "PageDown" || e.key === " ") {
      e.preventDefault();
      goNext();
    } else if (e.key === "ArrowLeft" || e.key === "k" || e.key === "PageUp") {
      e.preventDefault();
      goPrev();
    }
  });

  // 5. Touch swipe navigation
  if (isBookMode && hasPages && sheet) {
    var startX = 0;
    var startY = 0;
    sheet.addEventListener("touchstart", function (e) {
      if (e.touches.length === 1) {
        startX = e.touches[0].clientX;
        startY = e.touches[0].clientY;
      }
    }, { passive: true });

    sheet.addEventListener("touchend", function (e) {
      if (e.changedTouches.length !== 1) return;
      var dx = e.changedTouches[0].clientX - startX;
      var dy = e.changedTouches[0].clientY - startY;
      if (Math.abs(dx) > 55 && Math.abs(dx) > Math.abs(dy) * 2) {
        if (dx < 0) {
          goNext();
        } else {
          goPrev();
        }
      }
    }, { passive: true });
  }
})();
