// `/docs/run?section=workspaces`: the page itself, with its link preview naming the section
// (vercel.json routes it here with the page's address as `page`). A heading's copy button writes
// `?section=<id>#<id>`, since a crawler never sees the part after `#`.
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// The built site, which vercel.json puts beside this function.
const built = fileURLToPath(new URL('../build/client/', import.meta.url));

const escapeAttribute = (value) => value.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

/** The page with `content` in its meta tag `name`. */
const withMeta = (html, name, content) =>
  html.replace(new RegExp(`(<meta\\b[^>]*\\b(?:property|name)="${name}"[^>]*\\bcontent=")[^"]*(")`, 'i'), (_, before, after) => before + escapeAttribute(content) + after);

export async function GET(request) {
  const { searchParams } = new URL(request.url);
  const page = (searchParams.get('page') ?? '').replace(/(.)\/$/, '$1');
  if (!/^\/(?:docs|guides)(?:\/[a-z0-9-]+)*$/.test(page)) return new Response('Not found', { status: 404 });

  let html;
  try {
    html = await readFile(path.join(built, page, 'index.html'), 'utf8');
  } catch {
    return new Response('Not found', { status: 404 });
  }

  const entry = JSON.parse(await readFile(path.join(built, 'docs/sections.json'), 'utf8'))[page];
  const heading = entry?.headings[searchParams.get('section') ?? ''];
  if (heading) {
    const image = `https://nubjs.com/og?${new URLSearchParams({ title: heading, eyebrow: entry.title })}`;
    html = withMeta(html, 'og:image', image);
    html = withMeta(html, 'twitter:image', image);
    html = withMeta(html, 'og:image:alt', `${heading} — ${entry.title}`);
  }

  return new Response(html, {
    headers: {
      'Content-Type': 'text/html; charset=utf-8',
      Vary: 'Accept',
      'Cache-Control': 'public, max-age=0, s-maxage=300, stale-while-revalidate=86400',
    },
  });
}

export const HEAD = GET;
