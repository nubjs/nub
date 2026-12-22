#!/usr/bin/env node
// Builds darjeeling and copies the built package into a site, as `<site>/darjeeling/`, which the site
// depends on as `"darjeeling": "file:./darjeeling"`, so its package manager installs darjeeling's own
// dependencies with it.
//
//   node src/sync.mjs <site-dir>          build (build.mjs), then copy what `npm pack` would publish
//                                         (package.json, README.md, LICENSE, dist/, …) and this script
//   node src/sync.mjs <site-dir> --check  only check the copy: exit 1 if a file in it was edited
//                                         there, and say whether darjeeling has changed since
//   node src/sync.mjs <site-dir> --force  copy over a copy that was edited in place
//
// The copy holds this script as `sync.mjs`, so a site checks its copy with `node darjeeling/sync.mjs .
// --check`, which needs nothing but the copy (a Vercel build has no darjeeling checkout), and compares
// it with the darjeeling checkout it came from when that is on the machine.
//
// The copy carries `.synced.json`: the commit of darjeeling it came from, a hash of the sources it was
// built from, and a hash of every file. A sync refuses to overwrite a copy whose files no longer match
// those hashes, because an edit made in a site's copy belongs in darjeeling, where every site gets it;
// --check is the gate a site runs for the same reason. The copy also carries a `.gitignore` that
// re-includes its own entries, since a site's repository usually ignores `dist/`, and a sync fails
// if git would still leave a file of the copy out.
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
// Run from a darjeeling checkout (src/sync.mjs) or from a site's copy (darjeeling/sync.mjs).
const kit = path.basename(here) === 'src' && existsSync(path.join(here, '..', 'build.mjs')) ? path.resolve(here, '..') : undefined;
const args = process.argv.slice(2);
const site = args.find((arg) => !arg.startsWith('--'));
const check = args.includes('--check');
const force = args.includes('--force');
if (!site) {
  console.error(`usage: node ${kit ? 'src/sync.mjs' : 'darjeeling/sync.mjs'} <site-dir> [--check | --force]`);
  process.exit(2);
}
const target = path.resolve(site, 'darjeeling');
const MANIFEST = '.synced.json';
if (!check && !kit) {
  console.error(`darjeeling: ${here} is a site's copy, which only checks itself (--check); sync from a darjeeling checkout: node <darjeeling>/src/sync.mjs ${site}`);
  process.exit(2);
}
// Darjeeling's pages and routes import the site's config as `@/docs.config`, and every site type-checks
// its pages, so a copy in a site without one fails the site's build.
if (!check && !existsSync(path.resolve(site, 'docs.config.ts'))) {
  console.error(`darjeeling: ${path.resolve(site)} has no docs.config.ts, which Darjeeling's pages and routes import; add it first (HANDBOOK.md, "A site's config and routes")`);
  process.exit(1);
}

/** Every file under `root`, relative to it, but `node_modules/` (a package manager's, should one install in the copy) and `.synced.json`. */
function walk(root, dir = '') {
  const out = [];
  for (const name of readdirSync(path.join(root, dir)).sort()) {
    const rel = path.join(dir, name);
    if (name === 'node_modules' || rel === MANIFEST) continue;
    if (statSync(path.join(root, rel)).isDirectory()) out.push(...walk(root, rel));
    else out.push(rel);
  }
  return out;
}

const hash = (file) => createHash('sha256').update(readFileSync(file)).digest('hex');
const hashes = (root, files) => Object.fromEntries(files.map((file) => [file, hash(path.join(root, file))]));

/** What a build of darjeeling reads: a hash of them tells whether a checkout has changed since a copy was made of it. */
const INPUTS = ['package.json', 'README.md', 'LICENSE', 'THIRD_PARTY_LICENSES', 'build.mjs', 'tsconfig.json', 'tsconfig.build.json', 'ambient', 'src'];
function sourceHash(root) {
  const sum = createHash('sha256');
  for (const input of INPUTS) {
    if (!existsSync(path.join(root, input))) continue;
    for (const file of statSync(path.join(root, input)).isDirectory() ? walk(root, input) : [input]) sum.update(`${file}\0${hash(path.join(root, file))}\0`);
  }
  return sum.digest('hex');
}

