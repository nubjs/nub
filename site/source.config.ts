import {
  defineConfig,
  defineCollections,
  frontmatterSchema,
} from 'fumadocs-mdx/config';
import { z } from 'zod';
import { rehypeCodeDefaultOptions } from 'fumadocs-core/mdx-plugins';
import { transformerConsole } from './src/lib/shiki-console';
import { transformerDiff } from './src/lib/shiki-diff';
import {
  transformerAnsi,
  ANSI_COLOR_REPLACEMENTS,
} from './src/lib/shiki-ansi';
import { envSpecLang } from './src/lib/shiki-env-spec';
import { remarkNodeVersion } from './src/lib/remark-node-version';
import { remarkGithubAlerts } from './src/lib/remark-github-alerts';

const unpublished = { unpublished: z.boolean().optional() };

export const blog = defineCollections({
  type: 'doc',
  dir: 'content/blog',
  schema: frontmatterSchema.extend({
    author: z.string(),
    date: z.string().date().or(z.date()),
    hnTitle: z.string().optional(),
    ...unpublished,
  }),
  postprocess: {
    includeProcessedMarkdown: true,
  },
});

export default defineConfig({
  mdxOptions: {
    remarkPlugins: (v) => [...v, remarkNodeVersion, remarkGithubAlerts],
    rehypeCodeOptions: {
      themes: { light: 'vesper', dark: 'vesper' },
      langs: [envSpecLang],
      transformers: [
        ...(rehypeCodeDefaultOptions.transformers ?? []),
        transformerConsole(),
        transformerDiff(),
        transformerAnsi(),
      ],
      colorReplacements: ANSI_COLOR_REPLACEMENTS,
      parseMetaString(meta, node, tree) {
        const full = /(^|\s)full(\s|$)/.test(meta);
        const rest = full ? meta.replace(/(^|\s)full(?=\s|$)/, ' ').trim() : meta;
        const data =
          rehypeCodeDefaultOptions.parseMetaString?.(rest, node, tree) ?? {};
        if (full) data['data-full'] = true;
        return data;
      },
    },
  },
});
