import { loader } from 'fumadocs-core/source';
import type { StaticSource } from 'fumadocs-core/source';
import { toFumadocsSource } from 'fumadocs-mdx/runtime/server';
import { blog as blogPosts } from '@/.source/server';

const showUnpublished =
  process.env.NODE_ENV !== 'production' || process.env.SITE_SHOW_UNPUBLISHED === '1';

function published<S extends StaticSource>(source: S): S {
  if (showUnpublished) return source;
  const files = source.files.filter(
    (file) => file.type !== 'page' || !(file.data as { unpublished?: boolean }).unpublished,
  );
  return { ...source, files };
}

export const blog = loader({
  baseUrl: '/blog',
  source: published(toFumadocsSource(blogPosts, [])),
});
