import { pageSlugs } from 'darjeeling/mdx';
import { docsRoutes, route } from 'darjeeling/routes';
import { darjeeling, frontmatterSchema } from 'darjeeling/vite';
import { defineConfig } from 'vite';

export const collections = {
  guides: { dir: 'content/guides', schema: frontmatterSchema },
};

const docSlugs = pageSlugs(import.meta.dirname, 'content/docs');
const guideSlugs = pageSlugs(import.meta.dirname, 'content/guides');

const routes = [
  route('docs/*', 'routes/docs.tsx', {
    id: 'nub/docs',
    prerender: docSlugs.map((slug) => (slug ? `/docs/${slug}` : '/docs')),
  }),
  route('guides/*', 'routes/guides.tsx', {
    id: 'nub/guides',
    prerender: guideSlugs.map((slug) => (slug ? `/guides/${slug}` : '/guides')),
  }),
  ...docSlugs.map((slug) =>
    route(`docs/${slug || 'index'}.md`, 'routes/markdown.ts', {
      id: `nub/md/docs/${slug || 'index'}`,
    }),
  ),
  ...guideSlugs.map((slug) =>
    route(`guides/${slug || 'index'}.md`, 'routes/markdown.ts', {
      id: `nub/md/guides/${slug || 'index'}`,
    }),
  ),
  route('docs/search.json', 'routes/search.ts', { id: 'nub/search' }),
  route('docs/sections.json', 'routes/sections.ts', { id: 'nub/sections' }),
  route('docs/llms.txt', 'routes/llms.ts', { id: 'nub/llms' }),
  route('docs/sitemap.xml', 'routes/sitemap.ts', { id: 'nub/sitemap' }),
  ...docsRoutes({
    page: false,
    markdown: false,
    llms: false,
    sitemap: false,
    robots: false,
    manifest: false,
    og: false,
  }),
];

export default defineConfig({
  plugins: darjeeling({
    mdx: async (environment) => (await import('./lib/mdx-options.ts')).mdxOptions(environment),
    collections,
    root: 'app/root.tsx',
    routes,
  }),
  build: {
    assetsDir: 'docs/_assets',
  },
  server: { host: '127.0.0.1', port: 3420 },
});
