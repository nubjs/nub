// Packs npm/module-graph, installs it in a throwaway project and runs the tests here on
// each Node given, or on the one running this:
//
//   node tests/module-graph/run.mjs [<path to a node binary> ...]
//
// Needs a built addon at runtime/addons/nub-native.node.
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { requireDisposableHost, sandboxUserEnv } from '../lib/host-guard.mjs';

requireDisposableHost('installs the package with its dependencies from the registry');

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, '..', '..');
const root = mkdtempSync(join(realpathSync(tmpdir()), 'nub-module-graph-'));
const env = sandboxUserEnv(root);
const project = join(root, 'project');

function run(command, args, cwd) {
  // npm is a .cmd on Windows, which only a shell starts.
  execFileSync(command, args, { cwd, env, stdio: ['ignore', 'ignore', 'inherit'], shell: process.platform === 'win32' });
}

function pack(dir) {
  const { name, version } = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
  return join(dir, `${name.replace('@', '').replace('/', '-')}-${version}.tgz`);
}

const addon = join(repo, 'runtime', 'addons', 'nub-native.node');
if (!existsSync(addon)) throw new Error(`${addon} is missing: build the addon first`);
run('node', [join(repo, 'scripts', 'build-runner-npm.mjs'), '--addon', addon, '--pack'], repo);
run('node', [join(repo, 'scripts', 'build-module-graph-npm.mjs'), '--pack'], repo);
const { platformKey } = createRequire(import.meta.url)('../../runtime/loader-platform.cjs');

cpSync(here, project, { recursive: true });
writeFileSync(join(project, 'package.json'), '{}');
const packages = [pack(join(repo, 'npm', 'module-graph')), pack(join(repo, 'npm', `runner-${platformKey()}`))];
const [major] = process.versions.node.split('.').map(Number);
if (major >= 24) packages.push('typescript@7.0.2', '@types/node@26.2.0');
run('npm', ['install', '--no-audit', '--no-fund', ...packages], project);

const tests = readdirSync(project).filter((name) => name.endsWith('.test.mjs'));
const nodes = process.argv.length > 2 ? process.argv.slice(2) : [process.execPath];
/** Run the tests on one Node, and return whether they passed. */
async function testOn(node) {
  const version = execFileSync(node, ['--version'], { encoding: 'utf8' }).trim();
  // A test that hangs would otherwise hold the whole run.
  const child = spawn(node, ['--test', ...tests], { cwd: project, env, timeout: 300_000 });
  let output = '';
  child.stdout.on('data', (chunk) => (output += chunk));
  child.stderr.on('data', (chunk) => (output += chunk));
  const [status] = await once(child, 'close');
  console.log(`== Node ${version}: ${status === 0 ? 'passed' : `FAILED (${status})`}\n${output}`);
  return status === 0;
}

if (major >= 24) {
  const options = '--noEmit --strict --target esnext --module nodenext --types node'.split(' ');
  execFileSync('node', [join(project, 'node_modules', 'typescript', 'lib', 'tsc.js'), ...options, 'types.mts'], { cwd: project, env, stdio: 'inherit' });
  console.log('== index.d.ts: passed');
}

// Two at a time: more would starve the tests that wait on a clock.
let isPassing = true;
const queue = nodes.values();
await Promise.all([1, 2].map(async () => {
  for (const node of queue) if (!(await testOn(node))) isPassing = false;
}));
rmSync(root, { recursive: true, force: true, maxRetries: 5 });
process.exit(isPassing ? 0 : 1);
