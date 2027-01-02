import { posts } from '@/lib/blog.server';
import { docsList, guidesList } from '@/lib/docs-list.server';
import { ORIGIN } from '@/lib/nav';

/** `/sitemap.xml`: every page of the site. A post's `lastmod` is its date, and any other page's the build's. */
export function loader() {
  const built = new Date().toISOString();
  const entry = (path: string, lastmod: string, changefreq: string, priority: number) =>
    `<url>\n<loc>${ORIGIN}${path}</loc>\n<lastmod>${lastmod}</lastmod>\n<changefreq>${changefreq}</changefreq>\n<priority>${priority}</priority>\n</url>\n`;
  const urls = [
    entry('/', built, 'weekly', 1),
    entry('/blog', built, 'weekly', 0.6),
    ...docsList.map(({ url }) => entry(url, built, 'weekly', url === '/docs' ? 0.9 : 0.8)),
    ...guidesList.map(({ url }) => entry(url, built, 'weekly', 0.75)),
    ...posts.map((post) => entry(post.url, new Date(post.data.date).toISOString(), 'monthly', 0.7)),
  ];
  return new Response(`<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls.join('')}</urlset>\n`, {
    headers: { 'Content-Type': 'application/xml' },
  });
}
