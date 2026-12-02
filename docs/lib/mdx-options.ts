import { docsMdxOptions } from 'darjeeling/mdx';
import type { Environment } from 'darjeeling/vite';
import { remarkGithubAlerts } from './remark-github-alerts.ts';
import { remarkNodeVersion } from './remark-node-version.ts';
import { ANSI_COLOR_REPLACEMENTS, transformerAnsi } from './shiki-ansi.ts';
import { transformerConsole } from './shiki-console.ts';
import { transformerDiff } from './shiki-diff.ts';
import { envSpecLang } from './shiki-env-spec.ts';

export async function mdxOptions(environment: Environment) {
  return docsMdxOptions(environment, {
    twoslash: false,
    remarkPlugins: [remarkNodeVersion, remarkGithubAlerts],
    themes: { light: 'vesper', dark: 'vesper' },
    langs: [envSpecLang as never],
    transformers: [transformerConsole(), transformerDiff(), transformerAnsi()],
    colorReplacements: ANSI_COLOR_REPLACEMENTS,
  });
}
