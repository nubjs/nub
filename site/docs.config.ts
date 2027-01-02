import { defineSite } from 'darjeeling/site';
import { ORIGIN } from './lib/nav.ts';

export default defineSite({
  name: 'Nub',
  url: ORIGIN,
  repo: 'https://github.com/nubjs/nub',
  title: 'Documentation — Nub',
  pageTitle: (title) => `${title} — Nub`,
  description:
    'Nub is a TypeScript-first toolkit for Node.js: run TypeScript files on stock Node, a faster npm run, a pnpm-compatible package manager, and a built-in Node version manager. No lock-in.',
  color: '#100f0d',
  footer: '',
  // api/section.mjs answers `?section=` with the section's own link preview.
  sectionLinks: true,
  pageUrl: (slug) => (slug ? `${ORIGIN}/docs/${slug}` : `${ORIGIN}/docs`),
});
