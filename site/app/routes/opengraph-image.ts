import { renderHomeOgImage } from '@/lib/og-card.mjs';

/** The homepage's link preview. vercel.json also serves it at the addresses earlier shares of the page hold. */
export function loader() {
  return renderHomeOgImage({ siteDir: process.cwd() });
}
