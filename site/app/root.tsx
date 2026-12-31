import './global.css';
import { Analytics } from '@vercel/analytics/react';
import { DocsErrorBoundary } from 'darjeeling/components';
import { DocsDocument } from 'darjeeling/document';
import type { Route } from 'darjeeling/route';
import type { ReactNode } from 'react';
import caveatLatin from '../assets/fonts/caveat-latin.woff2?url';
import encodeSansLatin from '../assets/fonts/encode-sans-latin.woff2?url';
import geistMonoLatin from '../assets/fonts/geist-mono-latin.woff2?url';
import fontsCss from './fonts.css?url';

export const links: Route.LinksFunction = () => [
  { rel: 'stylesheet', href: fontsCss },
  { rel: 'preload', as: 'font', type: 'font/woff2', href: encodeSansLatin, crossOrigin: 'anonymous' },
  { rel: 'preload', as: 'font', type: 'font/woff2', href: geistMonoLatin, crossOrigin: 'anonymous' },
  { rel: 'preload', as: 'font', type: 'font/woff2', href: caveatLatin, crossOrigin: 'anonymous' },
  { rel: 'manifest', href: '/manifest.webmanifest' },
  { rel: 'icon', href: '/icon.svg', type: 'image/svg+xml' },
  { rel: 'icon', href: '/favicon.ico', sizes: '32x32' },
  { rel: 'apple-touch-icon', href: '/apple-touch-icon.png', sizes: '180x180' },
];

/** The browser's own chrome in the page's colors, for either theme. */
const browserColors = (
  <>
    <meta name="theme-color" content="#faf7f0" media="(prefers-color-scheme: light)" />
    <meta name="theme-color" content="#100f0d" media="(prefers-color-scheme: dark)" />
    <meta name="color-scheme" content="dark light" />
  </>
);

export default function Root({ children }: { children: ReactNode }) {
  return (
    <DocsDocument
      search={{ index: '/docs/search.json' }}
      theme={{ defaultTheme: 'system', enableSystem: true }}
      head={browserColors}
    >
      {children}
      <Analytics />
    </DocsDocument>
  );
}

export function ErrorBoundary({ error }: Route.ErrorBoundaryProps) {
  return <DocsErrorBoundary error={error} />;
}
