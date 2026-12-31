import {
  createSearchAPI,
  type AdvancedIndex,
  type SearchAPI,
} from 'fumadocs-core/search/server';
import { DOCS_ORIGIN } from '@/lib/docs-origin';

type DocsSearchIndex = {
  pages: {
    url: string;
    title: string;
    description?: string;
    sections: { id?: string; title?: string; text?: string[]; code?: string[] }[];
  }[];
};

/* The docs and guides are a separate deployment (`docs/`), so their entries come
   from the index it publishes for its own search box. */
async function docsIndexes(): Promise<AdvancedIndex[]> {
  const res = await fetch(`${DOCS_ORIGIN}/docs/search.json`);
  if (!res.ok) throw new Error(`The docs search index answered ${res.status}`);
  const { pages } = (await res.json()) as DocsSearchIndex;

  return pages.map(({ url, title, description, sections }) => ({
    id: url,
    url,
    title,
    description,
    structuredData: {
      headings: sections.flatMap(({ id, title }) => (id && title ? [{ id, content: title }] : [])),
      contents: sections.flatMap(({ id, text = [], code = [] }) =>
        [...text, ...code].map((content) => ({ heading: id, content })),
      ),
    },
  }));
}

/* Built on the first request, because `createSearchAPI` loads its entries at once
   and an unreachable docs deployment would otherwise fail the build. A failed load
   is dropped, so the next request tries again. */
let search: Promise<SearchAPI> | undefined;

async function load(): Promise<SearchAPI> {
  return createSearchAPI('advanced', { indexes: await docsIndexes() });
}

export async function GET(request: Request): Promise<Response> {
  search ??= load().catch((error) => {
    search = undefined;
    throw error;
  });
  return (await search).GET(request);
}
