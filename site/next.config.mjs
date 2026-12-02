import { createMDX } from 'fumadocs-mdx/next';

const withMDX = createMDX();

const DOCS_ORIGIN = (
  process.env.DOCS_ORIGIN || 'https://nub-docs-pullfrog.vercel.app'
).replace(/\/$/, '');

// NOTE: do not pin `outputFileTracingRoot`/`turbopack.root` to this directory to
// silence Next's ambiguous-workspace-root warning. Commit 0d54774bc7 did that and
// 25 consecutive Vercel production deploys failed at "Deploying outputs".

/** @type {import('next').NextConfig} */
const config = {
  reactStrictMode: true,
  // Proxy static assets, Markdown files, search index, and client-router loader JSON
  // for `/docs/*` and `/guides/*` to the static Darjeeling deployment. Page requests
  // pass through `src/middleware.ts` first for `Accept: text/markdown` and `?section=`.
  async rewrites() {
    return [
      { source: '/docs', destination: `${DOCS_ORIGIN}/docs` },
      { source: '/docs/:path*', destination: `${DOCS_ORIGIN}/docs/:path*` },
      { source: '/guides', destination: `${DOCS_ORIGIN}/guides` },
      { source: '/guides/:path*', destination: `${DOCS_ORIGIN}/guides/:path*` },
      { source: '/__data/:path*', destination: `${DOCS_ORIGIN}/__data/:path*` },
      { source: '/llms-full.txt', destination: `${DOCS_ORIGIN}/docs/llms.txt` },
    ];
  },
  // Keep historical docs URLs and `/llms/docs/*.mdx` bookmarks working.
  async redirects() {
    return [
      { source: '/docs/running-files', destination: '/docs/runtime', permanent: true },
      { source: '/docs/files', destination: '/docs/runtime', permanent: true },
      { source: '/docs/running-scripts', destination: '/docs/run', permanent: true },
      { source: '/docs/runner', destination: '/docs/nubx', permanent: true },
      { source: '/docs/runner/run', destination: '/docs/run', permanent: true },
      { source: '/docs/runner/exec', destination: '/docs/nubx?section=nub-exec#nub-exec', permanent: true },
      { source: '/docs/runner/dlx', destination: '/docs/nubx?section=nub-dlx#nub-dlx', permanent: true },
      { source: '/docs/runner/:path*', destination: '/docs/nubx', permanent: true },
      { source: '/llms/docs/runner.mdx', destination: '/docs/nubx.md', permanent: true },
      { source: '/llms/docs/runner/run.mdx', destination: '/docs/run.md', permanent: true },
      { source: '/llms/docs/runner/:path*', destination: '/docs/nubx.md', permanent: true },
      { source: '/docs/managing-node', destination: '/docs/node', permanent: true },
      { source: '/docs/setup-nub', destination: '/docs/deployment/github-action', permanent: true },
      { source: '/docs/docker', destination: '/docs/deployment/docker', permanent: true },
      { source: '/docs/pm-shim', destination: '/docs/pm/pm-shim', permanent: true },
      { source: '/docs/guides/:path*', destination: '/guides/:path*', permanent: true },
      { source: '/docs/loader', destination: '/docs/standalone', permanent: true },
      { source: '/docs/install/extensions', destination: '/docs/install?section=packageextensions#packageextensions', permanent: true },
      { source: '/llms/docs/install/extensions.mdx', destination: '/docs/install.md', permanent: true },
      // Legacy per-page raw Markdown endpoints now served directly as `.md` by Darjeeling.
      { source: '/llms/docs.mdx', destination: '/docs/index.md', permanent: true },
      { source: '/llms/docs/:path*.mdx', destination: '/docs/:path*.md', permanent: true },
      { source: '/llms/guides.mdx', destination: '/guides/index.md', permanent: true },
      { source: '/llms/guides/:path*.mdx', destination: '/guides/:path*.md', permanent: true },
    ];
  },
  async headers() {
    return [
      {
        source: '/(.*)',
        headers: [
          {
            key: 'Link',
            value: '</llms.txt>; rel="llms-txt", </llms-full.txt>; rel="llms-full-txt"',
          },
          { key: 'X-Llms-Txt', value: '/llms.txt' },
        ],
      },
    ];
  },
};

export default withMDX(config);
