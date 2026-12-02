import { NextRequest, NextResponse } from 'next/server';
import { DOCS_ORIGIN } from '@/lib/docs-origin';

/**
 * Returns true when the `Accept` header explicitly asks for Markdown (`text/markdown`
 * or `text/x-markdown`) with a quality value at least as high as `text/html` (RFC 9110).
 * Clients like Claude Code, Cursor, OpenCode, and `curl -H 'Accept: text/markdown'`
 * match; browsers sending `Accept: text/html,...` do not.
 */
function wantsMarkdown(accept: string): boolean {
  let mdQ = -1;
  let htmlQ = -1;
  for (const part of accept.split(',')) {
    const segments = part.trim().split(';');
    const type = (segments[0] ?? '').trim().toLowerCase();
    if (type !== 'text/markdown' && type !== 'text/x-markdown' && type !== 'text/html') continue;
    let q = 1;
    for (let i = 1; i < segments.length; i++) {
      const m = /^q\s*=\s*([0-9]+(?:\.[0-9]*)?|\.[0-9]+)$/i.exec(segments[i].trim());
      if (m) {
        q = Math.min(1, Math.max(0, Number.parseFloat(m[1])));
        break;
      }
    }
    if (!Number.isFinite(q) || q < 0) q = 0;
    if (type === 'text/html') htmlQ = Math.max(htmlQ, q);
    else mdQ = Math.max(mdQ, q);
  }
  return mdQ > 0 && mdQ >= htmlQ;
}

// Static file paths served by the Darjeeling origin (handled by next.config.mjs rewrites).
const DOCS_FILE_EXT = /\.(?:css|js|json|png|jpg|jpeg|webp|svg|ico|woff2?|xml|txt|md|webmanifest)$/i;

export function middleware(req: NextRequest) {
  const accept = req.headers.get('accept') ?? '';
  const { pathname, search, searchParams } = req.nextUrl;

  if (pathname === '/llms-full.txt') {
    return NextResponse.rewrite(`${DOCS_ORIGIN}/docs/llms.txt`);
  }

  if (pathname.startsWith('/__data/')) {
    return NextResponse.rewrite(`${DOCS_ORIGIN}${pathname}${search}`);
  }

  if (/^\/(?:docs|guides)(?:$|\/)/.test(pathname)) {
    // Proxy static assets, `.md` files, search.json, sections.json, etc. straight to Darjeeling.
    if (DOCS_FILE_EXT.test(pathname) || pathname.startsWith('/docs/_assets/')) {
      return NextResponse.rewrite(`${DOCS_ORIGIN}${pathname}${search}`);
    }

    const cleanPath = pathname.length > 1 ? pathname.replace(/\/+$/, '') : pathname;

    // Content negotiation: agents asking for text/markdown get the page's prerendered `.md`.
    if (wantsMarkdown(accept)) {
      const mdPath =
        cleanPath === '/docs'
          ? '/docs/index.md'
          : cleanPath === '/guides'
            ? '/guides/index.md'
            : `${cleanPath}.md`;
      return NextResponse.rewrite(`${DOCS_ORIGIN}${mdPath}`);
    }

    // Shared heading links (`?section=<slug>`) route through the lightweight section-OG
    // handler so the unfurled social card names the heading while keeping the address bar intact.
    if (searchParams.has('section')) {
      const url = req.nextUrl.clone();
      url.pathname = `/docs-section${cleanPath}`;
      return NextResponse.rewrite(url);
    }

    // Normal browser visits proxy straight to the static Darjeeling origin.
    return NextResponse.rewrite(`${DOCS_ORIGIN}${cleanPath}${search}`);
  }

  // Blog content negotiation (`Accept: text/markdown`) and `?hn` alternate titles.
  if (pathname.startsWith('/blog/')) {
    if (wantsMarkdown(accept)) {
      const slug = pathname.slice('/blog'.length);
      return NextResponse.rewrite(new URL(`/llms/blog${slug}.mdx`, req.url));
    }

    if (searchParams.has('hn') && !pathname.startsWith('/blog/hn/')) {
      const url = req.nextUrl.clone();
      url.pathname = `/blog/hn${pathname.slice('/blog'.length)}`;
      return NextResponse.rewrite(url);
    }
  }

  return NextResponse.next();
}

export const config = {
  matcher: [
    '/docs',
    '/docs/:path*',
    '/guides',
    '/guides/:path*',
    '/__data/:path*',
    '/llms-full.txt',
    '/blog/:path*',
  ],
};
