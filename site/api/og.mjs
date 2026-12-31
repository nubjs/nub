// `/og?title=Script%20runner&eyebrow=nub%20run`, the link preview of every page but the homepage
// (vercel.json routes it here). Pages name it in their meta tags, and links shared earlier hold it.
import { fileURLToPath } from 'node:url';
import { renderOgImage } from '../lib/og-card.mjs';

const siteDir = fileURLToPath(new URL('..', import.meta.url));

export function GET(request) {
  const { searchParams } = new URL(request.url);
  return renderOgImage(
    { title: searchParams.get('title') ?? 'Documentation', eyebrow: searchParams.get('eyebrow') ?? 'Documentation' },
    {
      siteDir,
      // The address names everything the card shows, and a deploy empties Vercel's cache, so each
      // card is drawn once per deploy.
      headers: { 'Cache-Control': 'public, max-age=0, s-maxage=31536000' },
    },
  );
}
