// The site's pages and their tree, from its `docs` collection (`collections/server`, ./vite.ts): what
// Fumadocs 16.15.1's `loader()` gave darjeeling (packages/core/src/source/loader.ts and
// page-tree/builder.ts, MIT; see THIRD_PARTY_LICENSES), for the pages of `content/docs` with no
// meta files, which are all a darjeeling site has. Run at build time only, like ./page.server.ts.
import { showUnpublished } from "./mdx/page-files.js";
const basename = (file) => file.slice(file.lastIndexOf('/') + 1, file.lastIndexOf('.') > file.lastIndexOf('/') ? file.lastIndexOf('.') : undefined);
/** A page's slugs, from its file: the folders, then its name but for an `index`, each encoded for a URL. */
function slugsOf(file) {
    const slugs = file.split('/').slice(0, -1).filter((segment) => segment.length > 0 && !/^\(.+\)$/.test(segment));
    const name = basename(file);
    if (name !== 'index')
        slugs.push(name);
    return slugs.map((segment) => encodeURI(segment));
}
/** A name from a file name: its first letter in capitals, and a space for each hyphen. */
const nameOf = (file) => [...file].map((c, i) => (i === 0 ? c.toLocaleUpperCase() : c === '-' ? ' ' : c)).join('');
export function createSource(entries) {
    const bySlugs = new Map();
    const includeUnpublished = showUnpublished();
    for (const data of entries) {
        if (!includeUnpublished && data.unpublished)
            continue;
        const path = data.info.path.split(/\/|\\/).filter(Boolean).join('/');
        const slugs = slugsOf(path);
        const key = slugs.join('/');
        if (bySlugs.has(key))
            throw new Error(`Duplicated slugs: ${key}`);
        bySlugs.set(key, { path, absolutePath: data.info.fullPath, url: `/${slugs.join('/')}`, slugs, data });
    }
    let tree;
    return {
        getPage(slugs = []) {
            return bySlugs.get(slugs.join('/')) ?? bySlugs.get(slugs.map(decodeURI).join('/'));
        },
        getPages() {
            return [...bySlugs.values()];
        },
        getPageTree() {
            if (tree)
                return tree;
            const items = [...bySlugs.values()].map((page) => ({
                $id: page.path,
                type: 'page',
                name: page.data.title ?? nameOf(basename(page.path)),
                description: page.data.description,
                icon: page.data.icon,
                url: page.url,
                $ref: page.path,
            }));
            const isIndex = (item) => item.$ref === 'index.mdx' || item.$ref === 'index.md';
            items.sort((a, b) => (isIndex(a) ? -100 : isIndex(b) ? 100 : a.$ref.localeCompare(b.$ref)));
            return (tree = { type: 'root', $ref: { folder: '', meta: undefined }, $id: 'root', name: 'Docs', description: undefined, children: items });
        },
    };
}
