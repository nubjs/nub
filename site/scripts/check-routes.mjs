#!/usr/bin/env node
// Checks that the build still answers every address in routes.lock (darjeeling-check-routes).
//
// The lockfile lists the published site. A Vercel preview also builds pages marked
// `unpublished: true` (SITE_SHOW_UNPUBLISHED=1), whose addresses the lockfile must not hold yet, so
// there the check runs on a copy of it that may take the new ones.
import { spawnSync } from 'node:child_process';
import { copyFileSync } from 'node:fs';

const preview = process.env.SITE_SHOW_UNPUBLISHED === '1';
if (preview) copyFileSync('routes.lock', 'build/routes.lock');
const { status } = spawnSync(
  'node',
  ['node_modules/darjeeling/dist/check-routes.mjs', 'build/client', '--lock', preview ? 'build/routes.lock' : 'routes.lock', '--vercel', 'vercel.json'],
  { stdio: 'inherit', env: { ...process.env, ...(preview ? { CI: '' } : {}) } },
);
process.exit(status ?? 1);
