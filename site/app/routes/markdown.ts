import { readFile } from 'node:fs/promises';
import { pageFileFor } from 'darjeeling/mdx';
import { pageMarkdown } from 'darjeeling/remark-sections';
import { ORIGIN } from '@/lib/nav';
import { substituteVersions } from '@/lib/remark-node-version';

/** Serves `/docs/<slug>.md`, `/docs/index.md`, `/guides/<slug>.md`, `/guides/index.md`. */
export async function loader({ request }: { request: Request }) {
  const pathname = new URL(request.url).pathname;
  const match = /^\/(docs|guides)\/(.+)\.md(?:\.data)?$/.exec(pathname);
  if (!match) throw new Response('Not found', { status: 404 });
  const section = match[1] as 'docs' | 'guides';
  const rawName = match[2]!;
  const slug = rawName === 'index' ? '' : rawName;
  const dir = section === 'docs' ? 'content/docs' : 'content/guides';
  const file = pageFileFor(slug, process.cwd(), dir);
  const raw = await substituteVersions(await readFile(file, 'utf8'));
  const pagePath = slug ? `/${section}/${slug}` : `/${section}`;
  const md = pageMarkdown([raw], { site: ORIGIN, page: pagePath });
  return new Response(md, { headers: { 'Content-Type': 'text/markdown; charset=utf-8' } });
}
