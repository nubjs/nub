import type { MetadataRoute } from 'next';
import { blog } from '@/lib/source';
import { getPublishedDocs, getPublishedGuides } from '@/lib/docs-manifest';

const SITE = 'https://nubjs.com';

export const dynamic = 'force-static';
export const revalidate = false;

export default function sitemap(): MetadataRoute.Sitemap {
  const now = new Date();

  const staticRoutes: MetadataRoute.Sitemap = [
    { url: `${SITE}/`, lastModified: now, changeFrequency: 'weekly', priority: 1 },
    { url: `${SITE}/blog`, lastModified: now, changeFrequency: 'weekly', priority: 0.6 },
  ];

  const docsRoutes: MetadataRoute.Sitemap = getPublishedDocs().map((page) => ({
    url: `${SITE}${page.url}`,
    lastModified: now,
    changeFrequency: 'weekly',
    priority: page.url === '/docs' ? 0.9 : 0.8,
  }));

  const guidesRoutes: MetadataRoute.Sitemap = getPublishedGuides().map((page) => ({
    url: `${SITE}${page.url}`,
    lastModified: now,
    changeFrequency: 'weekly',
    priority: 0.75,
  }));

  const blogRoutes: MetadataRoute.Sitemap = blog.getPages().map((page) => ({
    url: `${SITE}${page.url}`,
    lastModified: page.data.date ? new Date(page.data.date) : now,
    changeFrequency: 'monthly',
    priority: 0.7,
  }));

  return [...staticRoutes, ...docsRoutes, ...guidesRoutes, ...blogRoutes];
}
