import { blog } from '@/lib/source';
import { getPublishedDocs, getPublishedGuides } from '@/lib/docs-manifest';

export const dynamic = 'force-static';
export const revalidate = false;

const SITE = 'https://nubjs.com';

export function GET() {
  const lines: string[] = [];

  lines.push('# Nub');
  lines.push('');
  lines.push(
    '> Nub is a Rust CLI that augments your installed Node: a fast script runner and a TypeScript-just-works runtime. This file indexes the documentation as Markdown for LLMs.',
  );
  lines.push('');

  const appendManifest = (title: string, items: { mdUrl: string; title: string; description?: string }[]) => {
    if (items.length === 0) return;
    lines.push(`## ${title}`);
    lines.push('');
    for (const item of items) {
      const mdUrl = `${SITE}${item.mdUrl}`;
      const desc = item.description?.trim();
      lines.push(desc ? `- [${item.title}](${mdUrl}): ${desc}` : `- [${item.title}](${mdUrl})`);
    }
    lines.push('');
  };

  appendManifest('Docs', getPublishedDocs());
  appendManifest('Guides', getPublishedGuides());

  const posts = blog.getPages();
  if (posts.length > 0) {
    lines.push('## Blog');
    lines.push('');
    for (const post of posts) {
      const name = post.data.title ?? post.url;
      const mdUrl = `${SITE}/llms${post.url}.mdx`;
      const desc = post.data.description?.trim();
      lines.push(desc ? `- [${name}](${mdUrl}): ${desc}` : `- [${name}](${mdUrl})`);
    }
    lines.push('');
  }

  return new Response(lines.join('\n'), {
    headers: { 'Content-Type': 'text/plain; charset=utf-8' },
  });
}
