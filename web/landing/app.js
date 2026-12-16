(() => {
  'use strict';

  document.documentElement.classList.add('js');

  const prefersReducedMotion = () =>
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  /**
   * High-craft ordered 4x4 Bayer-dithered pixel-art hero scene over --forest (#19382C):
   * - Glowing parchment moon & shimmering atmospheric light curtains
   * - Distant backlit mountain silhouette & starry sky
   * - Overgrown Library of Pergamon (classical pediment, fluted columns, fractured
   *   column, trailing ivy — zero text) crowning a terraced acropolis hill
   * - Dark cypress tree silhouettes along the slopes & valley
   * - Animated drifting valley mist dissolving seamlessly into --paper (#F5F1E8)
   *   along the bottom edge, plus drifting spores and distant gliding birds
   */
  function initPergamonHillScene() {
    const canvas = document.getElementById('ascii-world');
    if (!canvas) return;
    const ctx = canvas.getContext('2d', { alpha: false });
    if (!ctx) return;

    // 4x4 ordered Bayer dithering matrix normalized to [0, 1)
    const BAYER = [
      [0 / 16, 8 / 16, 2 / 16, 10 / 16],
      [12 / 16, 4 / 16, 14 / 16, 6 / 16],
      [3 / 16, 11 / 16, 1 / 16, 9 / 16],
      [15 / 16, 7 / 16, 13 / 16, 5 / 16],
    ];

    // 10-step Oxide Forest -> Luminous Mist -> Rag Paper palette (RGB tuples)
    const PALETTE = [
      [9, 24, 18],     // 0: #091812 deepest cypress & shadow silhouette
      [15, 36, 28],    // 1: #0F241C dark hillside & ruined stone shadow
      [20, 46, 36],    // 2: #142E24 deep forest twilight
      [25, 56, 44],    // 3: #19382C --forest hero ground
      [36, 76, 60],    // 4: #244C3C backlit ridge & upper mist
      [53, 102, 82],   // 5: #356652 glowing mist curtain
      [78, 132, 109],  // 6: #4E846D bright atmospheric haze
      [122, 168, 147], // 7: #7AA893 moonlit stone midtone
      [186, 210, 198], // 8: #BAD2C6 moonlit column highlights & halo
      [245, 241, 232], // 9: #F5F1E8 --paper moon core & bottom mist melt
    ];

    const PIXEL_SCALE = 4;
    let pw = 0;
    let ph = 0;
    let imgData = null;
    let buf = null;

    const hash = (n) => {
      const x = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
      return x - Math.floor(x);
    };

    const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);

    let stars = [];
    let cypresses = [];
    let spores = [];
    let birds = [];
    let farRidge = [];
    let hillY = [];
    let fgHillY = [];
    let temple = null;

    const buildGeometry = () => {
      const isWide = pw >= 220;
      const peakX = Math.round(pw * (isWide ? 0.72 : 0.62));
      const peakTopY = Math.round(ph * (isWide ? 0.56 : 0.64));
      const plateauHalf = isWide ? 24 : 18;

      farRidge = new Float32Array(pw);
      hillY = new Float32Array(pw);
      fgHillY = new Float32Array(pw);

      for (let x = 0; x < pw; x += 1) {
        // Distant backlit mountain behind the right side
        const mDist = (x - pw * 0.8) / (pw * 0.22);
        const mPeak = Math.exp(-(mDist * mDist)) * (ph * 0.34);
        const mDist2 = (x - pw * 0.58) / (pw * 0.28);
        const mPeak2 = Math.exp(-(mDist2 * mDist2)) * (ph * 0.16);
        const mNoise = Math.sin(x * 0.08) * 2.2 + Math.cos(x * 0.19) * 1.1;
        farRidge[x] = ph * 0.78 - mPeak - mPeak2 + mNoise;

        // Main acropolis hill with flat stone summit plateau
        const d = Math.abs(x - peakX);
        if (d <= plateauHalf) {
          hillY[x] = peakTopY;
        } else {
          const sd = d - plateauHalf;
          const sigma = isWide ? pw * 0.22 : pw * 0.34;
          const fall = Math.exp(-(sd * sd) / (2 * sigma * sigma));
          const und = Math.sin(x * 0.07) * 1.8 + Math.cos(x * 0.15) * 0.8;
          hillY[x] = ph * 0.84 - (ph * 0.84 - peakTopY) * fall + und;
        }

        // Low foreground valley silhouette (stays very low under the left hero text)
        const fgWave =
          Math.sin(x * 0.035 + 0.6) * 4.5 +
          Math.cos(x * 0.09) * 2.0 +
          (x < pw * 0.14 ? (pw * 0.14 - x) * 0.18 : 0) +
          (x > pw * 0.88 ? (x - pw * 0.88) * 0.22 : 0);
        fgHillY[x] = ph * 0.86 - fgWave;
      }

      // Temple geometry anchored cleanly to the summit plateau
      const tw = isWide ? 42 : 32;
      const th = isWide ? 24 : 19;
      temple = {
        cx: peakX,
        left: peakX - Math.floor(tw / 2),
        right: peakX + Math.floor(tw / 2),
        baseY: peakTopY + 1,
        w: tw,
        h: th,
        pedH: isWide ? 8 : 6,
        colTop: peakTopY - th + (isWide ? 10 : 8),
        colBot: peakTopY - 2,
      };

      // Subtle stars in the upper-right sky
      stars = [];
      for (let i = 0; i < 26; i += 1) {
        const sx = Math.floor(pw * (0.42 + hash(i * 17.3) * 0.56));
        const sy = Math.floor(ph * (0.05 + hash(i * 29.7) * 0.32));
        if (sy < farRidge[sx] - 6) {
          stars.push({ x: sx, y: sy, phase: hash(i * 41.1) * 6.28 });
        }
      }

      // Mediterranean cypress & pine tree silhouettes along left edge, valley, and slopes
      cypresses = [];
      for (let x = 2; x < pw - 2; x += 5) {
        const inLeftCluster = x < pw * 0.13;
        const inRightEdge = x > pw * 0.87;
        const onAcropolisSlope =
          Math.abs(x - peakX) > plateauHalf + 3 &&
          Math.abs(x - peakX) < plateauHalf + 42;
        const inMidValley = x > pw * 0.22 && x < pw * 0.48 && hash(x * 13.7) > 0.72;

        if (inLeftCluster || inRightEdge || (onAcropolisSlope && hash(x * 7.3) > 0.42) || inMidValley) {
          const base = Math.min(hillY[x], fgHillY[x]) + 2;
          const h = inLeftCluster || inRightEdge
            ? 14 + Math.floor(hash(x * 19.3) * 14)
            : onAcropolisSlope
              ? 8 + Math.floor(hash(x * 23.1) * 10)
              : 7 + Math.floor(hash(x * 31.7) * 7);
          const r = Math.max(2, Math.round(h * 0.22));
          cypresses.push({
            x,
            baseY: Math.round(base),
            h,
            r,
            layer: inLeftCluster || inRightEdge ? 0 : 1,
            phase: hash(x * 11.9) * 6.28,
          });
        }
      }

      // Drifting glowing spores / fireflies
      spores = Array.from({ length: 22 }, (_, i) => ({
        x: pw * (0.35 + hash(i * 51.3) * 0.63),
        y: ph * (0.3 + hash(i * 67.1) * 0.56),
        vx: 0.04 + hash(i * 73.9) * 0.06,
        vy: -0.015 + hash(i * 89.3) * 0.03,
        phase: hash(i * 97.7) * 6.28,
      }));

      // Distant 2-pixel gliding birds
      birds = Array.from({ length: 4 }, (_, i) => ({
        x: pw * (0.48 + i * 0.11),
        y: ph * (0.18 + (i % 3) * 0.07),
        speed: 0.05 + hash(i * 19.7) * 0.03,
        phase: hash(i * 37.3) * 6.28,
      }));
    };

    const resize = () => {
      const rect = canvas.getBoundingClientRect();
      const w = Math.max(320, Math.round(rect.width || window.innerWidth));
      const h = Math.max(240, Math.round(rect.height || 560));
      pw = Math.ceil(w / PIXEL_SCALE);
      ph = Math.ceil(h / PIXEL_SCALE);
      canvas.width = pw;
      canvas.height = ph;
      imgData = ctx.createImageData(pw, ph);
      buf = imgData.data;
      buildGeometry();
    };

    resize();
    window.addEventListener('resize', resize, { passive: true });

    const setPixelIdx = (x, y, palIdx) => {
      if (x < 0 || x >= pw || y < 0 || y >= ph) return;
      const c = PALETTE[clamp(palIdx, 0, PALETTE.length - 1)];
      const off = (y * pw + x) * 4;
      buf[off] = c[0];
      buf[off + 1] = c[1];
      buf[off + 2] = c[2];
      buf[off + 3] = 255;
    };

    const setDithered = (x, y, val) => {
      // val in [0, 9] continuous tonal brightness
      const clamped = clamp(val, 0, 9);
      const lo = Math.floor(clamped);
      const frac = clamped - lo;
      const idx = frac > BAYER[y & 3][x & 3] ? Math.min(9, lo + 1) : lo;
      setPixelIdx(x, y, idx);
    };

    const drawFrame = (t) => {
      // Discrete stepped time for crisp boat.dev-like motion
      const stepT = Math.floor(t / 120) * 0.12;
      const moonX = pw * (pw >= 220 ? 0.63 : 0.72);
      const moonY = ph * 0.28;
      const moonR = pw >= 220 ? 5.2 : 4.0;

      // 1. Sky, subtle atmospheric aurora/light curtains, moon halo, and distant ridge
      for (let y = 0; y < ph; y += 1) {
        const ny = y / ph;
        for (let x = 0; x < pw; x += 1) {
          // Base forest sky (#19382C = index 3), slightly lighter near horizon behind right side
          const rightGlow = clamp((x / pw - 0.35) / 0.65, 0, 1);
          let val = 3.0 + rightGlow * ny * 1.45;

          // Subtle vertical atmospheric light curtains rising behind the acropolis
          if (x > pw * 0.42 && y < ph * 0.78) {
            const curtain =
              Math.sin(x * 0.09 + stepT * 0.5) * 0.5 +
              Math.sin(x * 0.17 - stepT * 0.35) * 0.5;
            const envX = Math.exp(-Math.pow((x - pw * 0.73) / (pw * 0.18), 2));
            const envY = Math.exp(-Math.pow((y - ph * 0.42) / (ph * 0.28), 2));
            val += Math.max(0, curtain) * envX * envY * 2.1;
          }

          // Moon radial glow
          const dx = x - moonX;
          const dy = y - moonY;
          const dist = Math.sqrt(dx * dx + dy * dy);
          if (dist < moonR) {
            val = 9.0;
          } else if (dist < moonR * 5.2) {
            const glow = Math.pow(1 - (dist - moonR) / (moonR * 4.2), 2.2);
            val = Math.max(val, 3.0 + glow * 5.2);
          }

          // Distant backlit mountain ridge
          if (y >= farRidge[x]) {
            const rDepth = (y - farRidge[x]) / (ph * 0.25);
            val = 2.6 - clamp(rDepth, 0, 1) * 0.8;
            // Subtle rim light along ridge top near the moon
            if (y - farRidge[x] < 2.2 && x > pw * 0.52) {
              val += 1.6;
            }
          }

          // Main terraced acropolis hill
          if (y >= hillY[x]) {
            const hDepth = (y - hillY[x]) / (ph * 0.28);
            const tex = (hash(x * 13.1 + y * 29.3) - 0.5) * 0.6;
            val = 1.6 - clamp(hDepth, 0, 1) * 0.7 + tex;
            // Moonlit crest rim on the hill
            if (y - hillY[x] < 1.6) {
              val = 4.2 + rightGlow * 1.4;
            }
            // Ruined stone terrace wall line 5px below summit
            if (
              temple &&
              Math.abs(y - (temple.baseY + 5)) < 1 &&
              Math.abs(x - temple.cx) < temple.w * 0.78
            ) {
              val = 4.8;
            }
          }

          // Foreground valley hill
          if (y >= fgHillY[x]) {
            val = 0.8 + (hash(x * 7.7 + y * 17.3) > 0.85 ? 0.5 : 0);
          }

          setDithered(x, y, val);
        }
      }

      // 2. Crisp 1px stars in the open sky
      stars.forEach((s) => {
        const twinkle = Math.sin(stepT * 2.0 + s.phase) > -0.35;
        if (twinkle) {
          setPixelIdx(s.x, s.y, Math.sin(stepT * 1.3 + s.phase) > 0.5 ? 9 : 8);
        }
      });

      // 3. The Ancient Library of Pergamon on the Acropolis Summit (pure architectural pixel art, NO text)
      if (temple) {
        const { cx, left, right, baseY, w, pedH, colTop, colBot } = temple;
        const pedBaseY = colTop - 2;
        const pedPeakY = pedBaseY - pedH;

        // Triangular classical pediment roof (with a weathered crumbling notch on the right slope)
        for (let y = pedPeakY; y <= pedBaseY; y += 1) {
          const frac = (y - pedPeakY) / Math.max(pedH, 1);
          const halfW = Math.round(frac * (w * 0.5 + 2));
          for (let x = cx - halfW; x <= cx + halfW; x += 1) {
            // Crumbled missing chunk on upper-right slope for deserted/overgrown feel
            if (x > cx + 6 && y < pedBaseY - 1 && hash(x * 7 + y * 13) > 0.45) {
              continue;
            }
            const isLeftEdge = x <= cx - halfW + 1;
            const isRightEdge = x >= cx + halfW - 1;
            const isBase = y === pedBaseY;
            if (isLeftEdge || isBase) {
              setPixelIdx(x, y, 8); // Moonlit cornice
            } else if (isRightEdge) {
              setPixelIdx(x, y, 5);
            } else {
              setPixelIdx(x, y, 4); // Recessed tympanum stone
            }
          }
        }

        // Entablature / architrave beam
        for (let y = pedBaseY + 1; y <= colTop; y += 1) {
          for (let x = left - 1; x <= right + 1; x += 1) {
            if (x > right - 3 && y === pedBaseY + 1) continue; // Weathered corner
            setPixelIdx(x, y, y === pedBaseY + 1 ? 8 : 6);
          }
        }

        // Dark shadowed portico interior behind the columns
        for (let y = colTop + 1; y <= colBot; y += 1) {
          for (let x = left + 3; x <= right - 3; x += 1) {
            setPixelIdx(x, y, 0);
          }
        }

        // Subtle recessed doorway glow inside the center of the library
        for (let y = colBot - 5; y <= colBot; y += 1) {
          for (let x = cx - 2; x <= cx + 2; x += 1) {
            setPixelIdx(x, y, y === colBot - 5 ? 3 : 2);
          }
        }

        // 6 classical fluted columns (5th column fractured mid-shaft, standing from the bottom)
        const numCols = 6;
        for (let i = 0; i < numCols; i += 1) {
          const colX = Math.round(left + 2 + (i / (numCols - 1)) * (w - 5));
          const isBroken = i === 4;
          const topY = colTop + 1;

          if (!isBroken) {
            // Intact column capital
            setPixelIdx(colX - 1, topY, 8);
            setPixelIdx(colX, topY, 9);
            setPixelIdx(colX + 1, topY, 7);

            for (let y = topY + 1; y <= colBot; y += 1) {
              setPixelIdx(colX, y, 8);     // Moonlit left flute
              setPixelIdx(colX + 1, y, 5); // Shaded right flute
            }
          } else {
            // Broken stump rising from the base with a jagged fractured top
            const breakY = Math.round(colTop + (colBot - colTop) * 0.55);
            setPixelIdx(colX, breakY - 1, 7); // Jagged left fracture chip
            for (let y = breakY; y <= colBot; y += 1) {
              setPixelIdx(colX, y, 8);
              setPixelIdx(colX + 1, y, 5);
            }
          }

          // Column base plinth
          setPixelIdx(colX - 1, colBot, 7);
          setPixelIdx(colX, colBot, 8);
          setPixelIdx(colX + 1, colBot, 6);
        }

        // Fallen column drum resting on the overgrown right terrace
        for (let x = right + 3; x <= right + 8; x += 1) {
          setPixelIdx(x, baseY - 1, 7);
          setPixelIdx(x, baseY, 4);
        }

        // Stepped stone stylobate foundation
        for (let x = left - 3; x <= right + 3; x += 1) {
          setPixelIdx(x, colBot + 1, 8);
        }
        for (let x = left - 5; x <= right + 5; x += 1) {
          setPixelIdx(x, colBot + 2, 6);
        }
        for (let x = left - 7; x <= right + 7; x += 1) {
          setPixelIdx(x, colBot + 3, 4);
        }

        // Overgrown trailing pixel ivy draping from the pediment & columns (swaying gently)
        const vineAnchors = [
          { x: left + 4, y: pedBaseY + 1, len: 7, ph: 0.4 },
          { x: cx - 3, y: pedBaseY + 2, len: 5, ph: 1.8 },
          { x: right - 7, y: pedBaseY + 1, len: 9, ph: 3.1 },
          { x: right - 2, y: pedBaseY + 2, len: 6, ph: 4.6 },
        ];
        vineAnchors.forEach((v) => {
          for (let k = 0; k < v.len; k += 1) {
            const sway = Math.round(Math.sin(stepT * 1.4 + v.ph + k * 0.45) * 0.7);
            setPixelIdx(v.x + sway, v.y + k, k % 2 === 0 ? 5 : 4);
          }
        });
      }

      // 4. Jagged Mediterranean cypress & pine tree silhouettes
      cypresses.forEach((tr) => {
        const swayTip = Math.sin(stepT * 1.6 + tr.phase) > 0.45 ? 1 : 0;
        for (let dy = 0; dy < tr.h; dy += 1) {
          const y = tr.baseY - dy;
          const progress = dy / Math.max(tr.h, 1); // 0 base -> 1 tip
          const halfW = Math.round((1 - progress) * tr.r + (dy % 2 === 0 ? 0.5 : 0));
          const cx = tr.x + (progress > 0.75 ? swayTip : 0);
          for (let x = cx - halfW; x <= cx + halfW; x += 1) {
            setPixelIdx(x, y, tr.layer === 0 ? 0 : 1);
          }
        }
      });

      // 5. Subtle low dithered horizon seam dissolving cleanly into --paper (#F5F1E8)
      const mistBandH = Math.max(5, Math.round(ph * 0.055));
      for (let y = ph - mistBandH; y < ph; y += 1) {
        const frac = (y - (ph - mistBandH)) / Math.max(mistBandH - 1, 1);
        for (let x = 0; x < pw; x += 1) {
          const ripple = Math.sin(x * 0.045 - stepT * 0.4) * 0.06;
          const tEdge = clamp(frac * frac + ripple * frac, 0, 1);
          if (y === ph - 1 || tEdge > BAYER[y & 3][x & 3]) {
            setPixelIdx(x, y, 9);
          }
        }
      }

      // 6. Drifting luminous pollen/spores rising from the overgrown valley
      spores.forEach((s) => {
        s.x += s.vx;
        s.y += s.vy + Math.sin(stepT + s.phase) * 0.04;
        if (s.x >= pw) s.x = pw * 0.32;
        if (s.y < ph * 0.2) s.y = ph * 0.82;
        if (s.y > ph * 0.86) s.y = ph * 0.35;
        setPixelIdx(Math.floor(s.x), Math.floor(s.y), Math.sin(stepT * 2 + s.phase) > 0 ? 8 : 7);
      });

      // 7. Distant 2-pixel gliding birds in the moonlit sky
      birds.forEach((b) => {
        b.x += b.speed;
        if (b.x >= pw + 4) {
          b.x = pw * 0.38;
          b.y = ph * (0.14 + Math.random() * 0.18);
        }
        const bx = Math.floor(b.x);
        const by = Math.floor(b.y);
        const flap = Math.sin(stepT * 4.2 + b.phase) > 0 ? -1 : 0;
        setPixelIdx(bx, by, 8);
        setPixelIdx(bx - 1, by + flap, 7);
        setPixelIdx(bx + 1, by + flap, 7);
      });

      ctx.putImageData(imgData, 0, 0);
    };

    if (prefersReducedMotion()) {
      drawFrame(0);
      return;
    }

    let animId = null;
    const loop = (t) => {
      if (!document.hidden) drawFrame(t);
      animId = window.requestAnimationFrame(loop);
    };
    animId = window.requestAnimationFrame(loop);

    document.addEventListener('visibilitychange', () => {
      if (document.hidden && animId !== null) {
        window.cancelAnimationFrame(animId);
        animId = null;
      } else if (!document.hidden && animId === null) {
        animId = window.requestAnimationFrame(loop);
      }
    });
  }

  /**
   * Word-by-word scroll reveal for #tagline-reveal.
   */
  function initTaglineReveal() {
    const container = document.getElementById('tagline-reveal');
    if (!container) return;
    const words = Array.from(container.querySelectorAll('.reveal-word'));
    if (!words.length) return;

    const lightAll = () => words.forEach((w) => w.classList.add('is-lit'));
    if (prefersReducedMotion() || !('IntersectionObserver' in window)) {
      lightAll();
      return;
    }

    let rafId = null;
    let listening = false;

    const update = () => {
      const vh = window.innerHeight || document.documentElement.clientHeight || 1;
      const rect = container.getBoundingClientRect();
      const start = vh * 0.88;
      const end = vh * 0.34;
      const progress = Math.min(1, Math.max(0, (start - rect.top) / Math.max(start - end, 1)));
      const litCount = Math.round(progress * words.length);
      words.forEach((w, i) => w.classList.toggle('is-lit', i < litCount));
    };

    const schedule = () => {
      if (rafId !== null) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = null;
        update();
      });
    };

    const start = () => {
      if (listening) return;
      listening = true;
      window.addEventListener('scroll', schedule, { passive: true });
      schedule();
    };

    const stop = () => {
      if (!listening) return;
      listening = false;
      window.removeEventListener('scroll', schedule);
      if (rafId !== null) {
        window.cancelAnimationFrame(rafId);
        rafId = null;
      }
      update();
    };

    const observer = new IntersectionObserver(
      (entries) => {
        entries.forEach((e) => (e.isIntersecting ? start() : stop()));
      },
      { rootMargin: '120px 0px 120px 0px', threshold: 0 }
    );
    observer.observe(container);
    update();
  }

  /**
   * Mobile menu drawer (.menu-trigger / .menu-drawer).
   */
  function initMobileMenu() {
    const trigger = document.getElementById('menu-trigger');
    const drawer = document.getElementById('menu-drawer');
    if (!trigger || !drawer) return;

    const setOpen = (open, restoreFocus) => {
      trigger.setAttribute('aria-expanded', open ? 'true' : 'false');
      drawer.hidden = !open;
      if (!open && restoreFocus) trigger.focus();
    };

    trigger.addEventListener('click', () => {
      setOpen(trigger.getAttribute('aria-expanded') !== 'true', false);
    });

    drawer.addEventListener('click', (e) => {
      if (e.target.closest('a')) setOpen(false, false);
    });

    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !drawer.hidden) setOpen(false, true);
    });

    if (typeof window.matchMedia === 'function') {
      const mq = window.matchMedia('(min-width: 768px)');
      const onChange = (e) => {
        if (e.matches && !drawer.hidden) setOpen(false, false);
      };
      if (typeof mq.addEventListener === 'function') mq.addEventListener('change', onChange);
    }
  }

  /**
   * Active nav link highlight via IntersectionObserver.
   */
  function initActiveNav() {
    const links = Array.from(document.querySelectorAll('.head-nav .head-link[href^="#"]'));
    if (!links.length || !('IntersectionObserver' in window)) return;
    const sections = links
      .map((l) => document.getElementById(l.getAttribute('href').slice(1)))
      .filter(Boolean);
    if (!sections.length) return;

    const visibleIds = new Set();
    const observer = new IntersectionObserver(
      (entries) => {
        entries.forEach((e) => {
          if (e.isIntersecting) visibleIds.add(e.target.id);
          else visibleIds.delete(e.target.id);
        });
        const current = sections.find((s) => visibleIds.has(s.id));
        const activeId = current ? current.id : null;
        links.forEach((link) => {
          const isMatch = Boolean(activeId && link.getAttribute('href') === `#${activeId}`);
          link.classList.toggle('is-active', isMatch);
          if (isMatch) link.setAttribute('aria-current', 'location');
          else link.removeAttribute('aria-current');
        });
      },
      { rootMargin: '-20% 0px -55% 0px', threshold: 0 }
    );
    sections.forEach((s) => observer.observe(s));
  }

  /**
   * 3 rich 144x81 Bayer-dithered pixel-art vignettes for the #why pillar cards
   * matching the atmospheric craft of the hero scene.
   */
  function initPillarArt() {
    const BAYER = [
      [0 / 16, 8 / 16, 2 / 16, 10 / 16],
      [12 / 16, 4 / 16, 14 / 16, 6 / 16],
      [3 / 16, 11 / 16, 1 / 16, 9 / 16],
      [15 / 16, 7 / 16, 13 / 16, 5 / 16],
    ];

    // 9-step vellum -> misty sage -> oxide forest -> deep ink archival ramp
    const PAL = [
      [245, 241, 232], // 0: #F5F1E8 paper highlight
      [232, 225, 210], // 1: #E8E1D2 --vellum ground
      [214, 211, 198], // 2: #D6D3C6 soft archival shade
      [182, 196, 186], // 3: #B6C4BA pale sage mist
      [136, 164, 149], // 4: #88A495 mid sage
      [84, 122, 104],  // 5: #547A68 oxide mid
      [44, 82, 66],    // 6: #2C5242 forest shadow
      [25, 56, 44],    // 7: #19382C --forest ink
      [12, 28, 22],    // 8: #0C1C16 deepest ink
    ];

    const canvases = Array.from(document.querySelectorAll('.pillar-canvas[data-art]'));
    if (!canvases.length) return;

    const W = 144;
    const H = 81;
    const clamp = (v, lo, hi) => (v < lo ? lo : v > hi ? hi : v);

    const makeDrawer = (canvas) => {
      const ctx = canvas.getContext('2d', { alpha: false });
      if (!ctx) return null;
      canvas.width = W;
      canvas.height = H;
      const img = ctx.createImageData(W, H);
      const data = img.data;
      const kind = canvas.getAttribute('data-art');

      const px = (x, y, idx) => {
        if (x < 0 || x >= W || y < 0 || y >= H) return;
        const c = PAL[clamp(idx, 0, PAL.length - 1)];
        const o = (y * W + x) * 4;
        data[o] = c[0];
        data[o + 1] = c[1];
        data[o + 2] = c[2];
        data[o + 3] = 255;
      };

      const dither = (x, y, val) => {
        const c = clamp(val, 0, 8);
        const lo = Math.floor(c);
        const idx = c - lo > BAYER[y & 3][x & 3] ? Math.min(8, lo + 1) : lo;
        px(x, y, idx);
      };

      const rect = (x0, y0, w, h, idx) => {
        for (let y = y0; y < y0 + h; y += 1) {
          for (let x = x0; x < x0 + w; x += 1) px(x, y, idx);
        }
      };

      return (step) => {
        // 1. Atmospheric Bayer-dithered background with soft diagonal studio light
        for (let y = 0; y < H; y += 1) {
          for (let x = 0; x < W; x += 1) {
            const nx = x / W;
            const ny = y / H;
            const diag = (nx * 0.6 + ny * 0.8);
            const vig = Math.hypot((nx - 0.5) * 1.1, (ny - 0.45) * 1.2);
            dither(x, y, 0.8 + diag * 1.1 + vig * 1.4);
          }
        }

        if (kind === 'drive') {
          // Subtle archival bookshelves silhouette in background
          for (let sy = 14; sy <= 54; sy += 20) {
            rect(8, sy + 13, 128, 2, 3);
            for (let bx = 12; bx < 130; bx += 6) {
              if (bx > 50 && bx < 92) continue; // Keep center clear for light beam
              const bh = 8 + ((bx * 7 + sy) % 5);
              rect(bx, sy + 13 - bh, 4, bh, (bx + sy) % 3 === 0 ? 4 : 3);
            }
          }

          // Vertical dithered light shaft behind the USB drive
          for (let y = 0; y < 66; y += 1) {
            const hw = 14 + y * 0.22;
            for (let x = Math.round(72 - hw); x <= Math.round(72 + hw); x += 1) {
              const dist = Math.abs(x - 72) / hw;
              const v = 0.2 + dist * 1.9;
              dither(x, y, v);
            }
          }

          // Stacked stone/book pedestal base
          rect(24, 65, 96, 5, 7);
          rect(26, 66, 92, 2, 0);
          rect(16, 70, 112, 11, 8);
          rect(18, 71, 108, 2, 5);

          // Finely shaded monolithic USB drive
          const bob = step % 4 === 2 ? -1 : 0;
          const top = 12 + bob;
          // Metallic USB-A connector
          rect(63, top, 18, 12, 6);
          rect(64, top + 1, 16, 10, 0);
          rect(65, top + 2, 14, 8, 2);
          rect(67, top + 4, 3, 3, 7);
          rect(74, top + 4, 3, 3, 7);
          rect(64, top + 1, 16, 1, 0);
          // Collar
          rect(59, top + 12, 26, 3, 8);
          rect(60, top + 12, 24, 1, 5);
          // Main obsidian drive casing with left-side bevel highlight
          rect(56, top + 15, 32, 37, 8);
          rect(57, top + 16, 30, 35, 7);
          rect(57, top + 16, 2, 35, 5);
          rect(58, top + 16, 28, 1, 3);
          // Etched Pergamon temple mark in crisp paper white
          rect(66, top + 24, 12, 2, 0);
          rect(67, top + 27, 2, 11, 0);
          rect(71, top + 27, 2, 11, 0);
          rect(75, top + 27, 2, 11, 0);
          rect(66, top + 39, 12, 2, 3);
          // Status LED & lanyard eyelet
          rect(71, top + 44, 2, 2, 0);
          rect(68, top + 48, 8, 2, 8);

          // Drifting archival dust motes
          px(42, 22 + (step % 4), 7);
          px(102, 28 - (step % 4), 7);
          px(48, 46 - (step % 3), 6);
          px(96, 42 + (step % 3), 6);
        } else if (kind === 'boot') {
          // Ground desk horizon
          rect(0, 62, W, 19, 4);
          for (let y = 62; y < H; y += 1) {
            for (let x = 0; x < W; x += 1) dither(x, y, 4.2 + ((y - 62) / 19) * 2.2);
          }

          // Laptop lid / display centered-left on desk
          rect(24, 16, 76, 44, 8);
          rect(25, 17, 74, 42, 7);
          rect(25, 17, 74, 1, 5);
          // Crisp paper-white library screen
          rect(29, 21, 66, 34, 0);
          // Mini header bar + Pergamon mark inside screen
          rect(29, 21, 66, 6, 7);
          rect(32, 23, 4, 2, 0);
          rect(38, 23, 12, 2, 3);
          // Search bar with subtle blinking cursor
          rect(34, 30, 56, 5, 1);
          rect(34, 30, 56, 1, 3);
          rect(37, 32, 16, 1, 6);
          if (step % 2 === 0) rect(54, 31, 1, 3, 7);
          // Two-column archival index lines on screen
          rect(34, 39, 24, 2, 6);
          rect(34, 43, 21, 1, 4);
          rect(34, 46, 23, 1, 4);
          rect(34, 49, 18, 1, 4);
          rect(63, 39, 24, 2, 6);
          rect(63, 43, 22, 1, 4);
          rect(63, 46, 20, 1, 4);
          rect(63, 49, 23, 1, 4);

          // Laptop base / keyboard deck
          rect(16, 60, 92, 5, 8);
          rect(17, 60, 90, 2, 6);
          rect(19, 60, 86, 1, 4);
          rect(54, 61, 16, 1, 3);

          // USB flash drive plugged directly into the right side of the laptop base
          rect(107, 60, 5, 4, 3);
          rect(108, 61, 3, 2, 0);
          rect(112, 59, 18, 6, 8);
          rect(113, 60, 16, 4, 7);
          rect(113, 60, 16, 1, 5);
          // Subtle activity LED on the plugged-in USB stick
          rect(125, 61, 2, 2, step % 2 === 0 ? 0 : 4);
        } else if (kind === 'vault') {
          // Ground plinth
          rect(0, 64, W, 17, 6);
          for (let y = 64; y < H; y += 1) {
            for (let x = 0; x < W; x += 1) dither(x, y, 4.8 + ((y - 64) / 17) * 2.6);
          }

          // Carved stone archival monolith / vault block
          rect(42, 12, 60, 52, 8);
          rect(43, 13, 58, 50, 7);
          rect(43, 13, 2, 50, 5);
          rect(43, 13, 58, 2, 4);
          // Recessed inner tablet face
          rect(48, 18, 48, 40, 6);
          for (let y = 19; y < 57; y += 1) {
            for (let x = 49; x < 95; x += 1) {
              dither(x, y, 5.4 + ((x - 49) / 46) * 1.4);
            }
          }
          // Stepped plinth base
          rect(36, 60, 72, 4, 8);
          rect(37, 60, 70, 1, 4);

          // Shimmering BLAKE3 hash bit-grid etched along lower tablet
          for (let r = 0; r < 3; r += 1) {
            for (let c = 0; c < 14; c += 1) {
              const lit = ((c * 5 + r * 3 + step) % 4) === 0;
              rect(52 + c * 3, 45 + r * 3, 2, 2, lit ? 0 : 4);
            }
          }

          // Verification scanline sweep
          const scanY = 19 + ((step * 4) % 24);
          for (let x = 49; x < 95; x += 2) px(x, scanY, 3);

          // Crisp paper-white verification seal checkmark
          for (let i = 0; i < 6; i += 1) {
            rect(62 + i, 30 + i, 2, 2, 0);
          }
          for (let i = 0; i < 12; i += 1) {
            rect(68 + i, 35 - i, 2, 2, 0);
          }
        }

        ctx.putImageData(img, 0, 0);
      };
    };

    const drawers = canvases.map(makeDrawer).filter(Boolean);
    drawers.forEach((d) => d(0));
    if (prefersReducedMotion()) return;

    let lastStep = 0;
    const loop = (t) => {
      const step = Math.floor(t / 380);
      if (!document.hidden && step !== lastStep) {
        lastStep = step;
        drawers.forEach((d) => d(step));
      }
      window.requestAnimationFrame(loop);
    };
    window.requestAnimationFrame(loop);
  }

  /**
   * Continuous Bayer-dithered dark pine & cypress forest treeline behind the
   * closing CTA and footer links (flows smoothly into #0C1C16 at the bottom).
   */
  function initCtaHorizon() {
    const canvas = document.getElementById('cta-horizon');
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
    const PAL = [
      [9, 22, 17],   // 0: deepest forest floor (#091611)
      [12, 28, 22],  // 1: #0C1C16 --forest-dark foreground pines
      [18, 41, 32],  // 2: #122920 --forest-deep mid pines
      [25, 56, 44],  // 3: #19382C --forest sky
      [34, 72, 57],  // 4: subtle distant mist haze
    ];

    const hash = (n) => {
      const x = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
      return x - Math.floor(x);
    };

    const render = () => {
      const rect = canvas.getBoundingClientRect();
      const pw = Math.max(160, Math.ceil((rect.width || window.innerWidth) / SCALE));
      const ph = Math.max(64, Math.ceil((rect.height || 360) / SCALE));
      canvas.width = pw;
      canvas.height = ph;
      const img = ctx.createImageData(pw, ph);
      const data = img.data;

      const set = (x, y, idx) => {
        if (x < 0 || x >= pw || y < 0 || y >= ph) return;
        const c = PAL[Math.max(0, Math.min(PAL.length - 1, idx))];
        const o = (y * pw + x) * 4;
        data[o] = c[0];
        data[o + 1] = c[1];
        data[o + 2] = c[2];
        data[o + 3] = 255;
      };

      // 1. Subtle nocturnal forest sky fading softly toward treeline haze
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

      // 2. Back layer of softer pine/cypress silhouettes (#122920)
      const backBase = Math.round(ph * 0.7);
      for (let x = 0; x < pw; x += 6) {
        const h = 10 + Math.floor(hash(x * 13.3) * 18);
        const r = Math.max(2, Math.round(h * 0.24));
        const cx = x + Math.floor(hash(x * 7.1) * 3);
        for (let dy = 0; dy < h; dy += 1) {
          const y = backBase - dy;
          const halfW = Math.round((1 - dy / h) * r + (dy % 2 === 0 ? 0.5 : 0));
          for (let tx = cx - halfW; tx <= cx + halfW; tx += 1) {
            set(tx, y, 2);
          }
        }
      }

      // 3. Foreground dense dark forest treeline (#0C1C16 -> #091611) flowing behind footer links
      const fgBase = Math.round(ph * 0.76);
      for (let x = 0; x < pw; x += 5) {
        const h = 9 + Math.floor(hash(x * 23.7 + 4) * 20);
        const r = Math.max(2, Math.round(h * 0.26));
        const cx = x + Math.floor(hash(x * 11.9) * 3);
        for (let dy = 0; dy < h; dy += 1) {
          const y = fgBase - dy;
          const halfW = Math.round((1 - dy / h) * r + (dy % 3 === 0 ? 0.6 : 0));
          for (let tx = cx - halfW; tx <= cx + halfW; tx += 1) {
            set(tx, y, 1);
          }
        }
      }

      // Solid dark forest floor below the treeline so footer links & big logo sit cleanly on dark green
      for (let y = fgBase; y < ph; y += 1) {
        const f = (y - fgBase) / Math.max(ph - fgBase, 1);
        for (let x = 0; x < pw; x += 1) {
          const v = 1.0 - f * 0.9;
          const idx = v > BAYER[y & 3][x & 3] ? 1 : 0;
          set(x, y, idx);
        }
      }

      ctx.putImageData(img, 0, 0);
    };

    render();
    window.addEventListener('resize', render, { passive: true });
  }

  /**
   * Scroll-drawn vertical progress rail and interactive Pergamon Imager preview in #setup.
   * Illuminates steps via IntersectionObserver and syncs with the 3-step Imager window.
   */
  function initSetupSwitcher() {
    const items = Array.from(document.querySelectorAll('.setup-rail-item[data-step]'));
    const fill = document.getElementById('setup-rail-fill');
    const tabs = Array.from(document.querySelectorAll('.imager-tab[data-imager-tab]'));
    const screens = Array.from(document.querySelectorAll('.imager-screen[data-imager-screen]'));
    const gotoButtons = Array.from(document.querySelectorAll('[data-imager-goto]'));
    if (!items.length || !fill) return;

    const SCALES = [0.16, 0.56, 1];
    let current = 0;

    const showImagerStep = (idx, moveFocus) => {
      tabs.forEach((tab) => {
        const isCurrent = Number(tab.getAttribute('data-imager-tab')) === idx;
        tab.classList.toggle('is-active', isCurrent);
        tab.setAttribute('aria-selected', isCurrent ? 'true' : 'false');
        tab.setAttribute('tabindex', isCurrent ? '0' : '-1');
        if (isCurrent && moveFocus) tab.focus();
      });
      screens.forEach((screen) => {
        const isCurrent = Number(screen.getAttribute('data-imager-screen')) === idx;
        screen.hidden = !isCurrent;
      });
    };

    const applyState = (idx, syncImager) => {
      current = idx;
      items.forEach((el, i) => {
        el.classList.toggle('is-reached', i <= idx);
        el.classList.toggle('is-active', i === idx);
      });
      fill.style.transform = `scaleY(${SCALES[idx] ?? 1})`;
      if (syncImager) showImagerStep(idx, false);
    };

    const selectStep = (idx, moveFocus) => {
      if (Number.isNaN(idx) || idx < 0 || idx >= items.length) return;
      applyState(idx, false);
      showImagerStep(idx, moveFocus);
    };

    tabs.forEach((tab, index) => {
      tab.addEventListener('click', () => {
        selectStep(Number(tab.getAttribute('data-imager-tab')), false);
      });
      tab.addEventListener('keydown', (e) => {
        let nextIndex = null;
        if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
          nextIndex = (index + 1) % tabs.length;
        } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
          nextIndex = (index - 1 + tabs.length) % tabs.length;
        } else if (e.key === 'Home') {
          nextIndex = 0;
        } else if (e.key === 'End') {
          nextIndex = tabs.length - 1;
        }
        if (nextIndex !== null) {
          e.preventDefault();
          selectStep(nextIndex, true);
        }
      });
    });

    gotoButtons.forEach((btn) => {
      btn.addEventListener('click', () => {
        selectStep(Number(btn.getAttribute('data-imager-goto')), false);
      });
    });

    items.forEach((item) => {
      item.addEventListener('click', () => {
        selectStep(Number(item.getAttribute('data-step')), false);
      });
    });

    if (prefersReducedMotion() || !('IntersectionObserver' in window)) {
      applyState(items.length - 1, false);
      showImagerStep(0, false);
      return;
    }

    applyState(0, true);

    const io = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          if (!entry.isIntersecting) return;
          const idx = Number(entry.target.getAttribute('data-step'));
          if (!Number.isNaN(idx) && idx !== current) {
            applyState(idx, true);
          }
        });
      },
      { rootMargin: '-32% 0px -48% 0px', threshold: 0 }
    );

    items.forEach((item) => io.observe(item));
  }

  /**
   * Interactive retro CRT monitor screen switcher in #inside.
   */
  function initInsidePreview() {
    const tabs = Array.from(document.querySelectorAll('.inside-cell[role="tab"]'));
    const img = document.getElementById('inside-screen-img');
    const urlEl = document.getElementById('inside-screen-url');
    const statusEl = document.getElementById('inside-screen-status');
    const panel = document.getElementById('inside-screen-panel');
    if (!tabs.length || !img) return;

    // Preload all preview screenshots so switching tabs feels instant.
    tabs.forEach((tab) => {
      const src = tab.getAttribute('data-screen-src');
      if (!src) return;
      const preload = new Image();
      preload.src = src;
    });

    let swapTimer = null;

    const activate = (tab, moveFocus) => {
      const nextSrc = tab.getAttribute('data-screen-src');
      const nextUrl = tab.getAttribute('data-screen-url');
      const nextStatus = tab.getAttribute('data-screen-status');
      const nextAlt = tab.getAttribute('data-screen-alt');

      tabs.forEach((item) => {
        const active = item === tab;
        item.classList.toggle('is-active', active);
        item.setAttribute('aria-selected', active ? 'true' : 'false');
        item.setAttribute('tabindex', active ? '0' : '-1');
      });

      if (panel && tab.id) panel.setAttribute('aria-labelledby', tab.id);
      if (urlEl && nextUrl) urlEl.textContent = nextUrl;
      if (statusEl && nextStatus) statusEl.textContent = nextStatus;

      if (nextSrc && img.getAttribute('src') !== nextSrc) {
        if (swapTimer) {
          window.clearTimeout(swapTimer);
          swapTimer = null;
        }
        if (prefersReducedMotion()) {
          img.src = nextSrc;
          if (nextAlt) img.alt = nextAlt;
        } else {
          img.classList.add('is-swapping');
          swapTimer = window.setTimeout(() => {
            img.src = nextSrc;
            if (nextAlt) img.alt = nextAlt;
            img.classList.remove('is-swapping');
            swapTimer = null;
          }, 90);
        }
      }

      if (moveFocus) tab.focus();
    };

    tabs.forEach((tab, index) => {
      tab.addEventListener('click', () => activate(tab, false));

      tab.addEventListener('keydown', (e) => {
        let nextIndex = null;
        if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
          nextIndex = (index + 1) % tabs.length;
        } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
          nextIndex = (index - 1 + tabs.length) % tabs.length;
        } else if (e.key === 'Home') {
          nextIndex = 0;
        } else if (e.key === 'End') {
          nextIndex = tabs.length - 1;
        }
        if (nextIndex !== null) {
          e.preventDefault();
          activate(tabs[nextIndex], true);
        }
      });
    });
  }

  /**
   * Copy CLI command buttons (.cmd-copy).
   */
  function initCopyButtons() {
    const buttons = document.querySelectorAll('.cmd-copy[data-copy-target]');
    buttons.forEach((button) => {
      let timer = null;
      const setStatus = (msg) => {
        const host = button.closest('.setup-terminal, .cmd-item') || button.parentElement;
        const statusEl = host?.querySelector('.cmd-status');
        if (!statusEl) return;
        statusEl.textContent = msg;
        if (timer) window.clearTimeout(timer);
        timer = window.setTimeout(() => {
          statusEl.textContent = '';
          timer = null;
        }, 2500);
      };

      button.addEventListener('click', async () => {
        const target = document.getElementById(button.getAttribute('data-copy-target') || '');
        const text = (target?.textContent || '').trim();
        if (!text) return setStatus('Copy failed. Select the command manually.');
        try {
          await navigator.clipboard.writeText(text);
          setStatus('Copied to clipboard');
        } catch (_err) {
          setStatus('Copy failed. Select the command manually.');
        }
      });
    });
  }

  /**
   * Interactive Pack & Source Catalogue (#catalogue).
   * Enhances static HTML with category tabs, media tier size preview,
   * live multi-word filtering, and expand/collapse controls.
   */
  function initCatalogue() {
    const section = document.getElementById('catalogue');
    if (!section) return;

    const tabs = Array.from(section.querySelectorAll('.catalogue-tab[data-tab]'));
    const panels = Array.from(section.querySelectorAll('.catalogue-panel[data-panel]'));
    const tierButtons = Array.from(section.querySelectorAll('.catalogue-tier[data-tier]'));
    const tierGroup = document.getElementById('catalogue-tiers');
    const searchInput = document.getElementById('catalogue-search');
    const statusEl = document.getElementById('catalogue-status');
    const toggleAllBtn = document.getElementById('catalogue-toggle-all');
    const emptyEl = document.getElementById('catalogue-empty');
    const clearSearchBtn = document.getElementById('catalogue-clear-search');
    const pillars = Array.from(section.querySelectorAll('.catalogue-pillar'));
    const sizedEls = Array.from(section.querySelectorAll('[data-size-diagrams]'));

    const TIER_TOTALS = {
      diagrams: '125.1 GB in Diagrams tier (231.8 GB +Photos · 473.0 GB +Video)',
      standard: '231.8 GB in +Photos tier (125.1 GB Diagrams · 473.0 GB +Video)',
      full: '473.0 GB in +Video tier (125.1 GB Diagrams · 231.8 GB +Photos)',
    };

    let activeTab = 'packs';
    let activeTier = 'diagrams';

    const updateToggleAllLabel = () => {
      if (!toggleAllBtn) return;
      const visiblePillars = pillars.filter((p) => !p.hidden);
      const anyClosed = visiblePillars.some((p) => !p.open);
      toggleAllBtn.textContent = anyClosed ? 'Expand all pillars' : 'Collapse all pillars';
    };

    const applyTier = (tier) => {
      activeTier = tier;
      const attr = `data-size-${tier}`;
      sizedEls.forEach((el) => {
        const val = el.getAttribute(attr);
        if (val) el.textContent = val;
      });
      tierButtons.forEach((btn) => {
        const isCurrent = btn.getAttribute('data-tier') === tier;
        btn.classList.toggle('is-active', isCurrent);
        btn.setAttribute('aria-pressed', String(isCurrent));
      });
    };

    const applyFilterAndTabs = () => {
      const rawQuery = (searchInput?.value || '').trim();
      const terms = rawQuery ? rawQuery.toLowerCase().split(/\s+/).filter(Boolean) : [];
      const isSearching = terms.length > 0;

      const matchesItem = (el) => {
        if (!isSearching) return true;
        const haystack = `${el.getAttribute('data-search') || ''} ${el.textContent || ''}`.toLowerCase();
        return terms.every((t) => haystack.includes(t));
      };

      let visibleCount = 0;
      let broadened = false;

      const evaluatePanel = (panel) => {
        const panelKey = panel.getAttribute('data-panel');
        let panelMatches = 0;

        if (panelKey === 'packs') {
          pillars.forEach((pillar) => {
            const entries = Array.from(pillar.querySelectorAll('.catalogue-entry'));
            let pillarMatches = 0;
            entries.forEach((entry) => {
              const ok = matchesItem(entry);
              entry.hidden = !ok;
              if (ok) pillarMatches += 1;
            });
            pillar.hidden = pillarMatches === 0;
            if (isSearching && pillarMatches > 0) {
              pillar.open = true;
            }
            panelMatches += pillarMatches;
          });
        } else {
          const rows = Array.from(panel.querySelectorAll('.catalogue-row'));
          rows.forEach((row) => {
            const ok = matchesItem(row);
            row.hidden = !ok;
            if (ok) panelMatches += 1;
          });
        }

        return panelMatches;
      };

      panels.forEach((panel) => {
        const panelKey = panel.getAttribute('data-panel');
        const panelEnabled = activeTab === 'all' || activeTab === panelKey;
        if (!panelEnabled) {
          panel.hidden = true;
          return;
        }
        const panelMatches = evaluatePanel(panel);
        panel.hidden = isSearching && panelMatches === 0;
        visibleCount += panelMatches;
      });

      if (isSearching && visibleCount === 0 && activeTab !== 'all') {
        panels.forEach((panel) => {
          const panelMatches = evaluatePanel(panel);
          panel.hidden = panelMatches === 0;
          visibleCount += panelMatches;
        });
        if (visibleCount > 0) broadened = true;
      }

      if (emptyEl) {
        emptyEl.hidden = !(isSearching && visibleCount === 0);
      }

      if (tierGroup) {
        tierGroup.hidden = !broadened && (activeTab === 'maps' || activeTab === 'models');
      }

      if (toggleAllBtn) {
        const packsPanel = section.querySelector('#panel-packs');
        const showToggle = Boolean(packsPanel && !packsPanel.hidden && visibleCount > 0);
        toggleAllBtn.hidden = !showToggle;
        if (showToggle) updateToggleAllLabel();
      }

      if (statusEl) {
        if (isSearching) {
          const noun = visibleCount === 1 ? 'item' : 'items';
          const scope = broadened ? ' across all categories' : '';
          statusEl.textContent = `${visibleCount} ${noun} matching "${rawQuery}"${scope}`;
        } else if (activeTab === 'packs') {
          statusEl.textContent = `21 knowledge packs · ${TIER_TOTALS[activeTier]}`;
        } else if (activeTab === 'maps') {
          statusEl.textContent = '7 offline OpenStreetMap regions · 75.0 GB worldwide · ODbL-1.0';
        } else if (activeTab === 'languages') {
          statusEl.textContent = '8 languages · English base plus 7 localized core packs';
        } else if (activeTab === 'models') {
          statusEl.textContent = '8 Library Keeper tiers (Tier 0–4) plus 3 offline specialist models';
        } else {
          statusEl.textContent = `47 catalogue entries across packs, maps, languages, and Keeper AI · ${TIER_TOTALS[activeTier]}`;
        }
      }
    };

    const selectTab = (tabKey) => {
      activeTab = tabKey;
      tabs.forEach((tab) => {
        const isCurrent = tab.getAttribute('data-tab') === tabKey;
        tab.classList.toggle('is-active', isCurrent);
        tab.setAttribute('aria-selected', String(isCurrent));
      });
      applyFilterAndTabs();
    };

    tabs.forEach((tab, index) => {
      tab.addEventListener('click', () => {
        selectTab(tab.getAttribute('data-tab') || 'packs');
      });
      tab.addEventListener('keydown', (e) => {
        if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft') return;
        e.preventDefault();
        const nextIdx = e.key === 'ArrowRight'
          ? (index + 1) % tabs.length
          : (index - 1 + tabs.length) % tabs.length;
        tabs[nextIdx].focus();
        selectTab(tabs[nextIdx].getAttribute('data-tab') || 'packs');
      });
    });

    tierButtons.forEach((btn) => {
      btn.addEventListener('click', () => {
        applyTier(btn.getAttribute('data-tier') || 'diagrams');
        applyFilterAndTabs();
      });
    });

    if (searchInput) {
      searchInput.addEventListener('input', () => {
        if (!searchInput.value.trim()) {
          pillars.forEach((p, idx) => {
            p.open = idx === 0;
          });
        }
        applyFilterAndTabs();
      });
    }

    if (clearSearchBtn && searchInput) {
      clearSearchBtn.addEventListener('click', () => {
        searchInput.value = '';
        pillars.forEach((p, idx) => {
          p.open = idx === 0;
        });
        applyFilterAndTabs();
        searchInput.focus();
      });
    }

    if (toggleAllBtn) {
      toggleAllBtn.addEventListener('click', () => {
        const visiblePillars = pillars.filter((p) => !p.hidden);
        const shouldOpen = visiblePillars.some((p) => !p.open);
        visiblePillars.forEach((p) => {
          p.open = shouldOpen;
        });
        updateToggleAllLabel();
      });
    }

    pillars.forEach((p) => {
      p.addEventListener('toggle', updateToggleAllLabel);
    });

    applyTier('diagrams');
    selectTab('packs');
  }

  /**
   * Detect visitor OS to highlight the matching Pergamon Imager download card
   * and personalize the primary Download CTA label.
   */
  function initImagerDownloads() {
    const ua = (navigator.userAgent || '').toLowerCase();
    const plat = (navigator.platform || '').toLowerCase();
    let osKey = null;
    let osLabel = null;
    if (plat.includes('mac') || ua.includes('mac os')) {
      osKey = 'macos';
      osLabel = 'macOS';
    } else if (plat.includes('win') || ua.includes('windows')) {
      osKey = 'windows';
      osLabel = 'Windows';
    } else if (plat.includes('linux') || ua.includes('linux')) {
      osKey = 'linux';
      osLabel = 'Linux';
    }
    if (!osKey) return;

    const cards = Array.from(document.querySelectorAll('.download-card[data-os]'));
    cards.forEach((card) => {
      card.classList.toggle('is-detected', card.getAttribute('data-os') === osKey);
    });

    const heroBtn = document.getElementById('hero-download-btn');
    if (heroBtn) heroBtn.textContent = `Download Imager for ${osLabel}`;
    const ctaBtn = document.getElementById('cta-download-btn');
    if (ctaBtn) ctaBtn.textContent = `Download Imager for ${osLabel}`;
  }

  const init = () => {
    initPergamonHillScene();
    initPillarArt();
    initCtaHorizon();
    initInsidePreview();
    initSetupSwitcher();
    initImagerDownloads();
    initTaglineReveal();
    initMobileMenu();
    initActiveNav();
    initCopyButtons();
    initCatalogue();
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init, { once: true });
  } else {
    init();
  }
})();
