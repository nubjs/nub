import { blog } from '@/lib/source';
import { getLLMText } from '@/lib/get-llm-text';
import { notFound } from 'next/navigation';

export const dynamic = 'force-static';
export const revalidate = false;

export async function GET(
  _req: Request,
  { params }: { params: Promise<{ slug: string[] }> },
) {
  const { slug } = await params;

  const parts = [...slug];
  const last = parts.at(-1);
  if (!last?.endsWith('.mdx')) notFound();
  parts[parts.length - 1] = last.slice(0, -'.mdx'.length);
  const url = '/' + parts.join('/');

  const page = blog.getPages().find((p) => p.url === url);
  if (!page) notFound();

  return new Response(await getLLMText(page), {
    headers: { 'Content-Type': 'text/markdown; charset=utf-8' },
  });
}

export function generateStaticParams() {
  const toParams = (url: string) => {
    const segs = url.replace(/^\//, '').split('/');
    segs[segs.length - 1] = `${segs[segs.length - 1]}.mdx`;
    return { slug: segs };
  };

  return blog.getPages().map((p) => toParams(p.url));
}
