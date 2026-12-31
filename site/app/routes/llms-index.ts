import { posts } from '@/lib/blog.server';
import { docsList, guidesList } from '@/lib/docs-list.server';
import { ORIGIN } from '@/lib/nav';

type Entry = { markdown: string; title: string; description?: string };

/** `/llms.txt`: an index of the docs, guides and posts, each linked as Markdown. `/llms-full.txt` holds the docs themselves (llms.ts). */
export function loader() {
  const section = (title: string, entries: Entry[]) => {
    if (entries.length === 0) return [];
    const items = entries.map((entry) => {
      const description = entry.description?.trim();
      return `- [${entry.title}](${ORIGIN}${entry.markdown})${description ? `: ${description}` : ''}`;
    });
    return [`## ${title}`, '', ...items, ''];
  };
  const lines = [
    '# Nub',
    '',
    '> Nub is a Rust CLI that augments your installed Node: a fast script runner and a TypeScript-just-works runtime. This file indexes the documentation as Markdown for LLMs.',
    '',
    ...section('Docs', docsList),
    ...section('Guides', guidesList),
    ...section('Blog', posts.map(({ url, data }) => ({ markdown: `/llms${url}.mdx`, title: data.title, description: data.description }))),
  ];
  return new Response(lines.join('\n'), { headers: { 'Content-Type': 'text/plain; charset=utf-8' } });
}
