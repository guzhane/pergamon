(function () {
  "use strict";

  var wrap = document.getElementById("maps-viewport");
  var svg = document.getElementById("offline-map-svg");
  var mapContainer = document.getElementById("offline-map-gl");
  var centerOut = document.getElementById("map-center-readout");
  var cursorOut = document.getElementById("map-cursor-readout");
  var jumpLatEl = document.getElementById("jump-lat");
  var jumpLonEl = document.getElementById("jump-lon");
  var jumpZEl = document.getElementById("jump-z");
  if (!wrap || !svg) return;

  var PLOT_X = 52;
  var PLOT_Y = 24;
  var PLOT_W = 720;
  var PLOT_H = 396;

  var minLon = parseFloat(wrap.getAttribute("data-min-lon") || "-180");
  var maxLon = parseFloat(wrap.getAttribute("data-max-lon") || "180");
  var minLat = parseFloat(wrap.getAttribute("data-min-lat") || "-85");
  var maxLat = parseFloat(wrap.getAttribute("data-max-lat") || "85");
  var initCenterLat = parseFloat(wrap.getAttribute("data-center-lat") || "0");
  var initCenterLon = parseFloat(wrap.getAttribute("data-center-lon") || "0");
  var initZoom = parseInt(wrap.getAttribute("data-zoom") || "2", 10);
  var query = wrap.getAttribute("data-query") || "";

  function clamp(v, lo, hi) {
    return Math.max(lo, Math.min(hi, v));
  }

  function isSafeRelativeHref(href) {
    return typeof href === "string" &&
      href.length > 1 &&
      href.charAt(0) === "/" &&
      href.charAt(1) !== "/";
  }

  function normalizeWheelDelta(ev) {
    var dy = ev.deltaY || 0;
    if (ev.deltaMode === 1) dy *= 16;
    else if (ev.deltaMode === 2) dy *= 240;
    return clamp(dy, -120, 120);
  }

  // Baseline SVG fallback interactions (used when no PMTiles archive is mounted or JS map libs fail).
  function clientToSvgLatLon(clientX, clientY) {
    var rect = svg.getBoundingClientRect();
    if (!rect.width || !rect.height) return null;
    var sx = ((clientX - rect.left) / rect.width) * 800;
    var sy = ((clientY - rect.top) / rect.height) * 460;
    if (sx < PLOT_X || sx > PLOT_X + PLOT_W || sy < PLOT_Y || sy > PLOT_Y + PLOT_H) return null;
    var fx = (sx - PLOT_X) / PLOT_W;
    var fy = (sy - PLOT_Y) / PLOT_H;
    return {
      lat: clamp(maxLat - fy * (maxLat - minLat), -90, 90),
      lon: clamp(minLon + fx * (maxLon - minLon), -180, 180)
    };
  }

  function navigateTo(lat, lon, z) {
    var params = new URLSearchParams();
    if (query) params.set("q", query);
    params.set("lat", clamp(lat, -90, 90).toFixed(5));
    params.set("lon", clamp(lon, -180, 180).toFixed(5));
    params.set("z", String(clamp(Math.round(z), 0, 18)));
    window.location.href = "/maps?" + params.toString();
  }

  var svgDragging = false;
  var svgMoved = false;
  var svgStartX = 0;
  var svgStartY = 0;
  var svgWheelAccum = 0;

  svg.addEventListener("pointermove", function (ev) {
    var pt = clientToSvgLatLon(ev.clientX, ev.clientY);
    if (pt && cursorOut) {
      cursorOut.textContent = "Cursor: " + pt.lat.toFixed(5) + ", " + pt.lon.toFixed(5);
    }
    if (svgDragging && Math.hypot(ev.clientX - svgStartX, ev.clientY - svgStartY) > 6) {
      svgMoved = true;
      svg.style.cursor = "grabbing";
    }
  });

  svg.addEventListener("pointerdown", function (ev) {
    if (ev.button !== 0) return;
    if (ev.target && ev.target.closest && ev.target.closest("a.pin-link")) return;
    svgDragging = true;
    svgMoved = false;
    svgStartX = ev.clientX;
    svgStartY = ev.clientY;
  });

  window.addEventListener("pointerup", function (ev) {
    if (!svgDragging) return;
    svgDragging = false;
    svg.style.cursor = "";
    if (!svgMoved) return;
    var rect = svg.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    var dxSvg = ((ev.clientX - svgStartX) / rect.width) * 800;
    var dySvg = ((ev.clientY - svgStartY) / rect.height) * 460;
    var dLon = -(dxSvg / PLOT_W) * (maxLon - minLon);
    var dLat = (dySvg / PLOT_H) * (maxLat - minLat);
    navigateTo(initCenterLat + dLat, initCenterLon + dLon, initZoom);
  });

  svg.addEventListener("wheel", function (ev) {
    ev.preventDefault();
    svgWheelAccum += normalizeWheelDelta(ev);
    if (Math.abs(svgWheelAccum) < 90) return;
    var dir = svgWheelAccum < 0 ? 1 : -1;
    svgWheelAccum = 0;
    var pt = clientToSvgLatLon(ev.clientX, ev.clientY);
    var nextZ = clamp(initZoom + dir, 0, 18);
    if (nextZ === initZoom) return;
    if (pt) navigateTo(pt.lat, pt.lon, nextZ);
    else navigateTo(initCenterLat, initCenterLon, nextZ);
  }, { passive: false });

  // ==========================================================================
  // Progressive Offline Map Loader:
  //   1. MapLibre GL JS (WebGL GPU hillshade + vector contours + 3D terrain)
  //   2. OpenLayers 2D Canvas (works on ALL browsers with WebGL disabled / E-Ink)
  //   3. Zero-JS inline SVG (always available)
  // ==========================================================================

  var archiveCards = Array.prototype.slice.call(
    document.querySelectorAll(".map-archive-card[data-tile-url]")
  );
  if (!archiveCards.length || !mapContainer) return;

  var archives = archiveCards.map(function (card) {
    var mapId = card.getAttribute("data-map-id") || "";
    var tileUrl = card.getAttribute("data-tile-url") || "";
    var tileType = (card.getAttribute("data-tile-type") || "").toLowerCase();
    var isVector = tileType.indexOf("mvt") !== -1 || tileType.indexOf("vector") !== -1;
    var isTerrain = !isVector && /(terrain|dem|elev|hillshade|mapterhorn)/i.test(mapId);
    return {
      card: card,
      mapId: mapId,
      tileUrl: tileUrl,
      isVector: isVector,
      isTerrain: isTerrain,
      minLon: parseFloat(card.getAttribute("data-min-lon") || "-180"),
      minLat: parseFloat(card.getAttribute("data-min-lat") || "-85"),
      maxLon: parseFloat(card.getAttribute("data-max-lon") || "180"),
      maxLat: parseFloat(card.getAttribute("data-max-lat") || "85"),
      minZoom: parseInt(card.getAttribute("data-min-zoom") || "0", 10),
      maxZoom: parseInt(card.getAttribute("data-max-zoom") || "14", 10)
    };
  });

  var vectorArchives = archives.filter(function (a) { return a.isVector; });
  vectorArchives.sort(function (a, b) { return b.maxZoom - a.maxZoom; });
  var nonTerrainArchives = archives.filter(function (a) { return !a.isTerrain; });
  nonTerrainArchives.sort(function (a, b) { return b.maxZoom - a.maxZoom; });
  var terrainArchives = archives.filter(function (a) { return a.isTerrain; });
  terrainArchives.sort(function (a, b) { return b.maxZoom - a.maxZoom; });

  var baseArchive = vectorArchives[0] || nonTerrainArchives[0] || null;
  var terrainArchive = terrainArchives[0] || null;
  if (!baseArchive && !terrainArchive) return;

  var allPins = Array.prototype.slice.call(
    svg.querySelectorAll("a.pin-link[data-lat][data-lon]")
  ).map(function (el) {
    var lat = parseFloat(el.getAttribute("data-lat") || "0");
    var lon = parseFloat(el.getAttribute("data-lon") || "0");
    if (!isFinite(lat) || !isFinite(lon)) return null;
    return {
      lat: lat,
      lon: lon,
      title: el.getAttribute("data-title") || "",
      href: el.getAttribute("href") || "",
      selected: el.getAttribute("data-selected") === "1" ? 1 : 0
    };
  }).filter(Boolean);

  // Only plot pins on the interactive map when searching or when a specific place is selected.
  var gazetteerPins = query
    ? allPins
    : allPins.filter(function (p) { return p.selected === 1; });

  function getPalette() {
    var eink = document.body.classList.contains("theme-eink");
    var dark = document.body.classList.contains("theme-dark");
    var white = document.body.classList.contains("theme-white");
    var archival = document.body.classList.contains("theme-light");
    if (eink) {
      return {
        mode: "eink",
        bg: "#FFFFFF",
        earth: "#FFFFFF",
        forest: "#F0F0F0",
        park: "#EBEBEB",
        urban: "#F5F5F5",
        water: "#DCDCDC",
        waterLine: "#444444",
        building: "#E2E2E2",
        buildingLine: "#888888",
        boundary: "#222222",
        highway: "#000000",
        majorRoad: "#222222",
        minorRoad: "#666666",
        path: "#444444",
        roadCasing: "#FFFFFF",
        contourMinor: "rgba(30,30,30,0.45)",
        contourIndex: "rgba(0,0,0,0.85)",
        contourText: "#000000",
        hillShadow: "#000000",
        hillHighlight: "#FFFFFF",
        hillAccent: "#444444",
        hillExag: 0.35,
        text: "#000000",
        textMuted: "#333333",
        halo: "#FFFFFF",
        pin: "#000000",
        pinSelected: "#000000"
      };
    }
    if (dark) {
      return {
        mode: "dark",
        bg: "#16191B",
        earth: "#1D211F",
        forest: "#223026",
        park: "#26362A",
        urban: "#252627",
        water: "#1A3244",
        waterLine: "#3B6B8C",
        building: "#2B2D2E",
        buildingLine: "#3C3F42",
        boundary: "#8B8175",
        highway: "#D68A3E",
        majorRoad: "#B87A4B",
        minorRoad: "#5F6366",
        path: "#8F7C66",
        roadCasing: "#181A1C",
        contourMinor: "rgba(214,176,132,0.28)",
        contourIndex: "rgba(232,194,146,0.58)",
        contourText: "#DFBC91",
        hillShadow: "#07090A",
        hillHighlight: "#545C50",
        hillAccent: "#1B1E1C",
        hillExag: 0.45,
        text: "#EDE8DF",
        textMuted: "#A8A095",
        halo: "rgba(17,22,20,0.88)",
        pin: "#A8C4B6",
        pinSelected: "#F5F1E8"
      };
    }
    if (white) {
      return {
        mode: "white",
        bg: "#F7F7F5",
        earth: "#FFFFFF",
        forest: "#DDEAE2",
        park: "#E4EFE8",
        urban: "#F2F1ED",
        water: "#C6DCEB",
        waterLine: "#6C97B3",
        building: "#ECEAE4",
        buildingLine: "#D0CCC2",
        boundary: "#7D786E",
        highway: "#C97D2E",
        majorRoad: "#DDA85E",
        minorRoad: "#FFFFFF",
        path: "#8B7458",
        roadCasing: "#C8C4BA",
        contourMinor: "rgba(95,88,76,0.28)",
        contourIndex: "rgba(62,58,50,0.62)",
        contourText: "#524D44",
        hillShadow: "#3B423D",
        hillHighlight: "#FFFFFF",
        hillAccent: "#6E685D",
        hillExag: 0.38,
        text: "#161512",
        textMuted: "#524D44",
        halo: "rgba(255,255,255,0.92)",
        pin: "#19382C",
        pinSelected: "#161512"
      };
    }
    return {
      mode: archival ? "light" : "forest",
      bg: archival ? "#EFEAE0" : "#EFEADE",
      earth: archival ? "#F5F1E6" : "#F5F1E8",
      forest: "#D6E3CA",
      park: "#DCE8D1",
      urban: "#EAE4D8",
      water: "#B5D2E3",
      waterLine: "#6C97B3",
      building: "#E4DDD0",
      buildingLine: "#C8BFB0",
      boundary: "#86776A",
      highway: "#D98A36",
      majorRoad: "#E2B26B",
      minorRoad: "#FFFFFF",
      path: "#9C7B5C",
      roadCasing: "#C4B7A4",
      contourMinor: "rgba(136,88,48,0.34)",
      contourIndex: "rgba(114,68,32,0.68)",
      contourText: "#734420",
      hillShadow: "#4A3C2C",
      hillHighlight: "#FFFDF7",
      hillAccent: "#8B7458",
      hillExag: 0.42,
      text: "#161512",
      textMuted: "#524D44",
      halo: "rgba(245,241,232,0.9)",
      pin: archival ? "#9A3B26" : "#19382C",
      pinSelected: "#161512"
    };
  }

  function loadCss(href) {
    if (document.querySelector('link[href="' + href + '"]')) return;
    var link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = href;
    document.head.appendChild(link);
  }

  function loadScript(src) {
    return new Promise(function (resolve, reject) {
      var s = document.createElement("script");
      s.src = src;
      s.onload = resolve;
      s.onerror = function () { reject(new Error("Failed to load " + src)); };
      document.head.appendChild(s);
    });
  }

  function hasWebGLSupport() {
    try {
      var c = document.createElement("canvas");
      var gl = c.getContext("webgl2") || c.getContext("webgl");
      if (!gl) return false;
      var ext = gl.getExtension("WEBGL_lose_context");
      if (ext) ext.loseContext();
      return true;
    } catch (_err) {
      return false;
    }
  }

  function bindToolbar(id, fn) {
    var el = document.getElementById(id);
    if (!el) return;
    el.addEventListener("click", function (ev) {
      ev.preventDefault();
      fn();
    });
  }

  function updateReadouts(lat, lon, z) {
    if (centerOut) {
      centerOut.textContent = lat.toFixed(4) + ", " + lon.toFixed(4) + " · z" + z.toFixed(1);
    }
    if (jumpLatEl) jumpLatEl.value = lat.toFixed(5);
    if (jumpLonEl) jumpLonEl.value = lon.toFixed(5);
    if (jumpZEl) jumpZEl.value = String(Math.round(z));
  }

  function hideNoJsPanButtons() {
    var els = document.querySelectorAll(".maps-nojs-only");
    for (var i = 0; i < els.length; i++) {
      els[i].hidden = true;
    }
  }

  function setArchiveBadges(label) {
    archiveCards.forEach(function (card) {
      var badge = card.querySelector("[data-range-status]");
      if (badge) badge.textContent = label;
    });
  }

  // ==========================================================================
  // Engine 1: MapLibre GL JS (WebGL GPU)
  // ==========================================================================
  function startMapLibre() {
    loadCss("/maps/assets/maplibre-gl.css");
    return Promise.all([
      loadScript("/maps/assets/maplibre-gl.js"),
      loadScript("/maps/assets/pmtiles.js"),
      loadScript("/maps/assets/maplibre-contour.js")
    ]).then(function () {
      var origin = window.location.origin;
      var protocol = new pmtiles.Protocol();
      maplibregl.addProtocol("pmtiles", protocol.tile);

      var pal = getPalette();
      var sources = {};
      var layers = [
        { id: "bg", type: "background", paint: { "background-color": pal.bg } }
      ];

      if (baseArchive) {
        var baseTileTemplate = origin + "/maps/tiles/" + encodeURIComponent(baseArchive.mapId) + "/{z}/{x}/{y}";
        var baseBounds = [baseArchive.minLon, baseArchive.minLat, baseArchive.maxLon, baseArchive.maxLat];
        if (baseArchive.isVector) {
          sources.basemap = {
            type: "vector",
            tiles: [baseTileTemplate],
            bounds: baseBounds,
            minzoom: baseArchive.minZoom,
            maxzoom: baseArchive.maxZoom,
            attribution: "OpenStreetMap · Offline PMTiles"
          };
        } else {
          sources.basemap = {
            type: "raster",
            tiles: [baseTileTemplate],
            bounds: baseBounds,
            minzoom: baseArchive.minZoom,
            maxzoom: baseArchive.maxZoom,
            tileSize: 256
          };
        }
      }

      var topoLayerIds = [];
      if (terrainArchive && typeof mlcontour !== "undefined") {
        var terrainBounds = [terrainArchive.minLon, terrainArchive.minLat, terrainArchive.maxLon, terrainArchive.maxLat];
        var demSource = new mlcontour.DemSource({
          url: origin + "/maps/tiles/" + encodeURIComponent(terrainArchive.mapId) + "/{z}/{x}/{y}",
          encoding: "terrarium",
          maxzoom: terrainArchive.maxZoom,
          worker: true,
          cacheSize: 100,
          timeoutMs: 12000
        });
        demSource.setupMaplibre(maplibregl);

        sources.terrainDem = {
          type: "raster-dem",
          tiles: [demSource.sharedDemProtocolUrl],
          bounds: terrainBounds,
          encoding: "terrarium",
          tileSize: 512,
          minzoom: terrainArchive.minZoom,
          maxzoom: terrainArchive.maxZoom
        };
        sources.contours = {
          type: "vector",
          tiles: [
            demSource.contourProtocolUrl({
              multiplier: 1,
              overzoom: 1,
              thresholds: {
                5: [500, 2000],
                7: [200, 1000],
                9: [100, 500],
                11: [50, 250],
                13: [20, 100]
              },
              elevationKey: "ele",
              levelKey: "level",
              contourLayer: "contours"
            })
          ],
          bounds: terrainBounds,
          minzoom: 5,
          maxzoom: 15
        };
      }

      if (baseArchive && baseArchive.isVector) {
        layers.push(
          { id: "earth", type: "fill", source: "basemap", "source-layer": "earth", paint: { "fill-color": pal.earth } },
          {
            id: "landcover-forest", type: "fill", source: "basemap", "source-layer": "landcover",
            filter: ["in", ["get", "kind"], ["literal", ["forest", "wood", "grass", "scrub"]]],
            paint: { "fill-color": pal.forest, "fill-opacity": 0.65 }
          },
          {
            id: "landuse-parks", type: "fill", source: "basemap", "source-layer": "landuse",
            filter: ["in", ["get", "kind"], ["literal", ["park", "national_park", "nature_reserve", "forest", "wood", "meadow", "grass"]]],
            paint: { "fill-color": pal.park, "fill-opacity": 0.7 }
          },
          {
            id: "landuse-urban", type: "fill", source: "basemap", "source-layer": "landuse",
            filter: ["in", ["get", "kind"], ["literal", ["residential", "urban_area", "industrial", "commercial"]]],
            paint: { "fill-color": pal.urban, "fill-opacity": 0.65 }
          }
        );
      } else if (baseArchive) {
        layers.push({ id: "basemap-raster", type: "raster", source: "basemap" });
      }

      if (sources.contours) {
        layers.push(
          {
            id: "topo-contour-lines",
            type: "line",
            source: "contours",
            "source-layer": "contours",
            paint: {
              "line-color": ["case", [">", ["get", "level"], 0], pal.contourIndex, pal.contourMinor],
              "line-width": ["case", [">", ["get", "level"], 0], 1.1, 0.55]
            }
          },
          {
            id: "topo-contour-labels",
            type: "symbol",
            source: "contours",
            "source-layer": "contours",
            minzoom: 6,
            filter: [">", ["get", "level"], 0],
            layout: {
              "symbol-placement": "line",
              "symbol-spacing": 380,
              "text-field": ["concat", ["to-string", ["get", "ele"]], " m"],
              "text-font": ["Noto Sans Regular"],
              "text-size": 10,
              "text-padding": 8
            },
            paint: { "text-color": pal.contourText, "text-halo-color": pal.halo, "text-halo-width": 1.6 }
          }
        );
        topoLayerIds.push("topo-contour-lines", "topo-contour-labels");
      }

      if (baseArchive && baseArchive.isVector) {
        layers.push(
          {
            id: "water-fill", type: "fill", source: "basemap", "source-layer": "water",
            filter: ["==", ["geometry-type"], "Polygon"],
            paint: { "fill-color": pal.water }
          },
          {
            id: "water-lines", type: "line", source: "basemap", "source-layer": "water",
            filter: ["==", ["geometry-type"], "LineString"],
            paint: { "line-color": pal.waterLine, "line-width": ["interpolate", ["linear"], ["zoom"], 6, 0.6, 12, 1.8] }
          },
          {
            id: "buildings", type: "fill", source: "basemap", "source-layer": "buildings", minzoom: 12,
            paint: { "fill-color": pal.building, "fill-outline-color": pal.buildingLine }
          },
          {
            id: "boundaries-region", type: "line", source: "basemap", "source-layer": "boundaries",
            filter: ["!=", ["get", "kind"], "country"],
            paint: { "line-color": pal.boundary, "line-width": 0.9, "line-dasharray": [4, 3], "line-opacity": 0.7 }
          },
          {
            id: "boundaries-country", type: "line", source: "basemap", "source-layer": "boundaries",
            filter: ["==", ["get", "kind"], "country"],
            paint: { "line-color": pal.boundary, "line-width": ["interpolate", ["linear"], ["zoom"], 3, 1.0, 10, 2.2] }
          },
          {
            id: "roads-path", type: "line", source: "basemap", "source-layer": "roads", minzoom: 10,
            filter: ["==", ["get", "kind"], "path"],
            paint: { "line-color": pal.path, "line-width": 1.0, "line-dasharray": [3, 2] }
          },
          {
            id: "roads-rail", type: "line", source: "basemap", "source-layer": "roads", minzoom: 8,
            filter: ["==", ["get", "kind"], "rail"],
            paint: { "line-color": pal.boundary, "line-width": 1.1, "line-dasharray": [4, 4] }
          },
          {
            id: "roads-minor", type: "line", source: "basemap", "source-layer": "roads", minzoom: 10,
            filter: ["in", ["get", "kind"], ["literal", ["minor_road", "medium_road", "other"]]],
            paint: { "line-color": pal.minorRoad, "line-width": ["interpolate", ["linear"], ["zoom"], 10, 0.7, 15, 2.6] }
          },
          {
            id: "roads-major-casing", type: "line", source: "basemap", "source-layer": "roads",
            filter: ["in", ["get", "kind"], ["literal", ["major_road", "highway"]]],
            layout: { "line-cap": "round", "line-join": "round" },
            paint: {
              "line-color": pal.roadCasing,
              "line-width": ["interpolate", ["linear"], ["zoom"], 5, ["case", ["==", ["get", "kind"], "highway"], 1.8, 1.0], 12, ["case", ["==", ["get", "kind"], "highway"], 4.8, 3.2]]
            }
          },
          {
            id: "roads-major", type: "line", source: "basemap", "source-layer": "roads",
            filter: ["in", ["get", "kind"], ["literal", ["major_road", "highway"]]],
            layout: { "line-cap": "round", "line-join": "round" },
            paint: {
              "line-color": ["case", ["==", ["get", "kind"], "highway"], pal.highway, pal.majorRoad],
              "line-width": ["interpolate", ["linear"], ["zoom"], 5, ["case", ["==", ["get", "kind"], "highway"], 1.0, 0.5], 12, ["case", ["==", ["get", "kind"], "highway"], 3.2, 2.0]]
            }
          },
          {
            id: "pois-peaks", type: "symbol", source: "basemap", "source-layer": "pois", minzoom: 8,
            filter: ["in", ["get", "kind"], ["literal", ["peak", "volcano", "mountain_pass", "saddle"]]],
            layout: {
              "text-field": ["case", ["has", "elevation"], ["concat", "\u25B2 ", ["coalesce", ["get", "name:en"], ["get", "name"], ""], "\n", ["to-string", ["get", "elevation"]], " m"], ["concat", "\u25B2 ", ["coalesce", ["get", "name:en"], ["get", "name"], ""]]],
              "text-font": ["Noto Sans Medium"], "text-size": 10.5, "text-anchor": "center", "text-padding": 4
            },
            paint: { "text-color": pal.contourText, "text-halo-color": pal.halo, "text-halo-width": 1.6 }
          },
          {
            id: "places-towns", type: "symbol", source: "basemap", "source-layer": "places", minzoom: 7,
            filter: ["in", ["get", "kind"], ["literal", ["locality", "neighbourhood", "macrohood"]]],
            layout: {
              "text-field": ["coalesce", ["get", "name"], ["get", "name:en"]],
              "text-font": ["Noto Sans Regular"],
              "text-size": ["interpolate", ["linear"], ["zoom"], 7, 10, 12, 13],
              "text-padding": 4
            },
            paint: { "text-color": pal.textMuted, "text-halo-color": pal.halo, "text-halo-width": 1.5 }
          },
          {
            id: "places-cities", type: "symbol", source: "basemap", "source-layer": "places",
            filter: ["any", ["==", ["get", "kind"], "country"], ["==", ["get", "kind"], "region"], [">=", ["coalesce", ["get", "population_rank"], 0], 6]],
            layout: {
              "text-field": ["coalesce", ["get", "name"], ["get", "name:en"]],
              "text-font": ["Noto Sans Medium"],
              "text-size": ["interpolate", ["linear"], ["zoom"], 4, ["case", ["==", ["get", "kind"], "country"], 13, 10], 10, ["case", ["==", ["get", "kind"], "country"], 15, 13.5]],
              "text-padding": 5
            },
            paint: { "text-color": pal.text, "text-halo-color": pal.halo, "text-halo-width": 1.8 }
          }
        );
      }

      sources.gazetteer = {
        type: "geojson",
        data: {
          type: "FeatureCollection",
          features: gazetteerPins.map(function (p) {
            return {
              type: "Feature",
              geometry: { type: "Point", coordinates: [p.lon, p.lat] },
              properties: { title: p.title, href: p.href, selected: p.selected }
            };
          })
        }
      };
      layers.push(
        {
          id: "gazetteer-circles", type: "circle", source: "gazetteer",
          paint: {
            "circle-radius": ["case", ["==", ["get", "selected"], 1], 7, 4.5],
            "circle-color": ["case", ["==", ["get", "selected"], 1], pal.pinSelected, pal.pin],
            "circle-stroke-color": pal.halo, "circle-stroke-width": 1.8
          }
        },
        {
          id: "gazetteer-labels", type: "symbol", source: "gazetteer",
          layout: {
            "text-field": ["get", "title"], "text-font": ["Noto Sans Medium"],
            "text-size": 11, "text-offset": [0, 1.0], "text-anchor": "top", "text-optional": true
          },
          paint: { "text-color": pal.text, "text-halo-color": pal.halo, "text-halo-width": 1.6 }
        }
      );

      mapContainer.hidden = false;
      wrap.classList.add("has-gl-map");
      svg.setAttribute("aria-hidden", "true");
      hideNoJsPanButtons();

      var map = new maplibregl.Map({
        container: mapContainer,
        center: [clamp(initCenterLon, -180, 180), clamp(initCenterLat, -85, 85)],
        zoom: clamp(initZoom, 0, 18),
        maxZoom: 18,
        attributionControl: { compact: true },
        style: {
          version: 8,
          glyphs: origin + "/maps/assets/glyphs/{fontstack}/{range}.pbf",
          sources: sources,
          layers: layers
        }
      });

      map.addControl(new maplibregl.ScaleControl({ maxWidth: 120, unit: "metric" }), "bottom-left");
      map.addControl(new maplibregl.NavigationControl({ showZoom: false, visualizePitch: true }), "top-right");
      setArchiveBadges("PMTiles v3 · MapLibre GL");

      map.on("move", function () {
        var c = map.getCenter();
        updateReadouts(c.lat, c.lng, map.getZoom());
      });
      map.on("load", function () {
        var c = map.getCenter();
        updateReadouts(c.lat, c.lng, map.getZoom());
      });
      map.on("mousemove", function (ev) {
        if (cursorOut && ev.lngLat) {
          cursorOut.textContent = "Cursor: " + ev.lngLat.lat.toFixed(5) + ", " + ev.lngLat.lng.toFixed(5);
        }
      });
      map.on("mouseenter", "gazetteer-circles", function () { map.getCanvas().style.cursor = "pointer"; });
      map.on("mouseleave", "gazetteer-circles", function () { map.getCanvas().style.cursor = ""; });
      map.on("click", "gazetteer-circles", function (ev) {
        if (ev.features && ev.features.length) {
          var href = ev.features[0].properties && ev.features[0].properties.href;
          if (isSafeRelativeHref(href)) window.location.href = href;
        }
      });

      var topoEnabled = true;
      var topoBtn = document.getElementById("btn-topo-toggle");
      if (topoBtn && topoLayerIds.length > 0) {
        topoBtn.hidden = false;
        topoBtn.addEventListener("click", function () {
          topoEnabled = !topoEnabled;
          topoBtn.classList.toggle("btn-primary", topoEnabled);
          topoLayerIds.forEach(function (id) {
            if (map.getLayer(id)) map.setLayoutProperty(id, "visibility", topoEnabled ? "visible" : "none");
          });
        });
      }

      bindToolbar("btn-zoom-in", function () { map.zoomIn({ duration: 220 }); });
      bindToolbar("btn-zoom-out", function () { map.zoomOut({ duration: 220 }); });
      bindToolbar("btn-pan-n", function () { map.panBy([0, -160], { duration: 220 }); });
      bindToolbar("btn-pan-s", function () { map.panBy([0, 160], { duration: 220 }); });
      bindToolbar("btn-pan-w", function () { map.panBy([-180, 0], { duration: 220 }); });
      bindToolbar("btn-pan-e", function () { map.panBy([180, 0], { duration: 220 }); });
      bindToolbar("btn-reset", function () {
        map.easeTo({
          center: [clamp(initCenterLon, -180, 180), clamp(initCenterLat, -85, 85)],
          zoom: clamp(initZoom, 0, 18),
          pitch: 0,
          bearing: 0,
          duration: 350
        });
      });
    });
  }

  // ==========================================================================
  // Engine 2: OpenLayers 2D Canvas (No-WebGL universal fallback)
  // Clean flat vector map + crisp Google-style vector contour lines & altitude labels
  // ==========================================================================
  var olElevCache = new Map();
  var WORLD_HALF = 20037508.342789244;
  var WORLD_SIZE = WORLD_HALF * 2;

  function stitchContourSegments(segs, minX, maxY, tileSpan) {
    // Stitch marching-squares segments into connected EPSG:3857 polylines
    // so OpenLayers can render smooth curves and place inline altitude labels along them.
    var adj = new Map();
    var count = segs.length / 4;
    var used = new Uint8Array(count);

    function ptKey(x, y) {
      return Math.round(x * 10000) + "," + Math.round(y * 10000);
    }
    function addAdj(key, segIdx) {
      var list = adj.get(key);
      if (list) list.push(segIdx);
      else adj.set(key, [segIdx]);
    }
    for (var i = 0; i < count; i++) {
      var o = i * 4;
      addAdj(ptKey(segs[o], segs[o + 1]), i);
      addAdj(ptKey(segs[o + 2], segs[o + 3]), i);
    }

    var lines = [];
    for (var start = 0; start < count; start++) {
      if (used[start]) continue;
      used[start] = 1;
      var o0 = start * 4;
      var chain = [[segs[o0], segs[o0 + 1]], [segs[o0 + 2], segs[o0 + 3]]];

      // Extend forward from chain end
      while (true) {
        var tail = chain[chain.length - 1];
        var list = adj.get(ptKey(tail[0], tail[1]));
        var found = -1;
        if (list) {
          for (var j = 0; j < list.length; j++) {
            if (!used[list[j]]) { found = list[j]; break; }
          }
        }
        if (found === -1) break;
        used[found] = 1;
        var fo = found * 4;
        var aMatch = ptKey(segs[fo], segs[fo + 1]) === ptKey(tail[0], tail[1]);
        chain.push(aMatch ? [segs[fo + 2], segs[fo + 3]] : [segs[fo], segs[fo + 1]]);
      }

      // Extend backward from chain start
      while (true) {
        var head = chain[0];
        var listB = adj.get(ptKey(head[0], head[1]));
        var foundB = -1;
        if (listB) {
          for (var k = 0; k < listB.length; k++) {
            if (!used[listB[k]]) { foundB = listB[k]; break; }
          }
        }
        if (foundB === -1) break;
        used[foundB] = 1;
        var bo = foundB * 4;
        var bMatch = ptKey(segs[bo], segs[bo + 1]) === ptKey(head[0], head[1]);
        chain.unshift(bMatch ? [segs[bo + 2], segs[bo + 3]] : [segs[bo], segs[bo + 1]]);
      }

      var coords = new Array(chain.length);
      for (var c = 0; c < chain.length; c++) {
        coords[c] = [minX + chain[c][0] * tileSpan, maxY - chain[c][1] * tileSpan];
      }
      lines.push(coords);
    }
    return lines;
  }

  function extractContourFeaturesFromElevGrid(grid, tileZ, tileX, tileY) {
    var g = 64;
    var side = g + 1;
    if (!grid || grid.length < side * side) return [];

    var elevKey = tileZ + "/" + tileX + "/" + tileY;
    if (olElevCache.size >= 128) {
      olElevCache.delete(olElevCache.keys().next().value);
    }
    olElevCache.set(elevKey, { grid: grid, g: g, side: side });

    var minH = Infinity;
    var maxH = -Infinity;
    for (var i = 0; i < side * side; i++) {
      var eVal = grid[i];
      if (eVal > 0) {
        if (eVal < minH) minH = eVal;
        if (eVal > maxH) maxH = eVal;
      }
    }
    if (!isFinite(minH) || !isFinite(maxH)) return [];

    // Clean Google-Terrain style contour intervals by zoom (down to 20m at street zoom).
    var step = tileZ <= 5 ? 500 : (tileZ <= 6 ? 250 : (tileZ <= 7 ? 200 : (tileZ <= 8 ? 100 : (tileZ <= 10 ? 50 : 20))));
    var indexStep = step * 5;
    if (maxH <= step) return [];

    var startLvl = Math.max(step, Math.ceil(minH / step) * step);
    var endLvl = Math.floor(maxH / step) * step;
    if ((endLvl - startLvl) / step > 40) {
      step = Math.ceil((endLvl - startLvl) / 40 / step) * step;
      indexStep = step * 5;
      startLvl = Math.max(step, Math.ceil(minH / step) * step);
    }

    var tileSpan = WORLD_SIZE / Math.pow(2, tileZ);
    var minX = -WORLD_HALF + tileX * tileSpan;
    var maxY = WORLD_HALF - tileY * tileSpan;

    function interp(v0, v1, lvl) {
      var d = v1 - v0;
      return Math.abs(d) < 1e-6 ? 0.5 : clamp((lvl - v0) / d, 0, 1);
    }

    var features = [];
    for (var lvl = startLvl; lvl <= endLvl; lvl += step) {
      var segs = [];
      for (var y = 0; y < g; y++) {
        var row0 = y * side;
        var row1 = (y + 1) * side;
        for (var x = 0; x < g; x++) {
          var v00 = grid[row0 + x];
          var v10 = grid[row0 + x + 1];
          var v11 = grid[row1 + x + 1];
          var v01 = grid[row1 + x];
          var code =
            (v00 >= lvl ? 8 : 0) |
            (v10 >= lvl ? 4 : 0) |
            (v11 >= lvl ? 2 : 0) |
            (v01 >= lvl ? 1 : 0);
          if (code === 0 || code === 15) continue;

          var topX = (x + interp(v00, v10, lvl)) / g;
          var topY = y / g;
          var rightX = (x + 1) / g;
          var rightY = (y + interp(v10, v11, lvl)) / g;
          var botX = (x + interp(v01, v11, lvl)) / g;
          var botY = (y + 1) / g;
          var leftX = x / g;
          var leftY = (y + interp(v00, v01, lvl)) / g;

          switch (code) {
            case 1: case 14: segs.push(leftX, leftY, botX, botY); break;
            case 2: case 13: segs.push(botX, botY, rightX, rightY); break;
            case 3: case 12: segs.push(leftX, leftY, rightX, rightY); break;
            case 4: case 11: segs.push(topX, topY, rightX, rightY); break;
            case 5:
              segs.push(leftX, leftY, topX, topY);
              segs.push(botX, botY, rightX, rightY);
              break;
            case 6: case 9: segs.push(topX, topY, botX, botY); break;
            case 7: case 8: segs.push(leftX, leftY, topX, topY); break;
            case 10:
              segs.push(leftX, leftY, botX, botY);
              segs.push(topX, topY, rightX, rightY);
              break;
          }
        }
      }
      if (!segs.length) continue;
      var isIndex = (lvl % indexStep) === 0;
      var polylines = stitchContourSegments(segs, minX, maxY, tileSpan);
      for (var pl = 0; pl < polylines.length; pl++) {
        features.push(new ol.Feature({
          geometry: new ol.geom.LineString(polylines[pl]),
          ele: lvl,
          isIndex: isIndex
        }));
      }
    }
    return features;
  }

  function sampleOlCursorElevation(lat, lon, zoom) {
    if (!terrainArchive) return null;
    var candidates = [
      clamp(Math.round(zoom), terrainArchive.minZoom, terrainArchive.maxZoom),
      clamp(Math.floor(zoom), terrainArchive.minZoom, terrainArchive.maxZoom),
      clamp(Math.floor(zoom) - 1, terrainArchive.minZoom, terrainArchive.maxZoom),
      clamp(Math.floor(zoom) + 1, terrainArchive.minZoom, terrainArchive.maxZoom)
    ];
    var latRad = (clamp(lat, -85.0511, 85.0511) * Math.PI) / 180;
    var yNorm = (1 - Math.log(Math.tan(latRad) + 1 / Math.cos(latRad)) / Math.PI) / 2;
    var xNorm = (lon + 180) / 360;

    for (var ci = 0; ci < candidates.length; ci++) {
      var z = candidates[ci];
      var n = Math.pow(2, z);
      var xf = xNorm * n;
      var yf = yNorm * n;
      var tx = ((Math.floor(xf) % n) + n) % n;
      var ty = clamp(Math.floor(yf), 0, n - 1);
      var rec = olElevCache.get(z + "/" + tx + "/" + ty);
      if (!rec) continue;

      var gx = clamp((xf - Math.floor(xf)) * rec.g, 0, rec.g);
      var gy = clamp((yf - Math.floor(yf)) * rec.g, 0, rec.g);
      var x0 = Math.floor(gx);
      var y0 = Math.floor(gy);
      var x1 = Math.min(rec.g, x0 + 1);
      var y1 = Math.min(rec.g, y0 + 1);
      var fx = gx - x0;
      var fy = gy - y0;

      var v00 = rec.grid[y0 * rec.side + x0];
      var v10 = rec.grid[y0 * rec.side + x1];
      var v01 = rec.grid[y1 * rec.side + x0];
      var v11 = rec.grid[y1 * rec.side + x1];
      var top = v00 + (v10 - v00) * fx;
      var bot = v01 + (v11 - v01) * fx;
      return top + (bot - top) * fy;
    }
    return null;
  }

  function startOpenLayers() {
    loadCss("/maps/assets/ol.css");
    return loadScript("/maps/assets/ol.js").then(function () {
      var origin = window.location.origin;
      var pal = getPalette();

      mapContainer.innerHTML = "";
      mapContainer.style.background = pal.bg;
      mapContainer.hidden = false;
      wrap.classList.add("has-gl-map");
      svg.setAttribute("aria-hidden", "true");
      hideNoJsPanButtons();

      var mapLayers = [];
      var Style = ol.style.Style;
      var Fill = ol.style.Fill;
      var Stroke = ol.style.Stroke;
      var CircleStyle = ol.style.Circle;
      var Text = ol.style.Text;

      var sEarth = new Style({ fill: new Fill({ color: pal.earth }) });
      var sForest = new Style({ fill: new Fill({ color: pal.forest }) });
      var sPark = new Style({ fill: new Fill({ color: pal.park }) });
      var sUrban = new Style({ fill: new Fill({ color: pal.urban }) });
      var sWaterFill = new Style({ fill: new Fill({ color: pal.water }) });
      var sWaterLine = new Style({ stroke: new Stroke({ color: pal.waterLine, width: 1.2 }) });
      var sBuilding = new Style({ fill: new Fill({ color: pal.building }), stroke: new Stroke({ color: pal.buildingLine, width: 0.6 }) });
      var sBoundCountry = new Style({ stroke: new Stroke({ color: pal.boundary, width: 1.6 }) });
      var sBoundRegion = new Style({ stroke: new Stroke({ color: pal.boundary, width: 0.9, lineDash: [4, 3] }) });
      var sHighway = [
        new Style({ stroke: new Stroke({ color: pal.roadCasing, width: 3.6, lineCap: "round" }) }),
        new Style({ stroke: new Stroke({ color: pal.highway, width: 2.2, lineCap: "round" }) })
      ];
      var sMajorRoad = [
        new Style({ stroke: new Stroke({ color: pal.roadCasing, width: 2.6, lineCap: "round" }) }),
        new Style({ stroke: new Stroke({ color: pal.majorRoad, width: 1.5, lineCap: "round" }) })
      ];
      var sMinorRoad = [
        new Style({ stroke: new Stroke({ color: pal.roadCasing, width: 2.2, lineCap: "round" }) }),
        new Style({ stroke: new Stroke({ color: pal.minorRoad, width: 1.3, lineCap: "round" }) })
      ];
      var sPath = new Style({ stroke: new Stroke({ color: pal.path, width: 1.0, lineDash: [3, 2] }) });
      var sRail = new Style({ stroke: new Stroke({ color: pal.boundary, width: 1.1, lineDash: [4, 4] }) });

      var textStyleCache = {};
      function labelStyle(text, font, color) {
        var key = font + "|" + color + "|" + text;
        if (!textStyleCache[key]) {
          textStyleCache[key] = new Style({
            text: new Text({
              text: text,
              font: font,
              fill: new Fill({ color: color }),
              stroke: new Stroke({ color: pal.halo, width: 3 }),
              padding: [2, 4, 2, 4]
            })
          });
        }
        return textStyleCache[key];
      }

      if (baseArchive && baseArchive.isVector) {
        var vtSource = new ol.source.VectorTile({
          format: new ol.format.MVT(),
          url: origin + "/maps/tiles/" + encodeURIComponent(baseArchive.mapId) + "/{z}/{x}/{y}",
          minZoom: baseArchive.minZoom,
          maxZoom: baseArchive.maxZoom
        });

        // Underlay: earth, forest, parks, urban
        mapLayers.push(new ol.layer.VectorTile({
          source: vtSource,
          zIndex: 0,
          renderMode: "vector",
          style: function (feature) {
            var lyr = feature.get("layer");
            if (lyr === "earth") return sEarth;
            var kind = feature.get("kind");
            if (lyr === "landcover" && (kind === "forest" || kind === "wood" || kind === "grass" || kind === "scrub")) return sForest;
            if (lyr === "landuse") {
              if (kind === "park" || kind === "national_park" || kind === "nature_reserve" || kind === "forest" || kind === "wood" || kind === "meadow") return sPark;
              if (kind === "residential" || kind === "urban_area" || kind === "industrial" || kind === "commercial") return sUrban;
            }
            return null;
          }
        }));

        // Overlay: water, buildings, boundaries, roads, peaks, place labels
        mapLayers.push(new ol.layer.VectorTile({
          source: vtSource,
          zIndex: 3,
          declutter: true,
          style: function (feature, resolution) {
            var lyr = feature.get("layer");
            var kind = feature.get("kind");
            if (lyr === "water") {
              var gType = feature.getGeometry().getType();
              return (gType === "Polygon" || gType === "MultiPolygon") ? sWaterFill : sWaterLine;
            }
            if (lyr === "buildings") {
              return resolution < 40 ? sBuilding : null;
            }
            if (lyr === "boundaries") {
              return kind === "country" ? sBoundCountry : sBoundRegion;
            }
            if (lyr === "roads") {
              if (kind === "highway") return sHighway;
              if (kind === "major_road") return sMajorRoad;
              if (kind === "rail") return resolution < 600 ? sRail : null;
              if (kind === "path") return resolution < 150 ? sPath : null;
              if (resolution < 150) return sMinorRoad;
              return null;
            }
            if (lyr === "pois" && resolution < 600) {
              if (kind === "peak" || kind === "volcano" || kind === "mountain_pass" || kind === "saddle") {
                var pName = feature.get("name:en") || feature.get("name") || "";
                var pEle = feature.get("elevation");
                var pTxt = pEle ? ("\u25B2 " + pName + " (" + pEle + " m)") : ("\u25B2 " + pName);
                return labelStyle(pTxt, "600 10.5px sans-serif", pal.contourText);
              }
            }
            if (lyr === "places") {
              var name = feature.get("name") || feature.get("name:en");
              if (!name) return null;
              if (kind === "country") return labelStyle(name, "700 13px sans-serif", pal.text);
              if (kind === "region") return labelStyle(name, "600 11.5px sans-serif", pal.text);
              var rank = feature.get("population_rank") || 0;
              if (rank >= 6) return labelStyle(name, "600 12px sans-serif", pal.text);
              if (resolution < 1200) return labelStyle(name, "500 11px sans-serif", pal.textMuted);
            }
            return null;
          }
        }));
      } else if (baseArchive) {
        mapLayers.push(new ol.layer.Tile({
          zIndex: 0,
          source: new ol.source.XYZ({
            url: origin + "/maps/tiles/" + encodeURIComponent(baseArchive.mapId) + "/{z}/{x}/{y}",
            minZoom: baseArchive.minZoom,
            maxZoom: baseArchive.maxZoom
          })
        }));
      }

      // Crisp Google-style Vector Contour Lines + Inline Altitude Labels (2D Canvas, zero blur at any zoom)
      var topoLayer = null;
      if (terrainArchive) {
        var terrainExtent = ol.proj.transformExtent(
          [terrainArchive.minLon, terrainArchive.minLat, terrainArchive.maxLon, terrainArchive.maxLat],
          "EPSG:4326",
          "EPSG:3857"
        );
        var sContourMinor = new Style({
          stroke: new Stroke({ color: pal.contourMinor, width: 0.75 })
        });
        var sContourIndexPlain = new Style({
          stroke: new Stroke({ color: pal.contourIndex, width: 1.25 })
        });
        var contourLabelCache = {};
        function contourIndexStyle(ele) {
          var key = String(ele);
          if (!contourLabelCache[key]) {
            contourLabelCache[key] = new Style({
              stroke: new Stroke({ color: pal.contourIndex, width: 1.25 }),
              text: new Text({
                text: key + " m",
                placement: "line",
                repeat: 360,
                maxAngle: 0.55,
                font: "500 10px sans-serif",
                fill: new Fill({ color: pal.contourText }),
                stroke: new Stroke({ color: pal.halo, width: 3 }),
                padding: [2, 6, 2, 6]
              })
            });
          }
          return contourLabelCache[key];
        }

        topoLayer = new ol.layer.VectorTile({
          zIndex: 2,
          extent: terrainExtent,
          minZoom: 5,
          declutter: true,
          source: new ol.source.VectorTile({
            url: origin + "/maps/elev/" + encodeURIComponent(terrainArchive.mapId) + "/{z}/{x}/{y}",
            tileGrid: ol.tilegrid.createXYZ({
              minZoom: Math.max(5, terrainArchive.minZoom),
              maxZoom: terrainArchive.maxZoom,
              tileSize: 256
            }),
            tileLoadFunction: function (tile, url) {
              tile.setLoader(function () {
                var coord = tile.getTileCoord();
                fetch(url)
                  .then(function (resp) {
                    if (!resp.ok) throw new Error("HTTP " + resp.status);
                    return resp.arrayBuffer();
                  })
                  .then(function (buf) {
                    var grid = new Int16Array(buf);
                    var feats = extractContourFeaturesFromElevGrid(grid, coord[0], coord[1], coord[2]);
                    tile.setFeatures(feats);
                  })
                  .catch(function () {
                    tile.setFeatures([]);
                  });
              });
            }
          }),
          style: function (feature, resolution) {
            if (!feature.get("isIndex")) return sContourMinor;
            if (resolution > 1400) return sContourIndexPlain;
            return contourIndexStyle(feature.get("ele"));
          }
        });
        mapLayers.push(topoLayer);
      }

      // Gazetteer Pins
      var pinFeatures = gazetteerPins.map(function (p) {
        var f = new ol.Feature({
          geometry: new ol.geom.Point(ol.proj.fromLonLat([p.lon, p.lat])),
          title: p.title,
          href: p.href,
          selected: p.selected
        });
        return f;
      });
      var pinLayer = new ol.layer.Vector({
        zIndex: 10,
        declutter: true,
        source: new ol.source.Vector({ features: pinFeatures }),
        style: function (f) {
          var sel = f.get("selected") === 1;
          return new Style({
            image: new CircleStyle({
              radius: sel ? 6.5 : 4.5,
              fill: new Fill({ color: sel ? pal.pinSelected : pal.pin }),
              stroke: new Stroke({ color: pal.halo, width: 1.8 })
            }),
            text: new Text({
              text: f.get("title") || "",
              font: "600 11px sans-serif",
              offsetY: 13,
              fill: new Fill({ color: pal.text }),
              stroke: new Stroke({ color: pal.halo, width: 3 })
            })
          });
        }
      });
      mapLayers.push(pinLayer);

      var maxArchiveZoom = Math.min(18, (baseArchive ? baseArchive.maxZoom : (terrainArchive ? terrainArchive.maxZoom : 12)) + 2);
      var view = new ol.View({
        center: ol.proj.fromLonLat([clamp(initCenterLon, -180, 180), clamp(initCenterLat, -85, 85)]),
        zoom: clamp(initZoom, 0, maxArchiveZoom),
        minZoom: 0,
        maxZoom: maxArchiveZoom,
        constrainResolution: false
      });

      var olMap = new ol.Map({
        target: mapContainer,
        layers: mapLayers,
        view: view,
        controls: [
          new ol.control.ScaleLine({ units: "metric" })
        ]
      });

      setArchiveBadges("PMTiles v3 · 2D Canvas");

      function syncOlReadouts() {
        var lonLat = ol.proj.toLonLat(view.getCenter());
        updateReadouts(lonLat[1], lonLat[0], view.getZoom() || 0);
      }
      view.on("change:center", syncOlReadouts);
      view.on("change:resolution", syncOlReadouts);
      syncOlReadouts();

      olMap.on("pointermove", function (ev) {
        if (cursorOut && ev.coordinate) {
          var ll = ol.proj.toLonLat(ev.coordinate);
          var elevM = topoEnabled ? sampleOlCursorElevation(ll[1], ll[0], view.getZoom() || 0) : null;
          cursorOut.textContent = elevM !== null && elevM > 0.5 ? Math.round(elevM) + " m" : "";
        }
        var hit = olMap.hasFeatureAtPixel(ev.pixel, { layerFilter: function (l) { return l === pinLayer; } });
        mapContainer.style.cursor = hit ? "pointer" : "";
      });
      olMap.on("singleclick", function (ev) {
        olMap.forEachFeatureAtPixel(ev.pixel, function (feat) {
          var href = feat.get("href");
          if (isSafeRelativeHref(href)) {
            window.location.href = href;
            return true;
          }
        }, { layerFilter: function (l) { return l === pinLayer; } });
      });

      var topoEnabled = true;
      var topoBtn = document.getElementById("btn-topo-toggle");
      if (topoBtn && topoLayer) {
        topoBtn.hidden = false;
        topoBtn.addEventListener("click", function () {
          topoEnabled = !topoEnabled;
          topoBtn.classList.toggle("btn-primary", topoEnabled);
          topoLayer.setVisible(topoEnabled);
        });
      }

      function panOl(dx, dy) {
        var res = view.getResolution() || 1;
        var c = view.getCenter();
        view.animate({ center: [c[0] + dx * res, c[1] - dy * res], duration: 200 });
      }
      bindToolbar("btn-zoom-in", function () { view.animate({ zoom: Math.min(18, (view.getZoom() || 0) + 1), duration: 200 }); });
      bindToolbar("btn-zoom-out", function () { view.animate({ zoom: Math.max(0, (view.getZoom() || 0) - 1), duration: 200 }); });
      bindToolbar("btn-pan-n", function () { panOl(0, -160); });
      bindToolbar("btn-pan-s", function () { panOl(0, 160); });
      bindToolbar("btn-pan-w", function () { panOl(-180, 0); });
      bindToolbar("btn-pan-e", function () { panOl(180, 0); });
      bindToolbar("btn-reset", function () {
        view.animate({
          center: ol.proj.fromLonLat([clamp(initCenterLon, -180, 180), clamp(initCenterLat, -85, 85)]),
          zoom: clamp(initZoom, 0, 18),
          duration: 300
        });
      });
    });
  }

  // Boot MapLibre GL when WebGL is available; otherwise seamlessly boot OpenLayers 2D Canvas.
  function bootWithFallback() {
    if (hasWebGLSupport()) {
      startMapLibre().catch(function () {
        startOpenLayers().catch(function () {
          mapContainer.hidden = true;
          wrap.classList.remove("has-gl-map");
          svg.removeAttribute("aria-hidden");
        });
      });
    } else {
      startOpenLayers().catch(function () {
        mapContainer.hidden = true;
        wrap.classList.remove("has-gl-map");
        svg.removeAttribute("aria-hidden");
      });
    }
  }

  bootWithFallback();
})();
