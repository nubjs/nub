/* The header's top-right GitHub entry, rendered as a STAR-BUTTON PILL evocative
   of GitHub's own "Star" button in its UNSTARRED state. Layout: a bare GitHub
   mark on the left, then an OUTLINE star + the stargazer count
   (ungrouped, sans-serif) — the whole pill is one link to the repo.

   The mark sits CONCENTRIC with the pill's left end cap: the pill is a fixed
   36px tall (arc radius 18), so a 20px mark behind a 1px border needs exactly
   7px of start padding to land its center on the arc's center. Change any of
   those numbers and the padding must be re-derived, or the mark drifts off the
   arc. (Same geometry as the zod.dev pill this design is shared with.)

   The count is the build's (`fetchGitHubStars`), abbreviated as GitHub does, and
   the pill renders without one when nothing answered.

   The "you haven't starred this yet" cue is deliberately subtle + on-brand:
   the pill's BORDER is the SOLE hover accent — it warms to the site's ember on
   hover, with NO background change. The mark and star stay neutral (the star
   just brightens with the text), so the hover reads as one tasteful outline
   nudge, not competing oranges or a shifting fill. */

/* GitHub mark (official Invertocat, mono path) — same path used elsewhere on
   the site for brand consistency. */
function GitHubMark({ className }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="currentColor"
      className={className}
      aria-hidden="true"
    >
      <path d="M12 0C5.37 0 0 5.37 0 12c0 5.31 3.435 9.795 8.205 11.385.6.105.825-.255.825-.57 0-.285-.015-1.23-.015-2.235-3.015.555-3.795-.735-4.035-1.41-.135-.345-.72-1.41-1.23-1.695-.42-.225-1.02-.78-.015-.795.945-.015 1.62.87 1.845 1.23 1.08 1.815 2.805 1.305 3.495.99.105-.78.42-1.305.765-1.605-2.67-.3-5.46-1.335-5.46-5.925 0-1.305.465-2.385 1.23-3.225-.12-.3-.54-1.53.12-3.18 0 0 1.005-.315 3.3 1.23.96-.27 1.98-.405 3-.405s2.04.135 3 .405c2.295-1.56 3.3-1.23 3.3-1.23.66 1.65.24 2.88.12 3.18.765.84 1.23 1.905 1.23 3.225 0 4.605-2.805 5.625-5.475 5.925.435.375.81 1.095.81 2.22 0 1.605-.015 2.895-.015 3.3 0 .315.225.69.825.57A12.02 12.02 0 0 0 24 12c0-6.63-5.37-12-12-12z" />
    </svg>
  );
}

/* Outline star (GitHub's `star-16` octicon) — the hollow shape is the unstarred
   signal; we never render the filled `star-fill` variant. */
function StarIcon({ className }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 16 16"
      fill="currentColor"
      className={className}
      aria-hidden="true"
    >
      <path d="M8 .25a.75.75 0 0 1 .673.418l1.882 3.815 4.21.612a.75.75 0 0 1 .416 1.279l-3.046 2.97.719 4.192a.751.751 0 0 1-1.088.791L8 12.347l-3.766 1.98a.75.75 0 0 1-1.088-.79l.72-4.194L.818 6.374a.75.75 0 0 1 .416-1.28l4.21-.611L7.327.668A.75.75 0 0 1 8 .25Zm0 2.445L6.615 5.5a.75.75 0 0 1-.564.41l-3.097.45 2.24 2.184a.75.75 0 0 1 .216.664l-.528 3.084 2.769-1.456a.75.75 0 0 1 .698 0l2.77 1.456-.53-3.084a.75.75 0 0 1 .216-.664l2.24-2.183-3.096-.45a.75.75 0 0 1-.564-.41L8 2.694Z" />
    </svg>
  );
}

export function GitHubStarPill({ repo = 'nubjs/nub', stars }: { repo?: string; stars: string | null }) {
  return (
    <a
      href={`https://github.com/${repo}`}
      target="_blank"
      rel="noopener noreferrer"
      aria-label={
        stars !== null
          ? `Star ${repo} on GitHub — ${stars} stars`
          : `Star ${repo} on GitHub`
      }
      className="group inline-flex h-9 items-center gap-2 rounded-full border border-dk-border bg-dk-card/60 ps-1.75 pe-2.5 text-sm font-medium text-dk-muted-foreground shadow-sm transition-colors hover:border-ember hover:text-dk-foreground"
    >
      <GitHubMark className="size-5 shrink-0 text-dk-foreground" />
      {/* Star + count read as one tight unit (the site is otherwise serif, so
          the count is forced to a system sans-serif — what a star count wants). */}
      <span className="flex items-center gap-1 font-[system-ui,-apple-system,'Segoe_UI',sans-serif]">
        <StarIcon className="size-3.5 shrink-0 text-dk-muted-foreground transition-colors group-hover:text-dk-foreground" />
        {stars !== null && (
          <span className="leading-none">{stars}</span>
        )}
      </span>
    </a>
  );
}
