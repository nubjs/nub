import type { ReactNode } from 'react';
import { STRUCTURED_DATA } from '@/lib/site-meta';
import { SiteHeader } from './site-header';

/** The page around everything but the docs: the bar at the top and the site's styles (`.nub-site`, app/marketing.css). */
export function SiteShell({ stars, note, children }: { stars: string | null; note?: ReactNode; children: ReactNode }) {
  return (
    <div className="nub-site flex flex-1 flex-col">
      <script type="application/ld+json" dangerouslySetInnerHTML={{ __html: STRUCTURED_DATA }} />
      {note}
      <SiteHeader stars={stars} />
      <main className="flex flex-1 flex-col">{children}</main>
    </div>
  );
}
