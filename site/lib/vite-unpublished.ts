import { globSync } from 'node:fs';
import path from 'node:path';
import { isUnpublishedFile, showUnpublished } from 'darjeeling/mdx';
import type { Plugin } from 'vite';

/**
 * Leaves pages marked `unpublished: true` out of `collections/server` and `collections/browser`.
 *
 * Darjeeling builds no address for such a page, but globs its file all the same, so the page's text
 * would go out as a script in `_assets/` that nothing links to.
 */
export function omitUnpublished(dirs: string[]): Plugin {
  return {
    name: 'nub:omit-unpublished',
    enforce: 'pre',
    transform(code, id) {
      if (showUnpublished() || (id !== '\0collections/browser' && id !== '\0collections/server')) return null;
      let out = code;
      for (const dir of dirs) {
        const hidden = globSync(`${dir}/**/*.{mdx,md}`, { cwd: this.environment.config.root }).filter((file) => isUnpublishedFile(path.join(this.environment.config.root, file)));
        if (hidden.length === 0) continue;
        const pattern = `/${dir}/**/*.{mdx,md}`;
        const all = JSON.stringify(pattern);
        if (!out.includes(all)) throw new Error(`${id} no longer globs ${pattern}: unpublished pages would be published`);
        out = out.replaceAll(all, JSON.stringify([pattern, ...hidden.map((file) => `!/${file}`)]));
      }
      return out === code ? null : { code: out, map: null };
    },
  };
}
