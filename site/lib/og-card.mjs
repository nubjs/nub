/* ----------------------------------------------------------------------------
   The link preview cards: the homepage's, drawn at build time
   (`app/routes/opengraph-image.ts`), and the one `/og` draws for each address
   (`api/og.mjs`). An ink ground, the ember accent, a mono eyebrow over a large
   title, and the wordmark with its ember full-stop.

   Plain JavaScript, with elements built by `createElement`, because Vercel runs
   `api/` as it is written while Vite bundles the route.

   `@vercel/og` rasterizes the elements with Satori, which cannot read CSS
   `@font-face` rules: it needs raw font buffers. Encode Sans is in `public/` and
   IBM Plex Mono in `assets/og-fonts/`. Everything here is pure layout + inline
   styles, the only shape Satori supports. (Encode Sans has no italic; the
   homepage accent is carried by the ember colour plus a heavier weight rather
   than a slant.)
---------------------------------------------------------------------------- */
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { createElement as h } from 'react';
import { ImageResponse } from '@vercel/og';

const SIZE = { width: 1200, height: 630 };

/* Homepage palette (global.css). Kept literal so Satori — which has no access
   to CSS custom properties — renders the same ink/ember the site does. */
const INK = '#100f0d';
const FOREGROUND = '#ece6d8';
const MUTED = '#aba297';
const EMBER = '#ff5d3b';
const BORDER = '#2a2620';

/** @type {{ name: string; data: Buffer; weight: 400 | 500 | 600; style: 'normal' }[] | undefined} */
let fonts;

/** The cards' fonts, read once from the site's folder. */
function loadFonts(/** @type {string} */ siteDir) {
  const font = (/** @type {string} */ name, /** @type {400 | 500 | 600} */ weight, /** @type {string} */ file) => ({
    name,
    data: readFileSync(path.join(siteDir, file)),
    weight,
    style: /** @type {const} */ ('normal'),
  });
  return (fonts ??= [
    font('Encode Sans', 400, 'public/encode-sans-regular.ttf'),
    font('Encode Sans', 500, 'public/encode-sans-medium.ttf'),
    font('Encode Sans', 600, 'public/encode-sans-semibold.ttf'),
    font('IBM Plex Mono', 400, 'assets/og-fonts/plexmono-regular.ttf'),
    font('IBM Plex Mono', 500, 'assets/og-fonts/plexmono-medium.ttf'),
  ]);
}

/* The `nub.` wordmark — Encode Sans display sans, ember full-stop. Matches the
   footer treatment on the homepage. */
function wordmark(/** @type {number} */ size) {
  return h(
    'div',
    {
      style: {
        display: 'flex',
        fontFamily: 'Encode Sans',
        fontWeight: 500,
        fontSize: size,
        letterSpacing: '-0.015em',
        color: FOREGROUND,
        lineHeight: 1,
      },
    },
    'nub',
    h('span', { style: { color: EMBER } }, '.'),
  );
}

/* Size the headline by length: short titles read large, long ones step down so
   they still fit the card with clear space above the footer wordmark (the
   longest bucket wraps to three lines). Sized generously — these cards render
   small in a feed, so the title has to carry from a thumbnail. Element titles
   (the home tagline) use a fixed size since their length can't be measured
   here. */
function titleFontSize(/** @type {import('react').ReactElement | string} */ title) {
  if (typeof title !== 'string') return '108px';
  if (title.length <= 16) return '132px';
  if (title.length <= 24) return '112px';
  if (title.length <= 40) return '92px';
  if (title.length <= 58) return '80px';
  return '72px';
}

/* The dot grid of the hero (`.dot-grid` in marketing.css). Satori drops a CSS
   radial-gradient pattern, so it is an SVG pattern under a fading mask. */
