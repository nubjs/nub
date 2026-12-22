import { existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';

export interface DocMeta {
  url: string;
  mdUrl: string;
  title: string;
  description?: string;
}

const showUnpublished =
  process.env.NODE_ENV !== 'production' || process.env.SITE_SHOW_UNPUBLISHED === '1';

function parseFrontmatter(raw: string): { title?: string; description?: string; unpublished?: boolean } {
  const normalized = raw.replace(/\r\n/g, '\n');
  if (!normalized.startsWith('---\n')) return {};
  const end = normalized.indexOf('\n---', 4);
  if (end === -1) return {};
  const block = normalized.slice(4, end);
  const readScalar = (key: string): string | undefined => {
    const match = block.match(new RegExp(`^${key}:\\s*(.+)$`, 'm'));
    if (!match) return undefined;
    return match[1].trim().replace(/^(['"])(.*)\1$/, '$2');
  };
  const unpublished = /^\s*unpublished\s*:\s*true\s*$/m.test(block);
  return {
    title: readScalar('title'),
    description: readScalar('description'),
    unpublished,
  };
}

function collectSection(section: 'docs' | 'guides'): DocMeta[] {
  const dir = path.resolve(process.cwd(), '..', 'docs', 'content', section);
  if (!existsSync(dir)) return [];
  const entries: DocMeta[] = [];

  const walk = (current: string, prefix: string) => {
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      if (entry.name.startsWith('.')) continue;
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        walk(full, prefix ? `${prefix}/${entry.name}` : entry.name);
      } else if (entry.name.endsWith('.mdx') || entry.name.endsWith('.md')) {
        const fm = parseFrontmatter(readFileSync(full, 'utf8'));
        if (!showUnpublished && fm.unpublished) continue;
        const base = entry.name.replace(/\.mdx?$/, '');
        const slug = base === 'index' ? prefix : prefix ? `${prefix}/${base}` : base;
        const url = slug ? `/${section}/${slug}` : `/${section}`;
        const mdUrl = `/${section}/${slug || 'index'}.md`;
        entries.push({
          url,
          mdUrl,
          title: fm.title ?? url,
          ...(fm.description ? { description: fm.description } : {}),
        });
      }
    }
  };

  walk(dir, '');
  entries.sort((a, b) => (a.url === `/${section}` ? -1 : b.url === `/${section}` ? 1 : a.url.localeCompare(b.url)));
  return entries;
}

export function getPublishedDocs(): DocMeta[] {
  return collectSection('docs');
}

export function getPublishedGuides(): DocMeta[] {
  return collectSection('guides');
}
