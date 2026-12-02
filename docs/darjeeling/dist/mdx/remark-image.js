// Markdown images, as Fumadocs 16.15.1's `remarkImage` handles them (packages/core/src/mdx-plugins/
// remark-image.ts, MIT; see THIRD_PARTY_LICENSES): an image beside the page is imported, so the
// bundler copies it and names it by its hash; one under `public/` or on the web gets its width and
// height, so it takes its space before it loads.
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { visit } from 'unist-util-visit';
function parseSrc(src, publicDir, dir) {
    if (src.startsWith('file:///'))
        return { type: 'file', file: fileURLToPath(src) };
    if (/^https?:\/\//.test(src))
        return { type: 'url', url: new URL(src) };
    if (src.startsWith('/'))
        return { type: 'file', file: path.join(publicDir, src) };
    if (!dir) {
        console.warn(`[Remark Image] found relative path ${src} but missing 'dirname' in VFile, this image will be skipped for now.`);
        return;
    }
    return { type: 'file', file: path.join(dir, src) };
}
function importPath(file, dir) {
    const relative = path.relative(dir, file).replaceAll(path.sep, '/');
    return relative.startsWith('../') ? relative : `./${relative}`;
}
/** `useImport`: an image file is imported as a module (the bundler's case), not measured. */
export function remarkImage({ useImport = true, publicDir = path.join(process.cwd(), 'public') } = {}) {
    return async (tree, file) => {
        const imports = [];
        const tasks = [];
        async function update(src, node) {
            if (src.type === 'file' && useImport) {
                const name = `__img${imports.length}`;
                if (!file.dirname)
                    throw new Error('When `useImport` is enabled, you must specify `dirname` in the VFile passed to compiler.');
                imports.push({ name, path: importPath(src.file, file.dirname) });
                const out = {
                    children: [],
                    type: 'mdxJsxFlowElement',
                    name: 'img',
                    attributes: [
                        { type: 'mdxJsxAttribute', name: 'alt', value: node.alt ?? 'image' },
                        {
                            type: 'mdxJsxAttribute',
                            name: 'src',
                            value: {
                                type: 'mdxJsxAttributeValueExpression',
                                value: name,
                                data: { estree: { body: [{ type: 'ExpressionStatement', expression: { type: 'Identifier', name } }], type: 'Program', sourceType: 'script' } },
                            },
                        },
                    ],
                };
                if (node.title)
                    out.attributes.push({ type: 'mdxJsxAttribute', name: 'title', value: node.title });
                return out;
            }
            const { probe } = await import('@fumari/image-size');
            const size = await (src.type === 'file' ? probe(src.file) : probe(src.url, {})).catch((e) => {
                throw new Error(`[Remark Image] Failed obtain image size for ${node.url} (public directory configured as ${publicDir})`, { cause: e });
            });
            if (!size)
                return;
            node.data ??= {};
            node.data.hProperties ??= {};
            node.data.hProperties.src = src.type === 'url' ? src.url.href : node.url;
            node.data.hProperties.width = size.width.toString();
            node.data.hProperties.height = size.height.toString();
        }
        visit(tree, 'image', (node, index, parent) => {
            if (typeof index !== 'number' || !parent)
                return;
            const src = parseSrc(decodeURI(node.url), publicDir, file.dirname);
            if (!src)
                return;
            tasks.push(update(src, node)
                .catch((e) => {
                if (node.url.endsWith('.svg'))
                    return;
                throw e;
            })
                .then((out) => {
                if (out)
                    parent.children[index] = out;
            }));
        });
        await Promise.all(tasks);
        if (imports.length === 0)
            return;
        tree.children.unshift(...imports.map(({ name, path }) => ({
            type: 'mdxjsEsm',
            data: { estree: { body: [{ type: 'ImportDeclaration', source: { type: 'Literal', value: path }, specifiers: [{ type: 'ImportDefaultSpecifier', local: { type: 'Identifier', name } }] }] } },
        })));
    };
}
