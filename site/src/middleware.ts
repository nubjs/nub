import { NextRequest, NextResponse } from 'next/server';
import { DOCS_ORIGIN } from '@/lib/docs-origin';

// An Accept header that names Markdown ahead of text/html (or with no text/html):
// Claude Code, Cursor, OpenCode, Copilot, curl -H 'Accept: text/markdown'.
const WANTS_MARKDOWN = /^(?!.*text\/html.*text\/(?:x-)?markdown).*text\/(?:x-)?markdown.*$/;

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
    if (WANTS_MARKDOWN.test(accept)) {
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
    if (WANTS_MARKDOWN.test(accept)) {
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
