import { Link, ThemeSwitch } from 'darjeeling/components';
import { useLocation } from 'darjeeling/route';
import { useEffect, useId, useRef, useState, type ReactNode } from 'react';
import { flushSync } from 'react-dom';
import { GitHubStarPill } from './github-star-pill';

/* The wordmark — stylized with a trailing period as a logo.
   It's text-lg against the text-sm nav links, and the nav row shares a baseline,
   so the larger glyphs put the wordmark's optical center ~0.75px ABOVE the nav's
   — it reads as riding high even though the baselines are mathematically aligned.
   Nudge it down that 0.75px (relative, no layout shift) to optically center it
   with Docs/Blog. (Pure optics; the baselines were already identical.) */
function Wordmark() {
  return (
    <span className="relative top-[0.75px] font-display text-lg font-medium tracking-tight text-dk-foreground">
      nub<span className="text-ember">.</span>
    </span>
  );
}

/* The nav links (Docs/Blog) are 14px; the wordmark is 18px. Their line boxes
   center identically, but the ink CENTER-OF-MASS does not — the larger wordmark's
   glyph mass sits lower, so flush-centered links read as riding high next to it.
   Measured via an alpha-weighted-centroid rasterization of each label: wordmark
   COM 34.42px vs unnudged links 32.10px. Wrapping the label in this relative span
   is itself worth ~1.5px of the correction (it re-boxes the flex child); the
   remaining top:0.8px lands the links' COM at 34.40 — one optical center. */
function NavLabel({ children }: { children: ReactNode }) {
  return <span className="relative top-[0.8px]">{children}</span>;
}

const LINKS = [
  { label: 'Docs', href: '/docs' },
  { label: 'Blog', href: '/blog' },
];

const ICON = { width: 24, height: 24, viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', strokeWidth: 2, strokeLinecap: 'round', strokeLinejoin: 'round', 'aria-hidden': true } as const;

function SearchIcon({ className }: { className?: string }) {
  return (
    <svg {...ICON} className={className}>
      <path d="m21 21-4.34-4.34" />
      <circle cx="11" cy="11" r="8" />
    </svg>
  );
}

/**
 * Opens Darjeeling's search with the key that opens it from anywhere. Inside the press, so that a
 * phone raises its keyboard for the field the dialog focuses.
 */
const openSearch = () => flushSync(() => window.dispatchEvent(new KeyboardEvent('keydown', { key: '/' })));

/** ⌘ on a Mac, Ctrl elsewhere, known once the page is in a browser. */
function useMetaKey() {
  const [key, setKey] = useState('⌘');
  useEffect(() => {
    if (/Windows|Linux/i.test(navigator.userAgent)) setKey('Ctrl');
  }, []);
  return key;
}

const KEY = 'rounded-md border bg-dk-background px-1.5';
const ICON_BUTTON =
  'inline-flex items-center justify-center rounded-md transition-colors duration-100 hover:bg-dk-accent hover:text-dk-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-dk-ring';

/** The bar at the top of the homepage, the blog and the schema index, with a menu below 48rem. */
export function SiteHeader({ stars }: { stars: string | null }) {
  const { pathname } = useLocation();
  const [open, setOpen] = useState(false);
  const header = useRef<HTMLElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useId();
  const metaKey = useMetaKey();
  const active = (href: string) => pathname === href || pathname.startsWith(`${href}/`);

  // Escape or a press outside closes the menu, and so does following one of its links.
  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      setOpen(false);
      trigger.current?.focus();
    };
    const onPointerDown = (event: PointerEvent) => {
      if (!header.current?.contains(event.target as Node)) setOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('pointerdown', onPointerDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('pointerdown', onPointerDown);
    };
  }, [open]);
  useEffect(() => setOpen(false), [pathname]);

  return (
    <header ref={header} className="sticky top-0 z-40 h-14" aria-label="Main">
      <div className={`border-b bg-dk-background/80 backdrop-blur-lg transition-colors ${open ? 'max-md:rounded-b-2xl max-md:shadow-lg' : ''}`}>
        <nav className="mx-auto flex h-14 w-full max-w-[1400px] items-center px-4">
          <Link href="/" className="inline-flex items-center gap-2.5 font-semibold">
            <Wordmark />
          </Link>
          <ul className="flex flex-row items-center gap-2 px-6 max-sm:hidden">
            {LINKS.map(({ label, href }) => (
              <li key={href} className="text-sm">
                <Link
                  href={href}
                  data-active={active(href)}
                  className="inline-flex items-center gap-1 p-2 text-dk-muted-foreground transition-colors hover:text-dk-accent-foreground data-[active=true]:text-dk-primary"
                >
                  <NavLabel>{label}</NavLabel>
                </Link>
              </li>
            ))}
          </ul>

          <div className="flex flex-1 flex-row items-center justify-end gap-1.5 max-md:hidden">
            <button
              type="button"
              onClick={openSearch}
              aria-haspopup="dialog"
              className="inline-flex w-full max-w-[240px] items-center gap-2 rounded-full border bg-dk-secondary/50 p-1.5 ps-2.5 text-sm text-dk-muted-foreground transition-colors hover:bg-dk-accent hover:text-dk-accent-foreground"
            >
              <SearchIcon className="size-4" />
              Search
              <div className="ms-auto inline-flex gap-0.5">
                <kbd className={KEY}>{metaKey}</kbd>
                <kbd className={KEY}>K</kbd>
              </div>
            </button>
            <ThemeSwitch />
            <GitHubStarPill stars={stars} />
          </div>

          <div className="-me-1.5 ms-auto flex flex-row items-center md:hidden">
            <button type="button" onClick={openSearch} aria-label="Open Search" aria-haspopup="dialog" className={`${ICON_BUTTON} p-2`}>
              <SearchIcon className="size-4.5" />
            </button>
            <button
              ref={trigger}
              type="button"
              onClick={() => setOpen(!open)}
              aria-label="Toggle Menu"
              aria-expanded={open}
              aria-controls={menu}
              className={`${ICON_BUTTON} p-1.5 ${open ? 'bg-dk-accent/50' : ''}`}
            >
              <svg {...ICON} className={`size-5.5 transition-transform duration-300 ${open ? 'rotate-180' : ''}`}>
                <path d="m6 9 6 6 6-6" />
              </svg>
            </button>
          </div>
        </nav>

        <div id={menu} className="nub-menu mx-auto max-w-[1400px] md:hidden" data-open={open || undefined}>
          <div className="min-h-0 overflow-hidden">
            <div className="flex flex-col p-4 sm:flex-row sm:items-center sm:justify-end">
              {LINKS.map(({ label, href }) => (
                <Link
                  key={href}
                  href={href}
                  onClick={() => setOpen(false)}
                  data-active={active(href)}
                  className="inline-flex items-center gap-2 py-1.5 transition-colors hover:text-dk-popover-foreground/50 data-[active=true]:font-medium data-[active=true]:text-dk-primary sm:hidden"
                >
                  <NavLabel>{label}</NavLabel>
                </Link>
              ))}
              <div className="-ms-1.5 flex flex-row items-center gap-2 max-sm:mt-2">
                <GitHubStarPill stars={stars} />
                <div role="separator" className="flex-1" />
                <ThemeSwitch />
              </div>
            </div>
          </div>
        </div>
      </div>
    </header>
  );
}
