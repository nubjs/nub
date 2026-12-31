import type { ReactNode } from 'react';

/* A captioned image for blog and docs prose. Every image on the site carries a
   caption, so the caption is required rather than optional; `href` wraps the
   image in a link (a screenshot of a comment links to the comment).
   `darkSrc` names a second, dark-theme rendering of the same image (the
   transparent chart pair the nub-charts skill emits); the site toggles themes
   with the `dark` class, not a media query, so the swap is two images gated
   by that class rather than a `<picture>` source. A chart carries no border:
   its bars are the edge. */
export function Figure({
  src,
  darkSrc,
  alt,
  caption,
  href,
}: {
  src: string;
  darkSrc?: string;
  alt: string;
  caption: ReactNode;
  href?: string;
}) {
  const frame = darkSrc ? 'w-full' : 'w-full rounded-lg border border-dk-border';
  const img = darkSrc ? (
    <>
      <img src={src} alt={alt} className={`${frame} dark:hidden`} />
      <img src={darkSrc} alt={alt} className={`${frame} hidden dark:block`} />
    </>
  ) : (
    <img src={src} alt={alt} className={frame} />
  );
  return (
    <figure className="not-prose my-8">
      {href ? (
        <a href={href} target="_blank" rel="noreferrer" className="block">
          {img}
        </a>
      ) : (
        img
      )}
      {/* Capped at 60% of the column and centered. A caption set to the full
          measure reads as body copy and competes with the figure above it. */}
      <figcaption className="mx-auto mt-3 max-w-full sm:max-w-[60%] text-center text-sm leading-relaxed text-dk-muted-foreground">
        {caption}
      </figcaption>
    </figure>
  );
}
