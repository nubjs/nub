import { blog } from 'collections/server';
import { createSource } from 'darjeeling/page.server';

/** The published posts, by file name, each with its address. */
export const posts = createSource(blog)
  .getPages()
  .map((page) => ({ ...page, url: `/blog${page.url}` }));

export type Post = (typeof posts)[number];

/** A release post's version as one number, so that two releases of one day stay in order. */
function versionRank(url: string): number {
  const m = /nub-(\d+)-(\d+)-(\d+)/.exec(url);
  return m ? Number(m[1]) * 1_000_000 + Number(m[2]) * 1_000 + Number(m[3]) : 0;
}

/**
 * The posts, newest first. A `date` may be a UTC timestamp to order posts of one day; a plain date
 * is that day's midnight. Release posts of one day go by version, and the address settles the rest.
 */
export const newestFirst = [...posts].sort(
  (a, b) => Date.parse(b.data.date) - Date.parse(a.data.date) || versionRank(b.url) - versionRank(a.url) || b.url.localeCompare(a.url),
);
