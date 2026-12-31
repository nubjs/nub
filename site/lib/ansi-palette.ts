/* The 16 terminal colors of the site's code panel, used twice: `shiki-theme.ts` gives them to the
   code theme, which colors ```ansi fences, and `ansi-screen.ts` paints a recorded session with them.
   A recording and a static fence of the same output have to be indistinguishable.

   THREE RULES BUILD THIS TABLE, and every value is either a site token or a
   stated derivation of one — nothing is picked by eye.

   1. NORMALS ARE SITE TOKENS. Each of the six chromatic slots takes the
      dark-panel accent from `global.css` that occupies it, and `white` /
      `brightBlack` take the panel's own foreground and muted. `cyan` is the one
      slot the site has never needed a color for, so it is CONSTRUCTED as a
      sibling of `--color-acid`: acid is hsl(135, 71%, 60%), and this is the same
      saturation and lightness at hue 175. Mixing an existing token toward the
      background instead was tried and rejected — at 38-48% saturation it read as
      a dull sage next to accents that all sit at 71-100%.
   2. BRIGHTS ARE THE NORMAL LIFTED 35% TOWARD WHITE, so the bright row keeps
      its hue and gains only weight.
   3. EXCEPT WHERE THE SITE ALREADY OWNS A LIGHTER SIBLING, which beats a
      derived lift. `brightMagenta` is `--color-orchid` and `brightCyan` is the
      #99ffe4 mint — both counted on the rendered homepage (orchid once, mint
      fourteen times), so both are colors a reader has already met. Lifted pink
      (#ffa1cf) sat too close to pink to read as a separate color at all, and
      this is also why `magenta` is pink rather than orchid: orchid as the NORMAL
      magenta collided with `--color-sky` on the line above it in a real
      transcript, which is the exact confusion ANSI color exists to prevent.

   Contrast is measured against the panel's #0b0a08. Every entry clears WCAG AA
   (4.5:1) except `black`, which is deliberately the dimmest thing on the panel
   at 3.25:1 — ANSI black's job is to recede, and it still beats the VS Code
   default's 1.06:1, where it was invisible. */
export const SITE_ANSI_PALETTE = {
  black: '#65625b', //          3.25:1  foreground mixed 60% toward the panel
  red: '#ff5d3b', //            6.48:1  --color-ember
  green: '#4fe173', //         11.64:1  --color-acid
  yellow: '#fbbf24', //        11.85:1  --status-warn
  blue: '#7bb0ff', //           8.95:1  --color-sky
  magenta: '#ff6fb5', //        7.72:1  --color-pink
  cyan: '#51e1d5', //          12.33:1  acid's saturation and lightness at hue 175
  white: '#ece6d8', //         15.90:1  --nub-code-foreground
  brightBlack: '#9f988c', //    6.92:1  --nub-code-muted, matching dimmed console output
  brightRed: '#ff9680', //      9.35:1
  brightGreen: '#8deca4', //   13.82:1
  brightYellow: '#fcd571', //  14.04:1
  brightBlue: '#a9ccff', //    12.03:1
  brightMagenta: '#c9a3ff', //  9.58:1  --color-orchid, per rule 3
  brightCyan: '#99ffe4', //    16.75:1  the site's mint, per rule 3
  brightWhite: '#ffffff', //   19.79:1
} as const;
