import { DocsPage, type PageData } from 'darjeeling/page';
import { createSource, source } from 'darjeeling/page.server';
import type { Route } from 'darjeeling/route';
import { siteMeta } from 'darjeeling/site';
import { guides } from 'collections/server';
import site from '@/docs.config';
import { AIActions } from '@/components/ai-actions';
import { Brand } from '@/components/brand';
import { mdxComponents } from '@/components/mdx';
import { buildPageList, GITHUB_URL, ogImageUrl, ORIGIN, pageTitleFor } from '@/lib/nav';

type NubGuideData = PageData & {
  publishedUrls: string[];
  pageUrl: string;
  markdownPath: string;
};

export async function loader({ params }: Route.LoaderArgs): Promise<NubGuideData> {
  const slug = (params['*'] ?? params.slug ?? '').replace(/^\/+|\/+$/g, '');
  const guidesSource = createSource(guides);
  const page = guidesSource.getPage(slug ? slug.split('/') : []);
  if (!page) throw new Response('Not found', { status: 404 });

  const publishedUrls = [
    ...source.getPages().map((p) => (p.url === '/' ? '/docs' : `/docs${p.url}`)),
    ...guidesSource.getPages().map((p) => (p.url === '/' ? '/guides' : `/guides${p.url}`)),
  ];

  const pageUrl = slug ? `/guides/${slug}` : '/guides';
  const markdownPath = `/guides/${slug || 'index'}.md`;
  const title = page.data.title ?? '';

  return {
    slug,
    path: page.path,
    title,
    description: page.data.description ?? '',
    tree: guidesSource.getPageTree(),
    image: ogImageUrl(title, 'Guide'),
    imageAlt: title,
    markdown: `${ORIGIN}${markdownPath}`,
    markdownPath,
    publishedUrls,
    pageUrl,
  };
}

export function meta({ loaderData }: Route.MetaArgs<typeof loader>): Route.MetaDescriptors {
  if (!loaderData) return [];
  const fullTitle = `${loaderData.title} — Nub`;
  return siteMeta(site, {
    title: fullTitle,
    description: loaderData.description,
    url: `${ORIGIN}${loaderData.pageUrl}`,
    markdown: loaderData.markdown,
    image: loaderData.image,
    imageAlt: loaderData.imageAlt,
    type: 'article',
  });
}

export default function GuidesRoute({ loaderData }: Route.ComponentProps<typeof loader>) {
  const published = new Set(loaderData.publishedUrls);
  return (
    <DocsPage
      data={loaderData}
      collection="guides"
      brand={<Brand />}
      components={mdxComponents}
      topbar={false}
      pages={buildPageList(loaderData.pageUrl, published)}
      pageTitle={pageTitleFor(loaderData.pageUrl, loaderData.title)}
      description={loaderData.description || undefined}
      headerAfter={<AIActions markdownUrl={loaderData.markdownPath} githubUrl={GITHUB_URL} />}
    />
  );
}
