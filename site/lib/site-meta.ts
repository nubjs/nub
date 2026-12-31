import type { Route } from 'darjeeling/route';
import { ORIGIN } from './nav';

export const TITLE = 'Nub — an all-in-one toolkit for Node.js';
export const DESCRIPTION =
  'Nub is a TypeScript-first toolkit for Node.js: run TypeScript files on stock Node, a faster npm run, a pnpm-compatible package manager, and a built-in Node version manager. No lock-in.';

type Options = {
  /** The document's title. */
  title: string;
  description?: string;
  /** What a link to the page shows; `description` where it differs from the page's own, `ogDescription` for Open Graph alone. */
  share: { title: string; description?: string; ogDescription?: string; image?: { url: string; alt: string } };
  /** The canonical address, from the site's root. */
  path: string;
  type?: 'website' | 'article';
};

/** The meta tags of the pages outside the docs: the homepage, the schema index and the blog. */
export function pageTags({ title, description, share, path, type = 'website' }: Options): Route.MetaDescriptors {
  const url = path === '/' ? ORIGIN : `${ORIGIN}${path}`;
  const { image } = share;
  const shared = share.description ?? description;
  const ogDescription = share.ogDescription ?? shared;
  return [
    { title },
    ...(description ? [{ name: 'description', content: description }] : []),
    { name: 'application-name', content: 'Nub' },
    { name: 'robots', content: 'index, follow' },
    { tagName: 'link', rel: 'canonical', href: url },
    { property: 'og:type', content: type },
    { property: 'og:url', content: url },
    { property: 'og:title', content: share.title },
    ...(ogDescription ? [{ property: 'og:description', content: ogDescription }] : []),
    { name: 'twitter:card', content: 'summary_large_image' },
    { name: 'twitter:title', content: share.title },
    ...(shared ? [{ name: 'twitter:description', content: shared }] : []),
    ...(image
      ? [
          { property: 'og:image', content: image.url },
          { property: 'og:image:width', content: '1200' },
          { property: 'og:image:height', content: '630' },
          { property: 'og:image:alt', content: image.alt },
          { name: 'twitter:image', content: image.url },
        ]
      : []),
  ];
}

/** The site itself, as schema.org data: the CLI, the organization that publishes it and the website. */
export const STRUCTURED_DATA = JSON.stringify({
  '@context': 'https://schema.org',
  '@graph': [
    {
      '@type': 'SoftwareApplication',
      '@id': `${ORIGIN}/#software`,
      name: 'Nub',
      description: DESCRIPTION,
      url: ORIGIN,
      applicationCategory: 'DeveloperApplication',
      operatingSystem: 'macOS, Linux, Windows',
      offers: { '@type': 'Offer', price: '0', priceCurrency: 'USD' },
      softwareRequirements: 'Node.js',
      author: { '@id': `${ORIGIN}/#org` },
    },
    {
      '@type': 'Organization',
      '@id': `${ORIGIN}/#org`,
      name: 'Nub',
      url: ORIGIN,
      sameAs: ['https://github.com/nubjs/nub'],
    },
    {
      '@type': 'WebSite',
      '@id': `${ORIGIN}/#website`,
      name: 'Nub',
      url: ORIGIN,
      publisher: { '@id': `${ORIGIN}/#org` },
    },
  ],
});
