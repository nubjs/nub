// One MDX or Markdown file of a collection, compiled to a module: its frontmatter, checked against
// the collection's schema and exported as `frontmatter`, and its content through the collection's
// MDX options (`docsMdxOptions` by default), as Fumadocs MDX 15.3.1 compiled it for darjeeling
// (packages/mdx/src/loaders/mdx, MIT; see THIRD_PARTY_LICENSES). Run by ../vite.ts at build time
// and under the dev server, never in the app.
import { createProcessor } from '@mdx-js/mdx';
import { VFile } from 'vfile';
import { visit } from 'unist-util-visit';
import { CORE_SCHEMA, load } from 'js-yaml';
import { flattenNode, mdxValueExport } from "./remark-heading.js";
const FRONTMATTER = /^---\r?\n(.+?)\r?\n---\r?\n?/s;
/** A file's YAML frontmatter and the content after it. */
export function frontmatter(input) {
    const match = FRONTMATTER.exec(input);
    if (!match)
        return { matter: '', data: {}, content: input };
    return { matter: match[0], data: load(match[1], { schema: CORE_SCHEMA }) ?? {}, content: input.slice(match[0].length) };
}
async function validate(schema, data, file) {
    const result = await schema['~standard'].validate(data);
    if (result.issues) {
        throw new Error(`invalid frontmatter in ${file}:\n${result.issues.map((issue) => `  ${issue.path?.map((p) => (typeof p === 'object' && p && 'key' in p ? p.key : p)).join('.') ?? '*'}: ${issue.message}`).join('\n')}`);
    }
    return result.value;
}
/** The page's first h1 as its title when the frontmatter has none, and the frontmatter as an export. */
function remarkFrontmatterExport() {
    return (tree, file) => {
        const data = (file.data.frontmatter ??= {});
        if (!data.title) {
            visit(tree, 'heading', (node) => {
                if (node.depth !== 1)
                    return;
                data.title = flattenNode(node);
                return false;
            });
        }
        tree.children.unshift(mdxValueExport('frontmatter', data));
    };
}
/** Compiles a collection's files, with one processor per collection and format, made on first use. */
export function createCompiler({ root, development }) {
    const processors = new Map();
    const options = new Map();
    function processor(collection, format) {
        const key = `${collection.name}:${format}`;
        let made = processors.get(key);
        if (!made) {
            let mdxOptions = options.get(collection.name);
            if (!mdxOptions)
                options.set(collection.name, (mdxOptions = Promise.resolve(collection.mdx('bundler'))));
            made = mdxOptions.then((mdx) => createProcessor({
                outputFormat: 'program',
                development,
                ...mdx,
                remarkPlugins: [...(mdx.remarkPlugins ?? []), remarkFrontmatterExport],
                format,
            }));
            processors.set(key, made);
        }
        return made;
    }
    /** `addDependency` is a remark plugin's way to have the page compile again when another file changes (`file.data._compiler`). */
    return async function compile(source, filePath, collection, addDependency) {
        const matter = frontmatter(source);
        const data = collection.schema ? await validate(collection.schema, matter.data, filePath) : matter.data;
        const file = new VFile({
            // The frontmatter's lines kept as blank ones, so a position in the content is its line in the file.
            value: '\n'.repeat(matter.matter.split('\n').length - 1) + matter.content,
            path: filePath,
            cwd: root,
            data: { frontmatter: data, _compiler: { addDependency } },
        });
        const out = await (await processor(collection, filePath.endsWith('.mdx') ? 'mdx' : 'md')).process(file);
        return { code: String(out.value), map: out.map };
    };
}
