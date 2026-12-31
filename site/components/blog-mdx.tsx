import { docsMdxComponents } from 'darjeeling/components';
import type { ComponentProps, ReactNode } from 'react';
import { AnsiPlayer } from './ansi-player';
import { Bench } from './code';
import { ExtensionsTable } from './extensions-table';
import { Figure } from './figure';
import { GetStarted } from './get-started';
import { InstallTabs } from './install-tabs';
import { NubIntro } from './nub-intro';
import { SectionHeading } from './section-heading';
import { ToolMatrix } from './tool-matrix';

// Neutral info glyph (lucide "info" path) drawn with currentColor so it inherits a
// muted tone — no loud accent. Inline SVG keeps us off a runtime icon dependency,
// matching the rest of the site's icon convention.
function InfoGlyph() {
  return (
    <svg
      aria-hidden
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      className="size-4 shrink-0 translate-y-[3px] text-dk-muted-foreground"
    >
      <circle cx="12" cy="12" r="10" />
      <path d="M12 16v-4" />
      <path d="M12 8h.01" />
    </svg>
  );
}

// A quiet card: no colored bar, no loud icon, the same for every type of callout
// (`> [!NOTE]` and its siblings arrive here too, lib/remark-github-alerts.ts).
function Callout({ title, children }: { title?: ReactNode; type?: string; children?: ReactNode }) {
  return (
    <div className="blog-callout">
      {title != null ? (
        <p className="font-medium">
          <span className="inline-flex items-baseline gap-2">
            <InfoGlyph />
            <span>{title}</span>
          </span>
        </p>
      ) : null}
      <div className="prose-no-margin text-dk-muted-foreground">{children}</div>
    </div>
  );
}

const heading = (as: ComponentProps<typeof SectionHeading>['as']) => (props: ComponentProps<'h1'>) => <SectionHeading {...props} as={as} />;

/** What a post can use: Darjeeling's components in the blog's styles (`.blog-prose`, app/marketing.css), and the site's own. */
export const blogComponents = docsMdxComponents({
  code: (props) => <code {...props} />,
  h1: heading('h1'),
  h2: heading('h2'),
  h3: heading('h3'),
  h4: heading('h4'),
  h5: heading('h5'),
  h6: heading('h6'),
  Callout,
  Bench,
  ToolMatrix,
  ExtensionsTable,
  InstallTabs,
  NubIntro,
  GetStarted,
  Figure,
  AnsiPlayer,
});
