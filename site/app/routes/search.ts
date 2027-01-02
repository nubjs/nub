import { createSource, source } from 'darjeeling/page.server';
import { searchIndex } from 'darjeeling/search';
import { guides } from 'collections/server';
import { ALL_PAGE_GROUPS } from '@/lib/nav';

export async function loader() {
  const guidesSource = createSource(guides);
  const byUrl = new Map<string, { url: string; title: string; description?: string; source: () => Promise<string>; toc: typeof source extends { getPages(): (infer P)[] } ? P extends { data: { toc: infer T } } ? T : never : never }>();

  for (const page of source.getPages()) {
    const url = page.url === '/' ? '/docs' : `/docs${page.url}`;
    byUrl.set(url, {
      url,
      title: page.data.title ?? '',
      description: page.data.description,
      source: () => page.data.getText('raw'),
      toc: page.data.toc,
    });
  }
  for (const page of guidesSource.getPages()) {
    const url = page.url === '/' ? '/guides' : `/guides${page.url}`;
    byUrl.set(url, {
      url,
      title: page.data.title ?? '',
      description: page.data.description,
      source: () => page.data.getText('raw'),
      toc: page.data.toc,
    });
  }

  // Follow sidebar reading order so equal-score hits match how readers navigate.
  const orderedUrls: string[] = [];
  for (const group of ALL_PAGE_GROUPS) {
    for (const item of group.items) {
      orderedUrls.push(item.href);
      for (const sub of item.items ?? []) orderedUrls.push(sub.href);
    }
  }
  const seen = new Set<string>();
  const entries = [];
  for (const url of [...orderedUrls, ...byUrl.keys()]) {
    if (seen.has(url)) continue;
    const item = byUrl.get(url);
    if (!item) continue;
    seen.add(url);
    entries.push({
      url: item.url,
      title: item.title,
      description: item.description,
      source: await item.source(),
      toc: item.toc,
    });
  }

  return Response.json(searchIndex(entries));
}
