import { DocsPage, type PageData } from 'darjeeling/page';
import { createSource, source } from 'darjeeling/page.server';
import type { Route } from 'darjeeling/route';
import { siteMeta } from 'darjeeling/site';
import { guides } from 'collections/server';
import site from '@/docs.config';
import { Brand } from '@/components/brand';
import { mdxComponents } from '@/components/mdx';
import { buildPageList, EYEBROW_BY_URL, ogImageUrl, ORIGIN, pageTitleFor } from '@/lib/nav';

type NubPageData = PageData & {
  publishedUrls: string[];
  eyebrow: string;
  pageUrl: string;
};

export async function loader({ params }: Route.LoaderArgs): Promise<NubPageData> {
  const slug = (params['*'] ?? params.slug ?? '').replace(/^\/+|\/+$/g, '');
  const page = source.getPage(slug ? slug.split('/') : []);
  if (!page) throw new Response('Not found', { status: 404 });

  const guidesSource = createSource(guides);
  const publishedUrls = [
    ...source.getPages().map((p) => (p.url === '/' ? '/docs' : `/docs${p.url}`)),
    ...guidesSource.getPages().map((p) => (p.url === '/' ? '/guides' : `/guides${p.url}`)),
  ];

  const pageUrl = slug ? `/docs/${slug}` : '/docs';
  const title = page.data.title ?? '';
  const eyebrow = EYEBROW_BY_URL[pageUrl] ?? 'Documentation';

  return {
    slug,
    path: page.path,
    title,
    description: page.data.description ?? '',
    tree: source.getPageTree(),
    image: ogImageUrl(title, eyebrow),
    imageAlt: title,
    markdown: `${ORIGIN}/docs/${slug || 'index'}.md`,
    publishedUrls,
    eyebrow,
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

export default function DocsRoute({ loaderData }: Route.ComponentProps<typeof loader>) {
  const published = new Set(loaderData.publishedUrls);
  return (
    <DocsPage
      data={loaderData}
      brand={<Brand />}
      components={mdxComponents}
      pages={buildPageList(loaderData.pageUrl, published)}
      pageTitle={pageTitleFor(loaderData.pageUrl, loaderData.title)}
    />
  );
}
