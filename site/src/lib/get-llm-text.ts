import type { InferPageType } from 'fumadocs-core/source';
import { blog } from '@/lib/source';

type BlogPage = InferPageType<typeof blog>;

export async function getLLMText(page: BlogPage): Promise<string> {
  const processed = await page.data.getText('processed');
  const description = page.data.description
    ? `\n> ${page.data.description}\n`
    : '\n';

  return `# ${page.data.title} (${page.url})
${description}
${processed}`;
}
