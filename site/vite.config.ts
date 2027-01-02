import { readFileSync } from 'node:fs';
import { pageFileFor, pageSlugs } from 'darjeeling/mdx';
import { docsRoutes, route } from 'darjeeling/routes';
import { darjeeling, frontmatterSchema } from 'darjeeling/vite';
import { defineConfig } from 'vite';
import { z } from 'zod';
import { functions } from './lib/vite-functions.ts';
import { omitUnpublished } from './lib/vite-unpublished.ts';

/** Exported so that `collections/server` and `collections/browser` are typed from it. */
export const collections = {
  guides: { dir: 'content/guides', schema: frontmatterSchema },
  blog: {
    dir: 'content/blog',
    schema: frontmatterSchema.extend({
      author: z.string(),
      // A date, or a UTC timestamp to order posts of one day.
      date: z.iso.date().or(z.iso.datetime()),
      // The title a visit to `/blog/<slug>?hn` gets (app/routes/blog-post.tsx).
      hnTitle: z.string().optional(),
    }),
  },
};

const docs = pageSlugs(import.meta.dirname, 'content/docs');
const guides = pageSlugs(import.meta.dirname, 'content/guides');
const posts = pageSlugs(import.meta.dirname, 'content/blog');
/** Posts with a second title, each built a second time under it; vercel.json sends `?hn` there, and to the post itself for one without. */
const hnPosts = posts.filter((slug) => /^hnTitle:/m.test(readFileSync(pageFileFor(slug, import.meta.dirname, 'content/blog'), 'utf8')));

const address = (section: string, slug: string) => (slug ? `/${section}/${slug}` : `/${section}`);
/** A route for each page's file, `docs/run.md`: a pattern with a parameter can't end in an extension. */
const files = (file: string, slugs: string[], name: (slug: string) => string) => slugs.map((slug) => route(name(slug), file, { id: `nub/${name(slug)}` }));

// Every address of the site, each written to a file at build time. vercel.json adds what a file can't
// answer: redirects, Markdown for an agent that asks for it, and the functions of `api/`.
const routes = [
  route('', 'routes/home.tsx', { id: 'nub/home' }),
  route('schema', 'routes/schema.tsx', { id: 'nub/schema' }),

  route('blog', 'routes/blog.tsx', { id: 'nub/blog' }),
  route('blog/:slug', 'routes/blog-post.tsx', { id: 'nub/post', prerender: posts.map((slug) => `/blog/${slug}`) }),
  route('blog/hn/:slug', 'routes/blog-post.tsx', { id: 'nub/post-hn', prerender: hnPosts.map((slug) => `/blog/hn/${slug}`) }),
  ...files('routes/blog-markdown.ts', posts, (slug) => `llms/blog/${slug}.mdx`),

  route('docs/*', 'routes/docs.tsx', { id: 'nub/docs', prerender: docs.map((slug) => address('docs', slug)) }),
  route('guides/*', 'routes/guides.tsx', { id: 'nub/guides', prerender: guides.map((slug) => address('guides', slug)) }),
  ...files('routes/markdown.ts', docs, (slug) => `docs/${slug || 'index'}.md`),
  ...files('routes/markdown.ts', guides, (slug) => `guides/${slug || 'index'}.md`),
  route('docs/search.json', 'routes/search.ts', { id: 'nub/search' }),
  route('docs/sections.json', 'routes/sections.ts', { id: 'nub/sections' }),
  route('docs/llms.txt', 'routes/llms.ts', { id: 'nub/llms-full' }),
  route('docs/sitemap.xml', 'routes/docs-sitemap.ts', { id: 'nub/docs-sitemap' }),

  route('opengraph-image.png', 'routes/opengraph-image.ts', { id: 'nub/opengraph-image' }),
  ...docsRoutes({
    page: false,
    markdown: false,
    og: false,
    llms: 'routes/llms-index.ts',
    sitemap: 'routes/sitemap.ts',
    robots: 'routes/robots.ts',
    manifest: 'routes/manifest.ts',
  }),
];

export default defineConfig({
  plugins: [
    omitUnpublished(['content/docs', ...Object.values(collections).map(({ dir }) => dir)]),
    ...darjeeling({
      mdx: async (environment) => (await import('./lib/mdx-options.ts')).mdxOptions(environment),
      collections,
      root: 'app/root.tsx',
      routes,
    }),
    functions({ '/og': 'api/og.mjs', '/stars.svg': 'api/stars.mjs' }),
  ],
  build: { assetsDir: '_assets' },
  server: { host: '127.0.0.1', port: 3420 },
});
