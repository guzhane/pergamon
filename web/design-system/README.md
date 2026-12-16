# Pergamon Design System

Zero-build CSS tokens (`tokens.css`) and reusable components (`components.css`) for Pergamon. Built around archival rag paper, gall ink, deep oxide forest, strict 90° geometry (`border-radius: 0`), `400`/`500` weight restraint, and a `6×12px` character-cell grid.

## Usage

Include `tokens.css` before `components.css` in your HTML `<head>`:

```html
<link rel="stylesheet" href="../design-system/tokens.css" />
<link rel="stylesheet" href="../design-system/components.css" />
```

---

## 1. Token Groups (`tokens.css`)

### Neutral Archival Ramp
| Token | Value | Purpose |
| :--- | :--- | :--- |
| `--paper` | `#F5F1E8` | Primary light ground |
| `--paper-2` | `#EFEADE` | Recessed light surface (e.g., `.cmd-bar`) |
| `--vellum` | `#E8E1D2` | Tinted surface band / card surface |
| `--vellum-hover` | `#DDD5C2` | Hover state on vellum surfaces |
| `--rule` | `#CFC6B2` | `1px` hairline dividers on light/vellum grounds |
| `--ink-muted` | `#524D44` | Secondary copy |
| `--ink-soft` | `#6E685D` | Captions and metadata |
| `--ink` | `#161512` | Primary gall-ink text |

### Oxide Forest Ramp & Highlight
| Token | Value | Purpose |
| :--- | :--- | :--- |
| `--forest-100` | `#E4ECE8` | Hover link tint on `.inverse` |
| `--forest-200` | `#C5D6CD` | Secondary text on `.inverse` |
| `--forest-300` | `#8FA99C` | Muted text / subtle rules on `.inverse` |
| `--forest-400` | `#4A6B5C` | Hairline borders on `.inverse` |
| `--forest` | `#19382C` | Primary accent, primary button fill, `.inverse` ground |
| `--forest-deep` | `#122920` | Primary button hover, `.cmd-bar` on `.inverse` |
| `--forest-dark` | `#0C1C16` | Primary button active |
| `--parchment-glow` | `#F2E8CF` | Ethereal highlight for scroll-descending drive & light shaft |

### Semantic Status Pairs
`--ok` / `--ok-tint`, `--warn` / `--warn-tint`, `--err` / `--err-tint`.

### Polarity-Aware Aliases
Components consume `--bg`, `--surface`, `--surface-hover`, `--fg`, `--fg-muted`, `--fg-soft`, `--border`, `--accent`, `--accent-hover`, `--accent-active`, `--accent-fg`, `--link`, `--link-hover`, `--focus-ring`, `--cmd-bg`, `--cmd-border`. These flip automatically inside `.band-paper`, `.band-vellum`, and `.band-inverse` / `.inverse`.

### Typography, Layout & Motion
- **Fonts**: `--font-sans` (`Geist` + system fallbacks), `--font-mono` (`Geist Mono` + monospace fallbacks, `tabular-nums`). Weights: `--weight-regular` (`400`), `--weight-medium` (`500`). Never italic.
- **Fluid scale**: `--text-h1` (`40px..72px`), `--text-h2` (`30px..48px`), `--text-h3` (`22px..32px`), `--text-body` (`16px..18px`), `--text-sm` (`14px..15px`), `--text-xs` (`12px`).
- **Leading & tracking**: `--leading-display`, `--leading-heading`, `--leading-tight`, `--leading-body`; `--tracking-h1`, `--tracking-h2`, `--tracking-h3`.
- **Layout & grid**: `--container` (`1200px`), `--container-prose` (`720px`), `--page-pad` (`16px` / `32px` / `64px`), `--section-pad` (`64px` / `96px`), `--gutter` (`16px` / `24px`), `--tap` (`48px` / `52px`), `--radius` (`0px`), `--cw` (`6px`), `--ch` (`12px`).
- **Motion**: `--ease` (`cubic-bezier(0.37, 0, 0.63, 1)`), `--dur-fast` (`120ms`), `--dur-med` (`240ms`), `--dur-slow` (`420ms`), `--steps-6`, `--steps-12` (zeroed under `prefers-reduced-motion: reduce`).

---

## 2. Band Polarity & Layout Classes (`components.css`)

- **Containers**: `.wrap` (`1200px`), `.wrap-prose` (`720px`), `.sr-only`, `.skip-link`.
- **Bands**: `.band` (vertical section padding), `.band-paper`, `.band-vellum`, `.band-inverse` (or `.inverse`).
- **Dividers & Matrices**: `.hairline` (`1px` horizontal rule), `.rail-grid` (1px hairline-bordered cell matrix; combine with `.grid-2` or `.grid-3`).
- **Grids**: `.grid-2` (2 cols `>=768px`), `.grid-3` (2 cols `>=768px`, 3 cols `>=960px`), `.split-5-7` (`5fr 7fr` `>=900px`), `.split-4-8` (`4fr 8fr` `>=900px`).

---

## 3. Component Classes (`components.css`)

- **Header & Nav**: `.site-head`, `.head-brand`, `.head-nav`, `.head-link` (underline `1px -> 2px` on hover), `.menu-trigger`, `.menu-drawer`.
- **Buttons & Links**: `.btn`, `.btn-primary`, `.btn-secondary`, `.btn-sm`, `.text-link` (`1px -> 2px` underline on hover).
- **Archival Cards**: `.cell-card` (flat `1px`-bordered card), `.cell-card-interactive` (hover tint).
- **Specification List**: `.spec-list` (`<dl>`) containing `.spec-row` (`<dt>` label + `<dd>` tabular mono value).
- **Command Bar**: `.cmd-bar` containing `.cmd-prompt` (`$`), `.cmd-code`, `.cmd-copy` (right-aligned copy button), and `.cmd-status`.
- **Disclosure**: `<details class="disclosure">` with `<summary>`, `.disclosure-chevron`, and `.disclosure-body`.
- **ASCII Canvas**: `.ascii-canvas` (`image-rendering: pixelated`).
- **Status Footer**: `.status-footer`, `.status-footer-inner`, `.status-footer-group`, `.status-badge`.
- **Secondary Doc Pages**: `.doc-page`, `.back-link`, `.doc-prose`.
- **Motion Utilities**: `.motion-step-6`, `.motion-step-12`.
