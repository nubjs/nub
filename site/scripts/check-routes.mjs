#!/usr/bin/env node
// Checks that the build still answers every address in routes.lock (darjeeling-check-routes), and that
// each page of the build is in it, so that a later build can't lose it.
//
// Two kinds of page may be missing from the lockfile without failing the build:
// - A new blog post. A release writes one straight to main, and a forgotten line must not hold back
//   the deploy, which carries the installers too. It is named here, to be added.
// - A page marked `unpublished: true`, which a preview builds (SITE_SHOW_UNPUBLISHED=1).
import { spawnSync } from 'node:child_process';
import { globSync, readFileSync, writeFileSync } from 'node:fs';
import { isUnpublishedFile } from 'darjeeling/mdx';

/** A page's address, and the one a post with a second title also has (app/routes/blog-post.tsx). */
const addresses = (file) => {
  const address = `/${file.replace(/^content\//, '').replace(/(\/index)?\.mdx$/, '')}`;
  return /^hnTitle:/m.test(readFileSync(file, 'utf8')) ? [address, address.replace('/blog/', '/blog/hn/')] : [address];
};
const lock = readFileSync('routes.lock', 'utf8').split('\n').filter(Boolean);
const missing = globSync('content/{blog,docs,guides}/**/*.mdx')
  .flatMap((file) => addresses(file).map((address) => ({ file, address })))
  .filter(({ address }) => !lock.includes(address));

const posts = missing.filter(({ file }) => file.startsWith('content/blog/') && !isUnpublishedFile(file)).map(({ address }) => address);
for (const post of posts) console.warn(`check-routes: add ${post} to routes.lock`);
const unpublished = process.env.SITE_SHOW_UNPUBLISHED === '1' ? missing.filter(({ file }) => isUnpublishedFile(file)).map(({ address }) => address) : [];

const file = 'build/routes.lock';
writeFileSync(file, [...new Set([...lock, ...posts, ...unpublished])].sort().join('\n') + '\n');
const { status } = spawnSync('darjeeling-check-routes', ['build/client', '--lock', file, '--vercel', 'vercel.json'], {
  stdio: 'inherit',
  // Under `CI` an address the lockfile lacks fails the check instead of being added to it.
  env: { ...process.env, CI: '1' },
});
process.exit(status ?? 1);
