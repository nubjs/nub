import { ORIGIN } from '@/lib/nav';

/** Every crawler is allowed, AI crawlers included: the site publishes an llms.txt index for them. */
export function loader() {
  const rules = ['User-Agent: *', 'Allow: /', 'Disallow: /api/', 'Disallow: /docs-section/', '', `Host: ${ORIGIN}`, `Sitemap: ${ORIGIN}/sitemap.xml`, ''];
  return new Response(rules.join('\n'), { headers: { 'Content-Type': 'text/plain; charset=utf-8' } });
}
