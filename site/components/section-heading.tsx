import { useRef, useState, type ComponentPropsWithoutRef, type ReactNode } from 'react';

/* A post's heading: the text links to itself, and a button shown on hover copies a link to the
   section that carries a `?section=<slug>` query param beside the `#<slug>` fragment, as the docs'
   headings do. The query is the part a server sees. Icons are inline SVG per the site's
   no-icon-dependency convention. */

const ICON = { viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', strokeWidth: 2, strokeLinecap: 'round', strokeLinejoin: 'round', className: 'size-4', 'aria-hidden': true } as const;

function LinkGlyph() {
  return (
    <svg {...ICON}>
      <path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" />
      <path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" />
    </svg>
  );
}

function CheckGlyph() {
  return (
    <svg {...ICON}>
      <path d="M20 6 9 17l-5-5" />
    </svg>
  );
}

type HeadingProps = ComponentPropsWithoutRef<'h1'> & {
  as: 'h1' | 'h2' | 'h3' | 'h4' | 'h5' | 'h6';
  /** The section as Markdown, which Darjeeling's own headings copy. */
  'data-section'?: string;
  children?: ReactNode;
};

export function SectionHeading({ as: As, children, 'data-section': _section, ...props }: HeadingProps) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<number>(undefined);

  // A heading without an id (rare) has nothing to link to.
  if (!props.id) return <As {...props}>{children}</As>;

  const copy = () => {
    const { origin, pathname } = window.location;
    void navigator.clipboard.writeText(`${origin}${pathname}?section=${encodeURIComponent(props.id!)}#${props.id}`).then(() => {
      window.clearTimeout(timer.current);
      setCopied(true);
      timer.current = window.setTimeout(() => setCopied(false), 1500);
    });
  };

  return (
    <As {...props} className="group/heading flex scroll-m-28 flex-row items-center gap-1">
      <a data-card="" href={`#${props.id}`}>
        {children}
      </a>
      <button
        type="button"
        aria-label="Copy link to section"
        onClick={copy}
        className="not-prose inline-flex shrink-0 items-center justify-center rounded-md p-2 text-dk-muted-foreground opacity-0 transition-opacity hover:bg-dk-accent hover:text-dk-accent-foreground focus-visible:opacity-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-dk-ring group-hover/heading:opacity-100"
      >
        {copied ? <CheckGlyph /> : <LinkGlyph />}
      </button>
    </As>
  );
}
