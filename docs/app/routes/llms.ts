import { readFile } from 'node:fs/promises';
import { pageFileFor } from 'darjeeling/mdx';
import { createSource, source } from 'darjeeling/page.server';
import { pageMarkdown } from 'darjeeling/remark-sections';
import { guides } from 'collections/server';
import { ALL_PAGE_GROUPS, ORIGIN } from '@/lib/nav';
import { substituteVersions } from '@/lib/remark-node-version';

/** `/docs/llms.txt` — every published docs and guides page concatenated as clean Markdown. */
export async function loader() {
  const guidesSource = createSource(guides);
  const published = new Map<string, { section: 'docs' | 'guides'; slug: string }>();

  for (const page of source.getPages()) {
    const slug = page.slugs.join('/');
    published.set(slug ? `/docs/${slug}` : '/docs', { section: 'docs', slug });
  }
  for (const page of guidesSource.getPages()) {
    const slug = page.slugs.join('/');
    published.set(slug ? `/guides/${slug}` : '/guides', { section: 'guides', slug });
  }

  const orderedUrls: string[] = [];
  for (const group of ALL_PAGE_GROUPS) {
    for (const item of group.items) {
      orderedUrls.push(item.href);
      for (const sub of item.items ?? []) orderedUrls.push(sub.href);
    }
  }

  const seen = new Set<string>();
  const parts: string[] = [];
  for (const url of [...orderedUrls, ...published.keys()]) {
    if (seen.has(url)) continue;
    const entry = published.get(url);
    if (!entry) continue;
    seen.add(url);
    const dir = entry.section === 'docs' ? 'content/docs' : 'content/guides';
    const raw = await substituteVersions(await readFile(pageFileFor(entry.slug, process.cwd(), dir), 'utf8'));
    parts.push(pageMarkdown([raw], { site: ORIGIN, page: url }));
  }

  return new Response(parts.join('\n'), { headers: { 'Content-Type': 'text/markdown; charset=utf-8' } });
}