const dotGrid = () =>
  h(
    'svg',
    { width: SIZE.width, height: SIZE.height, style: { position: 'absolute', top: 0, left: 0 } },
    h(
      'defs',
      null,
      h('pattern', { id: 'dots', width: '22', height: '22', patternUnits: 'userSpaceOnUse' }, h('circle', { cx: '1', cy: '1', r: '1', fill: FOREGROUND, fillOpacity: '0.22' })),
      h('linearGradient', { id: 'fade', x1: '0', y1: '0', x2: '0', y2: '1' }, h('stop', { offset: '0', stopColor: '#fff' }), h('stop', { offset: '0.75', stopColor: '#000' })),
      h('mask', { id: 'fade-mask' }, h('rect', { width: '100%', height: '100%', fill: 'url(#fade)' })),
    ),
    h('rect', { width: '100%', height: '100%', fill: 'url(#dots)', mask: 'url(#fade-mask)' }),
  );

/* Hairline frame, set in from the bleed — gives the card an editorial border
   without competing with the headline. */
const frame = () => h('div', { style: { position: 'absolute', inset: '28px', border: `1px solid ${BORDER}`, borderRadius: '20px' } });

/* The eyebrow and headline are pinned top-left, the title directly under the
   eyebrow, and the footer anchors the bottom: wordmark left, domain right. No
   subtitle: at feed-thumbnail size a big title reads where a paragraph wouldn't. */
function card(/** @type {{ title: import('react').ReactElement | string; eyebrow?: string }} */ { title, eyebrow }) {
  return h(
    'div',
    {
      style: {
        width: '100%',
        height: '100%',
        display: 'flex',
        flexDirection: 'column',
        justifyContent: 'space-between',
        position: 'relative',
        backgroundColor: INK,
        padding: '80px',
        fontFamily: 'Encode Sans',
      },
    },
    dotGrid(),
    frame(),
    h(
      'div',
      { style: { display: 'flex', flexDirection: 'column', position: 'relative' } },
      eyebrow
        ? h(
            'div',
            {
              style: {
                display: 'flex',
                alignItems: 'center',
                fontFamily: 'IBM Plex Mono',
                fontWeight: 500,
                fontSize: '30px',
                letterSpacing: '0.18em',
                textTransform: 'uppercase',
                color: EMBER,
                marginBottom: '32px',
              },
            },
            eyebrow,
          )
        : null,
      h(
        'div',
        {
          style: {
            display: 'flex',
            flexWrap: 'wrap',
            fontFamily: 'Encode Sans',
            fontWeight: 500,
            fontSize: titleFontSize(title),
            lineHeight: 1.02,
            letterSpacing: '-0.02em',
            color: FOREGROUND,
            maxWidth: '1040px',
          },
        },
        title,
      ),
    ),
    h(
      'div',
      { style: { display: 'flex', alignItems: 'center', justifyContent: 'space-between', position: 'relative' } },
      wordmark(48),
      h(
        'div',
        {
          style: {
            display: 'flex',
            fontFamily: 'IBM Plex Mono',
            fontWeight: 400,
            // Sized so the mono x-height matches the 48px Encode Sans wordmark's
            // x-height (Plex Mono 0.516/em vs Encode 0.543/em → ~48px), so the
            // domain reads at the same optical size as "nub." across the footer.
            fontSize: '48px',
            letterSpacing: '0.02em',
            color: MUTED,
          },
        },
        'nubjs.com',
      ),
    ),
  );
}

/**
 * A card as a PNG response.
 * @param {{ title: import('react').ReactElement | string; eyebrow?: string }} props
 * @param {{ siteDir: string; headers?: Record<string, string> }} options `siteDir` holds `public/` and `assets/`.
 */
export function renderOgImage(props, { siteDir, headers }) {
  return new ImageResponse(/** @type {any} */ (card(props)), { ...SIZE, fonts: loadFonts(siteDir), headers });
}

/**
 * The homepage card: the punchy tagline, "all-in-one" set in ember + a heavier
 * weight to match the homepage accent treatment. No eyebrow: the tagline carries it.
 * @param {{ siteDir: string }} options
 */
export function renderHomeOgImage(options) {
  const title = h(
    'div',
    { style: { display: 'flex', flexWrap: 'wrap' } },
    h('span', { style: { display: 'flex' } }, 'The\u00a0'),
    h('span', { style: { display: 'flex', fontWeight: 600, color: EMBER } }, 'all-in-one'),
    h('span', { style: { display: 'flex' } }, '\u00a0Node.js toolkit'),
  );
  return renderOgImage({ title }, options);
}
