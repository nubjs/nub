'use client';

import { useState, type ReactNode } from 'react';
import { Terminal } from './code';

/* High-level overview of the toolchain, up front: four color-coded commands,
   one per accent, that recur throughout the page. Plaintext tabs over a
   horizontal panel that mirrors the band subsections below — the panel leads
   with the command pill as its accent header. No auto-cycling; the reader drives. */

function Mono({ children }: { children: ReactNode }) {
  // 0.95em — Geist Mono a tick under x-height parity with Encode Sans (see the Mono
  // in page.tsx / the inline-`code` rule in global.css).
  return <span className="font-mono text-[0.95em] tracking-[-0.005em] text-dk-foreground">{children}</span>;
}

function Chevron({ dir }: { dir: 'left' | 'right' }) {
  return (
    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d={dir === 'left' ? 'm15 18-6-6 6-6' : 'm9 18 6-6-6-6'} />
    </svg>
  );
}

type Accent = 'ember' | 'acid' | 'sky' | 'orchid' | 'pink';
type NodeVersion = { full: string; major: string };

const buildPieces = (node: NodeVersion): {
  accent: Accent;
  command: string;
  label: string;
  title: string;
  blurb: ReactNode;
  replaces: string[];
  lines: { cmd?: string; comment?: string; out?: string }[];
}[] => [
  {
    accent: 'ember',
    command: 'nub <file>',
    label: 'File runner',
    title: 'A TypeScript-first Node.js',
    blurb: (
      <>
        Run <Mono>.ts</Mono>, <Mono>.tsx</Mono>, and <Mono>.jsx</Mono> on stock Node with full
        support for <Mono>tsconfig.json</Mono>, <Mono>.env</Mono> loading, and modern syntax and
        Web APIs.
      </>
    ),
    replaces: ['tsx', 'ts-node', 'tsconfig-paths', 'dotenv'],
    lines: [
      { out: '# run a TypeScript file' },
      { cmd: 'nub index.ts' },
      { out: '# restart on changes' },
      { cmd: 'nub watch src/server.ts' },
    ],
  },
  {
    accent: 'acid',
    command: 'nub run',
    label: 'Script runner',
    title: 'A 24× faster pnpm run',
    blurb: (
      <>
        A drop-in for <Mono>npm run</Mono> and <Mono>pnpm run</Mono> with lifecycle hooks, env
        vars, and workspaces, minus the per-call JS startup these tools pay.
      </>
    ),
    replaces: ['npm run', 'pnpm run'],
    lines: [
      { out: '# run a package.json script' },
      { cmd: 'nub run dev' },
      { out: '# every workspace, in dependency order' },
      { cmd: 'nub -r run build' },
    ],
  },
  {
    accent: 'sky',
    command: 'nubx',
    label: 'Package runner',
    title: 'A 19× faster npx',
    blurb: (
      <>
        Resolves <Mono>node_modules/.bin</Mono> in Rust and execs the binary directly — no
        Node process in the wrapper.
      </>
    ),
    replaces: ['npx', 'pnpm exec'],
    lines: [
      { out: '# run a local CLI, fast' },
      { cmd: 'nubx prisma generate' },
      { out: "# your install's exact binary" },
      { cmd: 'nubx eslint .' },
    ],
  },
  {
    accent: 'pink',
    command: 'nub install',
    label: 'Package manager',
    title: 'A built-in package manager',
    blurb: (
      <>
        A pnpm-compatible package manager, built in. It reads the lockfile your project already
        has — pnpm, npm, or bun — writes the same format back, and configures itself from your{' '}
        <Mono>.npmrc</Mono>{' '}and workspaces.
      </>
    ),
    replaces: ['pnpm install', 'npm install', 'corepack'],
    lines: [
      { out: '# a real install, against your lockfile' },
      { cmd: 'nub install' },
      { out: '# frozen + clean, for CI' },
      { cmd: 'nub ci' },
    ],
  },
  {
    accent: 'orchid',
    command: 'nub node',
    label: 'Node version manager',
    title: 'A built-in Node version manager',
    blurb: (
      <>
        Reads <Mono>.node-version</Mono> / <Mono>.nvmrc</Mono> and installs the right Node
        from nodejs.org. Replaces <Mono>nvm</Mono> and <Mono>fnm</Mono>.
      </>
    ),
    replaces: ['nvm', 'fnm'],
    lines: [
      { cmd: `echo ${node.major} > .node-version` },
      { cmd: 'nub hello.ts' },
      { out: `Using Node.js ${node.full} (resolved from .node-version)` },
      { out: 'Installed in 9.8s' },
      { out: 'Hello world!' },
    ],
  },
];

