import vesper from 'shiki/themes/vesper.mjs';

/* The code theme: `vesper`, plus the 16 terminal colors Darjeeling's ANSI renderer reads from a
   theme's `terminal.ansi*` entries. `vesper` defines none, and Darjeeling's fallbacks differ per
   color mode, while this site's code panel is the same near-black (#0b0a08) in both. So one theme
   serves as both the light and the dark one.

   THREE RULES BUILD THIS TABLE, and every value is either a site token or a stated derivation of
   one — nothing is picked by eye.

   1. NORMALS ARE SITE TOKENS. Each of the six chromatic slots takes the dark-panel accent from
      `global.css` that occupies it, and `white` / `brightBlack` take the panel's own foreground and
      muted. `cyan` is the one slot the site has never needed a color for, so it is CONSTRUCTED as a
      sibling of `--color-acid`: acid is hsl(135, 71%, 60%), and this is the same saturation and
      lightness at hue 175. Mixing an existing token toward the background instead was tried and
      rejected — at 38-48% saturation it read as a dull sage next to accents that all sit at 71-100%.
   2. BRIGHTS ARE THE NORMAL LIFTED 35% TOWARD WHITE, so the bright row keeps its hue and gains only
      weight.
   3. EXCEPT WHERE THE SITE ALREADY OWNS A LIGHTER SIBLING, which beats a derived lift.
      `brightMagenta` is `--color-orchid` and `brightCyan` is the #99ffe4 mint. Lifted pink (#ffa1cf)
      sat too close to pink to read as a separate color, which is also why `magenta` is pink rather
      than orchid: orchid as the NORMAL magenta collided with `--color-sky` on the line above it in a
      real transcript.

   Contrast is measured against #0b0a08. Every entry clears WCAG AA (4.5:1) except `black`, which is
   deliberately the dimmest thing on the panel at 3.25:1. */
const ANSI_PALETTE = {
  Black: '#65625b', //          3.25:1  foreground mixed 60% toward the panel
  Red: '#ff5d3b', //            6.48:1  --color-ember
  Green: '#4fe173', //         11.64:1  --color-acid
  Yellow: '#fbbf24', //        11.85:1  --status-warn
  Blue: '#7bb0ff', //           8.95:1  --color-sky
  Magenta: '#ff6fb5', //        7.72:1  --color-pink
  Cyan: '#51e1d5', //          12.33:1  acid's saturation and lightness at hue 175
  White: '#ece6d8', //         15.90:1  --nub-code-foreground
  BrightBlack: '#9f988c', //    6.92:1  --nub-code-muted, matching dimmed output
  BrightRed: '#ff9680', //      9.35:1
  BrightGreen: '#8deca4', //   13.82:1
  BrightYellow: '#fcd571', //  14.04:1
  BrightBlue: '#a9ccff', //    12.03:1
  BrightMagenta: '#c9a3ff', //  9.58:1  --color-orchid, per rule 3
  BrightCyan: '#99ffe4', //    16.75:1  the site's mint, per rule 3
  BrightWhite: '#ffffff', //   19.79:1
};

export const codeTheme = {
  ...vesper,
  // A name of its own: Darjeeling looks the palette up by theme name.
  name: 'nub-vesper',
  colors: {
    ...vesper.colors,
    ...Object.fromEntries(Object.entries(ANSI_PALETTE).map(([slot, hex]) => [`terminal.ansi${slot}`, hex])),
  },
};
