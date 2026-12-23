import type { PageList } from 'darjeeling/shell';

// Every entry in Nub's list is a page, so its items keep `href` required where Darjeeling's allow a bare folder.
type NavItem = PageList['groups'][number]['items'][number] & { href: string };
type NavGroup = Omit<PageList['groups'][number], 'items'> & { items: NavItem[] };

export const ORIGIN = 'https://nubjs.com';
export const GITHUB_URL = 'https://github.com/nubjs/nub';

/**
 * The sidebar hierarchy for Nub's docs and guides, matching each page's frontmatter title
 * verbatim and carrying right-aligned mono command/file chips on command pages.
 */
export const ALL_PAGE_GROUPS: NavGroup[] = [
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
          { title: 'Environment files', href: '/docs/runtime/env' },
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
      { title: 'Bin runner', href: '/docs/nubx', chip: 'nubx' },
      { title: 'Unified runner', href: '/docs/standalone', chip: 'nubr' },
      { title: 'Compiling executables', href: '/docs/compile' },
      { title: 'Creating a Nub project', href: '/docs/init' },
      {
        title: 'Package manager',
        href: '/docs/install',
        chip: 'nub install',
        items: [
          { title: 'pnpm', href: '/docs/install/pnpm' },
          { title: 'npm', href: '/docs/install/npm' },
          { title: 'Bun', href: '/docs/install/bun' },
          { title: 'Yarn', href: '/docs/install/yarn' },
          { title: 'Store and layout', href: '/docs/install/virtual-store' },
        ],
      },
      { title: 'Node manager', href: '/docs/node', chip: 'nub node' },
      {
        title: 'Package meta-manager',
        href: '/docs/pm',
        chip: 'nub pm',
        items: [{ title: 'Corepack-style shims', href: '/docs/pm/pm-shim' }],
      },
      { title: 'CLI reference', href: '/docs/cli', chip: 'nub --help' },
      { title: 'Config reference', href: '/docs/config', chip: 'nub.jsonc' },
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
      { title: 'Guides', href: '/guides' },
      { title: 'Migrating from Bun to Nub', href: '/guides/bun-to-nub' },
      { title: 'Running NestJS with Nub', href: '/guides/nestjs' },
      { title: 'Using Nub with Turborepo', href: '/guides/turborepo' },
      { title: 'Nub vs Vite+', href: '/guides/vite-plus' },
    ],
  },
];

export const PAGE_LINKS: NavItem[] = [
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
  '/docs/cli': 'nub --help',
  '/docs/config': 'nub.jsonc',
};

export function ogImageUrl(title: string, eyebrow: string): string {
  const params = new URLSearchParams({ title, eyebrow });
  return `${ORIGIN}/og?${params.toString()}`;
}

/** Filters `ALL_PAGE_GROUPS` to pages that exist in the published `urls` set (hiding `unpublished: true` entries in production). */
export function filterPageGroups(publishedUrls: ReadonlySet<string>): NavGroup[] {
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

/** Returns the parent section for a nested docs page (e.g. `Runtime` + `nub <file>` for `/docs/runtime/typescript`). */
export function parentSectionFor(current: string): { title: string; href: string; chip?: string } | undefined {
  for (const group of ALL_PAGE_GROUPS) {
    for (const item of group.items) {
      if (item.items?.some((sub) => sub.href === current)) {
        return { title: item.title, href: item.href, chip: item.chip };
      }
    }
  }
  return undefined;
}
