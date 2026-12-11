// Syncs canonical repository Markdown docs into Starlight content pages,
// adding frontmatter and rewriting relative repo links into site or GitHub URLs.
// Run automatically before `astro dev` and `astro build`.
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, posix, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const scriptsDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptsDir, '..');
const repoRoot = resolve(websiteDir, '..');
const docsOutDir = resolve(websiteDir, 'src/content/docs/docs');
const GITHUB_BLOB = 'https://github.com/owainlewis/neo/blob/main';

const SYNC_DOCS = [
  {
    source: 'MISSION.md',
    dest: 'mission.md',
    title: 'Mission & non-goals',
    description: 'Product vision, prioritized design principles, and explicit non-goals for Neo.',
  },
  {
    source: 'docs/customization.md',
    dest: 'customization.md',
    title: 'Customization & plugins',
    description:
      'Customize Neo system prompts, AGENTS.md, opt-in tools, zero-VM plugins, explicit-only skills, lazy MCP servers, hooks, and config.json.',
  },
  {
    source: 'docs/architecture.md',
    dest: 'architecture.md',
    title: 'Architecture',
    description:
      'Single-crate Rust module map, prompt and plugin pipeline, ~/.neo disk layout, and security boundaries.',
  },
  {
    source: 'principles.md',
    dest: 'principles.md',
    title: 'Engineering principles',
    description: 'Engineering standards, hard invariants, and quality bar for every change to Neo.',
  },
];

const SITE_ROUTE_BY_SOURCE = new Map(
  SYNC_DOCS.map((doc) => [doc.source, `/docs/${doc.dest.replace(/\.md$/, '')}/`]),
);

await mkdir(docsOutDir, { recursive: true });

for (const doc of SYNC_DOCS) {
  const raw = await readFile(resolve(repoRoot, doc.source), 'utf8');
  const body = stripLeadingH1(raw);
  const rewritten = rewriteLinks(body, doc.source);
  const frontmatter = [
    '---',
    `title: ${JSON.stringify(doc.title)}`,
    `description: ${JSON.stringify(doc.description)}`,
    `editUrl: ${JSON.stringify(`https://github.com/owainlewis/neo/edit/main/${doc.source}`)}`,
    '---',
    '',
  ].join('\n');

  await writeFile(resolve(docsOutDir, doc.dest), frontmatter + rewritten, 'utf8');
}

function stripLeadingH1(markdown) {
  return markdown.replace(/^#\s+.+\r?\n+/, '');
}

function rewriteLinks(content, sourcePath) {
  const sourceDir = posix.dirname(sourcePath);
  return content.replace(/\]\(([^)]+?)(#[^)]*)?\)/g, (full, target, anchor = '') => {
    if (
      target.startsWith('http://') ||
      target.startsWith('https://') ||
      target.startsWith('mailto:') ||
      target.startsWith('/') ||
      target.startsWith('#')
    ) {
      return full;
    }
    const normalized = posix.normalize(sourceDir === '.' ? target : posix.join(sourceDir, target));
    const siteRoute = SITE_ROUTE_BY_SOURCE.get(normalized);
    if (siteRoute) {
      return `](${siteRoute}${anchor})`;
    }
    return `](${GITHUB_BLOB}/${normalized}${anchor})`;
  });
}
