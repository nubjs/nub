import type { ReactNode } from 'react';
import { createSource, source } from 'darjeeling/page.server';
import { guides } from 'collections/server';
import { EYEBROW_BY_URL } from '@/lib/nav';

function nodeToText(node: ReactNode): string {
  if (node == null || typeof node === 'boolean') return '';
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(nodeToText).join('');
  if (typeof node === 'object' && 'props' in node) {
    return nodeToText((node as { props?: { children?: ReactNode } }).props?.children);
  }
  return '';
}

export type SectionsManifest = Record<
  string,
  {
    title: string;
    description?: string;
    eyebrow: string;
    headings: Record<string, string>;
  }
>;

/**
 * `/docs/sections.json` — maps every published `/docs/*` and `/guides/*` URL to its title,
 * eyebrow, description, and heading-slug -> heading-text map. Consumed by the Next.js front door
 * to rewrite per-heading `?section=<slug>` OG cards (and to build unified `/sitemap.xml` and
 * `/llms.txt` without compiling docs MDX in Next.js).
 */
export function loader() {
  const guidesSource = createSource(guides);
  const out: SectionsManifest = {};

  const collect = (url: string, title: string, description: string | undefined, eyebrow: string, toc: { url: string; title: ReactNode }[]) => {
    const headings: Record<string, string> = {};
    for (const item of toc) {
      const slug = item.url.replace(/^#/, '');
      const text = nodeToText(item.title).trim();
      if (slug && text) headings[slug] = text;
    }
    out[url] = { title, ...(description ? { description } : {}), eyebrow, headings };
  };

  for (const page of source.getPages()) {
    const url = page.url === '/' ? '/docs' : `/docs${page.url}`;
    collect(url, page.data.title ?? '', page.data.description, EYEBROW_BY_URL[url] ?? 'Documentation', page.data.toc);
  }
  for (const page of guidesSource.getPages()) {
    const url = page.url === '/' ? '/guides' : `/guides${page.url}`;
    collect(url, page.data.title ?? '', page.data.description, 'Guide', page.data.toc);
  }

  return Response.json(out);
}
