# Yap — design system (incumbent, extracted from code)

Tokens live in `src/tokens.css` — the single source for app + pill. Fonts are
self-hosted in `public/fonts/` (`src/fonts.css`); never re-add CDN font links.

| Token | Value | Use |
|---|---|---|
| `--ink` | `#231e17` | bg / text on yellow |
| `--yellow` | `#fcf300` | primary surface / brand |
| `--blue` | `#058ed9` | recording/active accent |
| `--red` | `#ff5b5b` | errors |
| `--font-display` | Cherry Bomb One | titles, pill labels |
| `--font-sans` | Poppins | body/UI |

Style: neo-brutalist — 2.5–3px ink borders, hard offset shadows (`3px 3px 0 var(--ink)`),
slight rotations, bounce easing `cubic-bezier(0.34,1.56,0.64,1)`, dot-grid background.
State colours: idle yellow, recording blue, transcribing pale yellow, done blue, error red.

Rules:
- New setting blocks: use class `alt` for the yellow variant — never `:nth-of-type`.
- Interactive elements need `:focus-visible` (global in `src/app.css`) and `aria-pressed`/`role="switch"` where applicable.
- All animation must respect `prefers-reduced-motion` (global guard in `src/app.css`).
- The pill is Operate-mode UI: timer + real level only, no decoration beyond the two-ball loader.
