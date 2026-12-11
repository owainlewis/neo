// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export default defineConfig({
  site: 'https://neoharness.dev',
  integrations: [
    starlight({
      title: 'Neo',
      description:
        'A minimal, fast coding agent written in Rust with customizable prompts, one default bash tool, editable native transcripts, and zero-VM plugins.',
      favicon: '/favicon.svg',
      social: [
        {
          icon: 'github',
          label: 'GitHub',
          href: 'https://github.com/owainlewis/neo',
        },
      ],
      editLink: {
        baseUrl: 'https://github.com/owainlewis/neo/edit/main/website/',
      },
      customCss: ['./src/styles/custom.css'],
      pagination: false,
      sidebar: [
        {
          label: 'Get started',
          items: [
            { label: 'Install', slug: 'docs/install' },
            { label: 'Quick start', slug: 'docs/quick-start' },
          ],
        },
        {
          label: 'Guides',
          items: [
            { label: 'Customization & plugins', slug: 'docs/customization' },
            { label: 'CLI & TUI reference', slug: 'docs/cli' },
            { label: 'Safety & boundaries', slug: 'docs/safety' },
          ],
        },
        {
          label: 'Design & internals',
          items: [
            { label: 'Mission & non-goals', slug: 'docs/mission' },
            { label: 'Architecture', slug: 'docs/architecture' },
            { label: 'Engineering principles', slug: 'docs/principles' },
          ],
        },
      ],
    }),
  ],
});
