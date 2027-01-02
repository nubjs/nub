// `blog-prose`, a post's typography: Darjeeling's `prose` before its docs styles (a rule under each h2,
// the reading measure, the accent underline), which are written for `.prose`. app/marketing.css adds the
// blog's own.
import plugin from 'tailwindcss/plugin';
import { proseCss } from '../darjeeling/dist/typography.js';

export default plugin(({ addComponents }) => {
  const rules = Object.entries(proseCss()).map(([selector, value]) => [selector.replaceAll('.prose ', '.blog-prose '), value]);
  addComponents({ '.blog-prose': Object.fromEntries(rules) });
});
