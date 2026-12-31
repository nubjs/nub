import type { TOCItemType } from 'darjeeling/components';
import { useEffect, useRef, useState, type CSSProperties } from 'react';
import { TocStarNudge } from '@/components/toc-star-nudge';

/** The ids of the headings in view, or the one nearest the top of the window when none is. */
function useHeadingsInView(ids: string[]): Set<string> {
  const [active, setActive] = useState<Set<string>>(new Set());
  const key = ids.join();
  useEffect(() => {
    const headings = key.split(',').flatMap((id) => document.getElementById(id) ?? []);
    const inView = new Set<string>();
    const update = (entries: IntersectionObserverEntry[]) => {
      for (const { target, isIntersecting } of entries) {
        if (isIntersecting) inView.add(target.id);
        else inView.delete(target.id);
      }
      if (inView.size > 0) return setActive(new Set(inView));
      const distance = (heading: Element) => Math.abs(heading.getBoundingClientRect().top);
      const nearest = headings.reduce<Element | undefined>((best, heading) => (best && distance(best) <= distance(heading) ? best : heading), undefined);
      setActive(new Set(nearest ? [nearest.id] : []));
    };
    // In view once nearly all of the heading is.
    const observer = new IntersectionObserver(update, { threshold: 0.9 });
    for (const heading of headings) observer.observe(heading);
    return () => observer.disconnect();
  }, [key]);
  return active;
}

const idOf = (item: TOCItemType) => decodeURIComponent(item.url.slice(1));

/** Where an entry's text starts, by its heading's level. */
const INDENT: Record<number, string> = { 2: 'ps-3', 3: 'ps-6' };

/**
 * A post's contents, in the gutter beside it: the headings, the ones in view in the accent, and a
 * thumb on the rail beside those. The `<aside>` around it (app/routes/blog-post.tsx) places it.
 */
export function BlogTOC({ toc }: { toc: TOCItemType[] }) {
  const active = useHeadingsInView(toc.map(idOf));
  const list = useRef<HTMLDivElement>(null);
  const [thumb, setThumb] = useState<{ top: number; bottom: number }>();

  useEffect(() => {
    const rail = list.current;
    if (!rail) return;
    const measure = () => {
      const entries = [...rail.querySelectorAll<HTMLElement>('a[data-active=true]')];
      if (entries.length === 0) return setThumb(undefined);
      const first = entries[0]!;
      const last = entries.at(-1)!;
      setThumb({
        top: first.offsetTop + parseFloat(getComputedStyle(first).paddingTop),
        bottom: last.offsetTop + last.clientHeight - parseFloat(getComputedStyle(last).paddingBottom),
      });
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(rail);
    return () => observer.disconnect();
  }, [active]);

  return (
    <>
      <h3 className="inline-flex items-center gap-1.5 font-mono text-xs uppercase tracking-[0.14em] text-dk-muted-foreground">
        <svg
          aria-hidden
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2}
          strokeLinecap="round"
          strokeLinejoin="round"
          className="size-3.5"
        >
          <path d="M17 6.1H3M21 12.1H3M15.1 18H3" />
        </svg>
        On this page
      </h3>
      <div className="relative ms-px mt-3 min-h-0 overflow-auto py-3 text-sm [scrollbar-width:none] mask-[linear-gradient(to_bottom,transparent,white_16px,white_calc(100%-16px),transparent)]">
        <div ref={list} className="blog-toc relative flex flex-col border-s border-dk-foreground/10">
          <div
            aria-hidden
            className="absolute inset-y-0 -start-px w-px bg-dk-primary transition-[clip-path]"
            style={{ clipPath: thumb ? `polygon(0 ${thumb.top}px, 100% ${thumb.top}px, 100% ${thumb.bottom}px, 0 ${thumb.bottom}px)` : 'polygon(0 0)' } as CSSProperties}
          />
          {toc.map((item) => (
            <a
              key={item.url}
              href={item.url}
              data-active={active.has(idOf(item))}
              className={`scroll-m-4 py-1.5 text-dk-muted-foreground transition-colors wrap-anywhere first-of-type:pt-0 last:pb-0 hover:text-dk-accent-foreground data-[active=true]:text-dk-primary ${INDENT[item.depth] ?? 'ps-8'}`}
            >
              {item.title}
            </a>
          ))}
        </div>
      </div>
      <TocStarNudge href="https://github.com/nubjs/nub" />
    </>
  );
}
