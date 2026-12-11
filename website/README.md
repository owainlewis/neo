# Neo Website

Astro + [Starlight](https://starlight.astro.build) website and documentation for Neo v3 (`https://neoharness.dev`).

## Commands

```bash
bun install
bun run dev      # http://localhost:4321
bun run build    # syncs repo docs and builds static output in dist/
bun run preview  # serve built output locally
```

## Content layout

- `src/content/docs/index.mdx` + `src/components/LandingPage.astro` + `src/components/TerminalShowcase.astro`: custom landing page.
- `src/content/docs/docs/install.md`, `quick-start.md`, `cli.md`, `safety.md`: hand-written user guides.
- `src/content/docs/docs/{mission,customization,architecture,principles}.md`: generated at build time by `scripts/prepare-docs.mjs` directly from `../MISSION.md`, `../docs/customization.md`, `../docs/architecture.md`, and `../principles.md`. Do not edit those generated files directly.

## Deployment

GitHub Actions (`.github/workflows/docs-site.yml`) builds `website/dist` and deploys it to GitHub Pages whenever `website/**`, `docs/**`, `MISSION.md`, or `principles.md` changes on `main`.
