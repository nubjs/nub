import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { after } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { setFlagsFromString } from 'node:v8';
import { runInNewContext } from 'node:vm';

import { ModuleGraph } from 'node-module-graph';

export { ModuleGraph };

// The test runner of some Node versions doesn't pass `--expose-gc` on.
setFlagsFromString('--expose-gc');
export const gc = runInNewContext('gc');

const here = dirname(fileURLToPath(import.meta.url));
export const nodeVersion = process.versions.node.split('.').map(Number);
/** Whether this Node is at least `major.minor`. */
export const since = (major, minor = 0) =>
  nodeVersion[0] > major || (nodeVersion[0] === major && nodeVersion[1] >= minor);

/** Write `files` to a directory of their own, and return its URL. */
export function project(files) {
  const dir = mkdtempSync(join(here, 'fixture-'));
  for (const [name, content] of Object.entries(files)) {
    mkdirSync(dirname(join(dir, name)), { recursive: true });
    writeFileSync(join(dir, name), content);
  }
  return pathToFileURL(`${dir}/`).href;
}

const graphs = [];
after(() => {
  for (const graph of graphs) graph.dispose();
});

/** A graph that is disposed when the test file is done. */
export function newGraph(options) {
  const graph = new ModuleGraph(options);
  graphs.push(graph);
  return graph;
}

/** What a module graph made of `files` exports, from `main.mjs` unless `entry` is given. */
export async function load(files, { entry = 'main.mjs', ...options } = {}) {
  return newGraph({ parentURL: project(files), ...options }).import(`./${entry}`);
}

/**
 * The namespace that `importIt` gives and what its modules passed to the global `log`,
 * up to when the promise `done` settles, if they export one.
 */
async function observe(importIt) {
  const log = [];
  globalThis.log = (...values) => log.push(...values);
  try {
    const namespace = await importIt();
    await (namespace.done ?? namespace.default?.done);
    return { log, names: Object.keys(namespace), namespace };
  } catch (error) {
    return { log, error };
  }
}

async function bothWays(files, entry) {
  const base = project(files);
  const native = await observe(() => import(new URL(entry, base).href));
  const graph = await observe(() => newGraph({ parentURL: base }).import(`./${entry}`));
  return { native, graph };
}

/**
 * Run `files` as Node does and in a graph, and check that both log the same and export the
 * same names. Returns what they logged.
 */
export async function same(files, entry = 'main.mjs') {
  const { native, graph } = await bothWays(files, entry);
  if (native.error !== undefined) assert.fail(`Node throws ${native.error?.stack ?? native.error}`);
  if (graph.error !== undefined) throw graph.error;
  assert.deepEqual(graph.log, native.log);
  assert.deepEqual(graph.names, native.names);
  return graph.log;
}

/** Check that `files` fail in both, with the same name and code, and return the errors. */
export async function sameError(files, entry = 'main.mjs') {
  const { native, graph } = await bothWays(files, entry);
  assert.ok(native.error !== undefined, 'Node runs it');
  assert.ok(graph.error !== undefined, 'the graph runs it');
  assert.deepEqual(graph.log, native.log);
  assert.equal(graph.error.name, native.error.name);
  assert.equal(graph.error.code, native.error.code);
  return { error: graph.error, nativeError: native.error };
}

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Wait until `condition` holds, for two seconds at most. */
export async function until(condition, what) {
  for (const deadline = Date.now() + 2000; !(await condition()); await sleep(10)) {
    if (Date.now() > deadline) assert.fail(`timed out waiting until ${typeof what === 'function' ? what() : what}`);
  }
}