const TAB: Record<Accent, { text: string; active: string; hover: string; pill: string; dot: string }> = {
  ember: { text: 'text-ember', active: 'border-ember/50 bg-ember/10', hover: 'hover:bg-ember/10', pill: 'border-ember/40 text-ember', dot: 'bg-ember' },
  acid: { text: 'text-acid', active: 'border-acid/50 bg-acid/10', hover: 'hover:bg-acid/10', pill: 'border-acid/40 text-acid', dot: 'bg-acid' },
  sky: { text: 'text-sky', active: 'border-sky/50 bg-sky/10', hover: 'hover:bg-sky/10', pill: 'border-sky/40 text-sky', dot: 'bg-sky' },
  orchid: { text: 'text-orchid', active: 'border-orchid/50 bg-orchid/10', hover: 'hover:bg-orchid/10', pill: 'border-orchid/40 text-orchid', dot: 'bg-orchid' },
  pink: { text: 'text-pink', active: 'border-pink/50 bg-pink/10', hover: 'hover:bg-pink/10', pill: 'border-pink/40 text-pink', dot: 'bg-pink' },
};

export function ToolkitTabs({ node }: { node: NodeVersion }) {
  const PIECES = buildPieces(node);
  const [active, setActive] = useState(0);
  const piece = PIECES[active];
  const tab = TAB[piece.accent];
  const go = (delta: number) => setActive((i) => (i + delta + PIECES.length) % PIECES.length);

  return (
    <div className="mx-auto max-w-5xl">
      {/* Plaintext segmented tabs: one outer border; active/hover lifts into a pill. */}
      <div className="flex justify-center">
        <div
          role="tablist"
          aria-label="Toolchain commands"
          className="inline-flex flex-wrap justify-center gap-1 rounded-xl border border-dk-border bg-dk-muted/30 p-1.5"
        >
          {PIECES.map((p, i) => {
            const t = TAB[p.accent];
            const on = i === active;
            return (
              <button
                key={p.command}
                role="tab"
                aria-selected={on}
                onClick={() => setActive(i)}
                className={`rounded-lg border px-4 py-1.5 text-sm font-normal ${t.text} ${
                  on ? t.active : `border-transparent ${t.hover}`
                }`}
              >
                {p.label}
              </button>
            );
          })}
        </div>
      </div>

      {/* Horizontal panel — same shape as the band subsections below. */}
      <div className="mt-12 grid items-center gap-10 lg:min-h-[244px] lg:grid-cols-2">
        <div className="min-w-0">
          <span
            className={`inline-flex items-center gap-2 rounded-full border bg-dk-card/50 px-3.5 py-1 font-mono text-sm ${tab.pill}`}
          >
            <span aria-hidden>$</span>
            <span>{piece.command}</span>
          </span>
          <h3 className="mt-4 text-balance font-display text-2xl font-medium leading-snug md:text-3xl">
            {piece.title}
          </h3>
          <p className="mt-4 text-pretty text-lg leading-relaxed text-dk-muted-foreground">
            {piece.blurb}
          </p>
          <div className="mt-5 flex flex-wrap items-center gap-2">
            <span className="text-sm text-dk-muted-foreground">Replaces</span>
            {piece.replaces.map((r) => (
              <span
                key={r}
                className="rounded-md border border-dk-border bg-dk-card/40 px-2.5 py-1 font-mono text-xs text-dk-muted-foreground"
              >
                {r}
              </span>
            ))}
          </div>
        </div>
        <div className="min-w-0">
          <Terminal lines={piece.lines} />
        </div>
      </div>

      {/* Carousel controls: chevrons flanking position dots. */}
      <div className="mt-10 flex items-center justify-center gap-4">
        <button
          type="button"
          aria-label="Previous"
          onClick={() => go(-1)}
          className="rounded-md border border-dk-border p-1.5 text-dk-muted-foreground hover:border-dk-foreground/30 hover:text-dk-foreground"
        >
          <Chevron dir="left" />
        </button>
        <div className="flex items-center gap-2">
          {PIECES.map((p, i) => (
            <button
              key={p.command}
              type="button"
              aria-label={`Show ${p.label}`}
              aria-current={i === active}
              onClick={() => setActive(i)}
              // 24×24 hit area (WCAG 2.5.8) with an 8px visual dot centered inside.
              className="group grid h-6 w-6 place-items-center rounded-full"
            >
              <span
                aria-hidden
                className={`block h-2 w-2 rounded-full ${i === active ? TAB[p.accent].dot : 'bg-dk-border group-hover:bg-dk-muted-foreground'}`}
              />
            </button>
          ))}
        </div>
        <button
          type="button"
          aria-label="Next"
          onClick={() => go(1)}
          className="rounded-md border border-dk-border p-1.5 text-dk-muted-foreground hover:border-dk-foreground/30 hover:text-dk-foreground"
        >
          <Chevron dir="right" />
        </button>
      </div>
    </div>
  );
}
