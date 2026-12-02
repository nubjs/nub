import type { PageList } from 'darjeeling/shell';

type PageListGroup = PageList['groups'][number];
type PageListItem = PageListGroup['items'][number];

export const ORIGIN = 'https://nubjs.com';
export const GITHUB_URL = 'https://github.com/nubjs/nub';

/**
 * The sidebar hierarchy for Nub's docs and guides, mirroring the command structure and
 * carrying right-aligned mono command/file chips on command pages.
 */
export const ALL_PAGE_GROUPS: PageListGroup[] = [
  {
    items: [
      { title: 'Introduction', href: '/docs' },
      {
        title: 'Runtime',
        href: '/docs/runtime',
        chip: 'nub <file>',
        items: [
          { title: 'TypeScript', href: '/docs/runtime/typescript' },
          { title: 'JSX', href: '/docs/runtime/jsx' },
          { title: 'Decorators', href: '/docs/runtime/decorators' },
          { title: 'Module resolution', href: '/docs/runtime/resolution' },
          { title: 'Fetch handler', href: '/docs/runtime/fetch-handler' },
          { title: 'Environment', href: '/docs/runtime/env' },
          { title: 'Varlock', href: '/docs/runtime/varlock' },
          { title: 'Loaders', href: '/docs/runtime/loaders' },
          { title: 'Modern APIs', href: '/docs/runtime/modern-apis' },
          { title: 'Web Workers', href: '/docs/runtime/workers' },
          { title: 'Web Storage', href: '/docs/runtime/web-storage' },
          { title: 'Threadpool', href: '/docs/runtime/threadpool' },
          { title: 'Debugging', href: '/docs/runtime/debugging' },
        ],
      },
      { title: 'Watch mode', href: '/docs/watch', chip: 'nub watch' },
      { title: 'Script runner', href: '/docs/run', chip: 'nub run' },
      { title: 'Package runner', href: '/docs/nubx', chip: 'nubx' },
      { title: 'Standalone runner', href: '/docs/standalone', chip: 'nubr' },
      { title: 'Compile', href: '/docs/compile', chip: 'nub compile' },
      { title: 'Init', href: '/docs/init' },
      {
        title: 'Package manager',
        href: '/docs/install',
        chip: 'nub install',
        items: [
          { title: 'pnpm', href: '/docs/install/pnpm' },
          { title: 'npm', href: '/docs/install/npm' },
          { title: 'Bun', href: '/docs/install/bun' },
          { title: 'Yarn', href: '/docs/install/yarn' },
          { title: 'Virtual store', href: '/docs/install/virtual-store' },
        ],
      },
      { title: 'Node versions', href: '/docs/node', chip: 'nub node' },
      {
        title: 'Package meta-manager',
        href: '/docs/pm',
        chip: 'nub pm',
        items: [{ title: 'PM shim', href: '/docs/pm/pm-shim' }],
      },
      { title: 'Configuration', href: '/docs/config', chip: 'nub.jsonc' },
      {
        title: 'Deployment',
        href: '/docs/deployment',
        items: [
          { title: 'GitHub Action', href: '/docs/deployment/github-action' },
          { title: 'Docker', href: '/docs/deployment/docker' },
          { title: 'Vercel', href: '/docs/deployment/vercel' },
          { title: 'Cloudflare', href: '/docs/deployment/cloudflare' },
          { title: 'Railway', href: '/docs/deployment/railway' },
          { title: 'Render', href: '/docs/deployment/render' },
          { title: 'AWS Lambda', href: '/docs/deployment/aws-lambda' },
          { title: 'Google Cloud Run', href: '/docs/deployment/google-cloud-run' },
        ],
      },
      { title: 'Plugins', href: '/docs/plugins' },
      { title: 'FAQ', href: '/docs/faq' },
    ],
  },
  {
    label: 'Guides',
    items: [
      { title: 'Overview', href: '/guides' },
      { title: 'Migrating from Bun', href: '/guides/bun-to-nub' },
      { title: 'NestJS', href: '/guides/nestjs' },
      { title: 'Turborepo', href: '/guides/turborepo' },
      { title: 'Vite+', href: '/guides/vite-plus' },
    ],
  },
];

export const PAGE_LINKS: PageListItem[] = [
  { title: 'Home', href: ORIGIN },
  { title: 'Blog', href: `${ORIGIN}/blog` },
];

export const EYEBROW_BY_URL: Record<string, string> = {
  '/docs/runtime': 'nub <file>',
  '/docs/run': 'nub run',
  '/docs/nubx': 'nubx',
  '/docs/install': 'nub install',
  '/docs/node': 'nub node',
  '/docs/pm': 'nub pm',
  '/docs/watch': 'nub watch',
  '/docs/standalone': 'nubr',
  '/docs/config': 'nub.jsonc',
};

export function ogImageUrl(title: string, eyebrow: string): string {
  const params = new URLSearchParams({ title, eyebrow });
  return `${ORIGIN}/og?${params.toString()}`;
}

/** Filters `ALL_PAGE_GROUPS` to pages that exist in the published `urls` set (hiding `unpublished: true` entries in production). */
export function filterPageGroups(publishedUrls: ReadonlySet<string>): PageListGroup[] {
  return ALL_PAGE_GROUPS.map((group) => ({
    ...group,
    items: group.items
      .filter((item) => publishedUrls.has(item.href))
      .map((item) =>
        item.items
          ? { ...item, items: item.items.filter((sub) => publishedUrls.has(sub.href)) }
          : item,
      ),
  })).filter((group) => group.items.length > 0);
}

export function buildPageList(current: string, publishedUrls: ReadonlySet<string>): PageList {
  return {
    groups: filterPageGroups(publishedUrls),
    links: PAGE_LINKS,
    linksLabel: 'Links',
    current,
  };
}

export function pageTitleFor(current: string, fallback: string): string {
  for (const group of ALL_PAGE_GROUPS) {
    for (const item of group.items) {
      if (item.href === current) return item.title;
      for (const sub of item.items ?? []) {
        if (sub.href === current) return sub.title;
      }
    }
  }
  return fallback;
}
