import { guides } from 'collections/server';
import { createSource, source } from 'darjeeling/page.server';

export type DocsEntry = { url: string; markdown: string; title: string; description?: string };

function list(section: 'docs' | 'guides', pages: { slugs: string[]; data: { title: string; description?: string } }[]): DocsEntry[] {
  return pages
    .map(({ slugs, data }) => {
      const slug = slugs.join('/');
      return {
        url: slug ? `/${section}/${slug}` : `/${section}`,
        markdown: `/${section}/${slug || 'index'}.md`,
        title: data.title,
        description: data.description,
      };
    })
    .sort((a, b) => a.url.localeCompare(b.url));
}

/** The published docs and guides, by address, for the sitemap and llms.txt. */
export const docsList = list('docs', source.getPages());
export const guidesList = list('guides', createSource(guides).getPages());
