import { docsMdxOptions } from 'darjeeling/mdx';
import type { Environment } from 'darjeeling/vite';
import { remarkGithubAlerts } from './remark-github-alerts.ts';
import { remarkNodeVersion } from './remark-node-version.ts';
import { transformerDiff } from './shiki-diff.ts';
import { envSpecLang } from './shiki-env-spec.ts';
import { codeTheme } from './shiki-theme.ts';

export async function mdxOptions(environment: Environment) {
  return docsMdxOptions(environment, {
    twoslash: false,
    remarkPlugins: [remarkNodeVersion, remarkGithubAlerts],
    themes: { light: codeTheme, dark: codeTheme },
    langs: [envSpecLang as never],
    transformers: [transformerDiff()],
  });
}