function commit() {
  try {
    const head = execFileSync('git', ['-C', kit, 'rev-parse', '--short', 'HEAD'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
    const dirty = execFileSync('git', ['-C', kit, 'status', '--porcelain', '--', ...INPUTS], { encoding: 'utf8' }).trim();
    return dirty ? `${head}+uncommitted` : head;
  } catch {
    return 'unknown';
  }
}

/** The files of the copy that differ from the hashes it was synced with. */
function edited() {
  const manifestFile = path.join(target, MANIFEST);
  if (!existsSync(manifestFile)) return existsSync(target) ? ['(no .synced.json: not a synced copy)'] : [];
  const { files: recorded } = JSON.parse(readFileSync(manifestFile, 'utf8'));
  const now = hashes(target, walk(target));
  const names = new Set([...Object.keys(recorded), ...Object.keys(now)]);
  // A site may keep the README out of its repository (Reylo's clone excludes it), so a copy without
  // one was left out, not edited.
  return [...names].filter((name) => recorded[name] !== now[name] && !(name === 'README.md' && !(name in now))).sort();
}

const changed = edited();
if (check) {
  if (!existsSync(path.join(target, MANIFEST))) {
    console.error(`darjeeling: ${target} is not a synced copy (no ${MANIFEST}); sync it from a darjeeling checkout`);
    process.exit(1);
  }
  if (changed.length) {
    console.error(`darjeeling: ${target} was edited in place; make the change in darjeeling and sync:\n  ${changed.join('\n  ')}`);
    process.exit(1);
  }
  const { from: origin, commit: from, source: built } = JSON.parse(readFileSync(path.join(target, MANIFEST), 'utf8'));
  // The checkout the copy came from, when it is on this machine.
  const source = [origin, kit].find((dir) => dir && existsSync(path.join(dir, 'build.mjs')));
  const behind = source && built !== sourceHash(source);
  console.log(`darjeeling: ${target} matches darjeeling ${from}${behind ? `; ${source} has changed since, so a sync would update it` : ''}`);
  process.exit(0);
}
if (changed.length && !force) {
  console.error(`darjeeling: ${target} was edited in place, so it is not overwritten (--force overwrites it):\n  ${changed.join('\n  ')}`);
  process.exit(1);
}

try {
  execFileSync(process.execPath, ['build.mjs'], { cwd: kit, stdio: 'inherit' });
} catch {
  console.error(`darjeeling: the build (build.mjs) failed in ${kit}, so ${target} is left as it was`);
  process.exit(1);
}
// What `npm pack` would publish, from npm itself: package.json, the README and LICENSE, and the
// `files` (dist/, THIRD_PARTY_LICENSES). --ignore-scripts, since prepack would build again.
let packed;
try {
  packed = JSON.parse(execFileSync('npm', ['pack', '--dry-run', '--json', '--ignore-scripts'], { cwd: kit, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }))[0].files.map((file) => file.path);
} catch (error) {
  console.error(`darjeeling: \`npm pack --dry-run\` failed in ${kit}, so the files to copy are unknown:\n${error.stderr ?? error.message}`);
  process.exit(1);
}
rmSync(target, { recursive: true, force: true });
for (const file of packed) {
  mkdirSync(path.dirname(path.join(target, file)), { recursive: true });
  writeFileSync(path.join(target, file), readFileSync(path.join(kit, file)));
}
writeFileSync(path.join(target, 'sync.mjs'), readFileSync(fileURLToPath(import.meta.url)));
const entries = [...new Set([...packed, 'sync.mjs'].map((file) => file.split('/')[0]))].sort();
writeFileSync(
  path.join(target, '.gitignore'),
  `# Darjeeling's synced copy (sync.mjs): every file of it is committed, even where the site ignores a\n# name such as dist/.\n${entries.map((entry) => `!/${entry}${statSync(path.join(target, entry)).isDirectory() ? '/' : ''}`).join('\n')}\n`,
);
const files = walk(target);
const from = commit();
writeFileSync(path.join(target, MANIFEST), JSON.stringify({ from: kit, commit: from, source: sourceHash(kit), files: hashes(target, files) }, null, 2) + '\n');

// A file of the copy that git ignores would be missing from a fresh clone of the site, so its build
// (Vercel's) would fail or differ.
let ignored = '';
try {
  ignored = execFileSync('git', ['-C', target, 'check-ignore', '--stdin'], { input: [...files, MANIFEST].join('\n'), encoding: 'utf8', stdio: ['pipe', 'pipe', 'ignore'] }).trim();
} catch (error) {
  // 1: nothing is ignored; 128: the site is not in a git repository.
  if (![1, 128].includes(error.status)) throw error;
}
if (ignored) {
  console.error(`darjeeling: git ignores these files of ${target}, so a clone of the site would lack them; un-ignore them in the site's .gitignore:\n  ${ignored.split('\n').join('\n  ')}`);
  process.exit(1);
}
console.log(`darjeeling: copied ${files.length} files of darjeeling ${from} to ${target}; run the site's install (nub install) so its node_modules takes them`);
