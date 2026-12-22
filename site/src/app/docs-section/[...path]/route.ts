import { NextRequest } from 'next/server';
import { DOCS_ORIGIN } from '@/lib/docs-origin';

type SectionsManifest = Record<
  string,
  {
    title: string;
    eyebrow: string;
    headings: Record<string, string>;
  }
>;

function escapeHtmlAttr(value: string): string {
  return value
    .replace(/&/g, '&amp;')
    .replace(/"/g, '&quot;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

function rewriteOgImage(html: string, imageUrl: string, alt: string): string {
  const escapedUrl = escapeHtmlAttr(imageUrl);
  const escapedAlt = escapeHtmlAttr(alt);
  return html
    .replace(
      /(<meta\b[^>]*\bproperty=["']og:image["'][^>]*\bcontent=["'])[^"']*(['"][^>]*>)/i,
      `$1${escapedUrl}$2`,
    )
    .replace(
      /(<meta\b[^>]*\bproperty=["']og:image:alt["'][^>]*\bcontent=["'])[^"']*(['"][^>]*>)/i,
      `$1${escapedAlt}$2`,
    )
    .replace(
      /(<meta\b[^>]*\bname=["']twitter:image["'][^>]*\bcontent=["'])[^"']*(['"][^>]*>)/i,
      `$1${escapedUrl}$2`,
    );
}

/**
 * Serves `/docs/*?section=<slug>` and `/guides/*?section=<slug>` by fetching the static
 * Darjeeling page HTML from `DOCS_ORIGIN` and swapping `og:image` / `twitter:image` to
 * name the shared heading. Plain requests without `?section=` proxy directly to the
 * static Darjeeling origin with zero HTML rewriting.
 */
export async function GET(
  req: NextRequest,
  context: { params: Promise<{ path: string[] }> },
) {
  const { path: segments } = await context.params;
  const targetPath = '/' + segments.join('/');
  if (!/^\/(?:docs|guides)(?:\/|$)/.test(targetPath)) {
    return new Response('Not found', { status: 404 });
  }

  const section = req.nextUrl.searchParams.get('section') ?? '';

  const [pageRes, manifestRes] = await Promise.all([
    fetch(`${DOCS_ORIGIN}${targetPath}`, {
      headers: { Accept: 'text/html' },
      cache: 'no-store',
    }),
    section
      ? fetch(`${DOCS_ORIGIN}/docs/sections.json`, {
          cache: 'no-store',
        }).catch(() => null)
      : Promise.resolve(null),
  ]);

  if (!pageRes.ok) {
    return new Response(await pageRes.text(), {
      status: pageRes.status,
      headers: { 'Content-Type': pageRes.headers.get('content-type') ?? 'text/html; charset=utf-8' },
    });
  }

  let html = await pageRes.text();

  if (section && manifestRes?.ok) {
    try {
      const manifest = (await manifestRes.json()) as SectionsManifest;
      const entry = manifest[targetPath];
      const heading = entry?.headings[section];
      if (entry && heading) {
        const params = new URLSearchParams({ title: heading, eyebrow: entry.title });
        const ogUrl = `https://nubjs.com/og?${params.toString()}`;
        html = rewriteOgImage(html, ogUrl, `${heading} — ${entry.title}`);
      }
    } catch {
      // Fall back to the page-level OG card on manifest parse failure.
    }
  }

  return new Response(html, {
    status: 200,
    headers: {
      'Content-Type': 'text/html; charset=utf-8',
      Vary: 'Accept',
      'Cache-Control': 'public, max-age=0, s-maxage=300, stale-while-revalidate=86400',
    },
  });
}
