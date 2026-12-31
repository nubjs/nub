import { useEffect, useState } from 'react';
import { GitHubStarPill } from './github-star-pill';

/* An OPTIONAL "scribbled onto the page" nudge on the homepage: a handwritten "Leave a star!" note
   with a hand-drawn arrow that swoops RIGHT then UP from the word "star", its tip landing on the
   CENTER of the GitHub star pill's bottom edge, as if someone annotated the site by hand. To take it
   away, drop `note` from the homepage's `SiteShell`.

   Drawn once the page is in a browser: it is an ornament, and its words would otherwise be the first
   a reader of the HTML meets. It takes no height, so nothing moves.

   PLACED BY CSS ALONE. The note hangs from a hidden copy of the pill, laid out as the bar lays out the real one,
   so its tip is on the pill at every width. `.star-nudge` (app/marketing.css) keeps it beside the
   sticky bar and fades it out over the first 90px of scroll, in a browser with scroll-driven
   animations; in any other it scrolls away with the page. */
export function StarNudge({ stars }: { stars: string | null }) {
  const [mounted, setMounted] = useState(false);
  useEffect(() => setMounted(true), []);
  if (!mounted) return null;
  return (
    <div className="star-nudge max-md:hidden" aria-hidden="true">
      <div className="mx-auto flex h-14 max-w-[1400px] items-center justify-end px-4">
        <div className="relative">
          <div className="invisible">
            <GitHubStarPill stars={stars} />
          </div>
          {/* The origin is the arrow's tip, 3px under the middle of the pill. */}
          <svg className="absolute left-1/2 top-[calc(100%+3px)] size-px select-none overflow-visible text-ember/85" fill="none">
            <text x="-92" y="60" textAnchor="end" transform="rotate(-4 -92 60)" className="fill-ember/90 font-[family-name:var(--font-hand)] text-[21px]">
              Leave a star!
            </text>
            <path d="M -80 56 C -42 62, -6 34, 0 0" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" />
            <path d="M -8 13 L 0 0 L 9 12" stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" />
          </svg>
        </div>
      </div>
    </div>
  );
}
