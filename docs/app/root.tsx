import './global.css';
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
  { rel: 'icon', href: '/docs/icon.svg', type: 'image/svg+xml' },
  { rel: 'icon', href: '/docs/favicon.ico', sizes: '32x32' },
  { rel: 'apple-touch-icon', href: '/docs/apple-touch-icon.png', sizes: '180x180' },
];

export default function Root({ children }: { children: ReactNode }) {
  return (
    <DocsDocument
      search={{ index: '/docs/search.json' }}
      theme={{ defaultTheme: 'system', enableSystem: true }}
    >
      {children}
    </DocsDocument>
  );
}

export function ErrorBoundary({ error }: Route.ErrorBoundaryProps) {
  return <DocsErrorBoundary error={error} />;
}
