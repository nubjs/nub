import { createSource, source } from 'darjeeling/page.server';
import { guides } from 'collections/server';
import { ALL_PAGE_GROUPS, ORIGIN } from '@/lib/nav';

export function loader() {
  const guidesSource = createSource(guides);
  const published = new Set<string>([
    ...source.getPages().map((p) => (p.url === '/' ? '/docs' : `/docs${p.url}`)),
    ...guidesSource.getPages().map((p) => (p.url === '/' ? '/guides' : `/guides${p.url}`)),
  ]);

  const ordered: string[] = [];
  for (const group of ALL_PAGE_GROUPS) {
    for (const item of group.items) {
      if (published.has(item.href)) ordered.push(item.href);
      for (const sub of item.items ?? []) if (published.has(sub.href)) ordered.push(sub.href);
    }
  }
  for (const url of published) if (!ordered.includes(url)) ordered.push(url);

  const urls = ordered.map((url) => `  <url><loc>${ORIGIN}${url}</loc></url>\n`);
  const xml = `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls.join('')}</urlset>\n`;
  return new Response(xml, { headers: { 'Content-Type': 'application/xml; charset=utf-8' } });
}
