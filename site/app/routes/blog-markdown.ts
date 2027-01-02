import { posts } from '@/lib/blog.server';
import { substituteVersions } from '@/lib/remark-node-version';
import type { Route } from 'darjeeling/route';

/** `/llms/blog/<slug>.mdx`: a post as Markdown, under its title and description. */
export async function loader({ request }: Route.LoaderArgs) {
  const url = new URL(request.url).pathname.replace(/^\/llms/, '').replace(/\.mdx$/, '');
  const post = posts.find((post) => post.url === url);
  if (!post) throw new Response('Not found', { status: 404 });
  const { title, description } = post.data;
  const source = await substituteVersions(await post.data.getText('raw'));
  const body = source.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n/, '').trimStart();
  return new Response(`# ${title} (${url})\n\n${description ? `> ${description}\n\n` : ''}${body}`, {
    headers: { 'Content-Type': 'text/markdown; charset=utf-8' },
  });
}
