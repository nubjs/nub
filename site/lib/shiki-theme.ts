import vesper from 'shiki/themes/vesper.mjs';
import { SITE_ANSI_PALETTE } from './ansi-palette.ts';

/* The code theme: `vesper`, plus the 16 terminal colors Darjeeling's ANSI renderer reads from a
   theme's `terminal.ansi*` entries. `vesper` defines none, and Darjeeling's fallbacks differ per
   color mode, while this site's code panel is the same near-black (#0b0a08) in both. So one theme
   serves as both the light and the dark one. The colors
   and the rules they follow are in `ansi-palette.ts`. */
export const codeTheme = {
  ...vesper,
  // A name of its own: Darjeeling looks the palette up by theme name.
  name: 'nub-vesper',
  colors: {
    ...vesper.colors,
    ...Object.fromEntries(
      Object.entries(SITE_ANSI_PALETTE).map(([slot, hex]) => [`terminal.ansi${slot[0]!.toUpperCase()}${slot.slice(1)}`, hex]),
    ),
  },
};
