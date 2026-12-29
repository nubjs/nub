import assert from 'node:assert/strict';
import { rmSync, utimesSync, writeFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import { load, ModuleGraph, newGraph, project, sleep } from './harness.mjs';

const { Script } = vm;
let compiled = 0;
vm.Script = class extends Script {
  constructor(...args) {
    super(...args);
    compiled++;
  }
};

const app = {
  'main.mjs': `
    import { count } from './lib.mjs'; import cjs from './lib.cjs'; import * as lib from './lib.mjs';
    export const next = () => [count(), cjs.count(), lib.n];`,
  'lib.mjs': 'export let n = 0; export const count = () => ++n;',
  'lib.cjs': 'let n = 0; exports.count = () => ++n;',
};

test('each graph has its own state, and the second one compiles nothing', async () => {
  const parentURL = project(app);
  const one = await newGraph({ parentURL }).import('./main.mjs');
  const before = compiled;
  assert.ok(before > 0);
  const two = await newGraph({ parentURL }).import('./main.mjs');
  assert.equal(compiled, before);
  one.next();
  assert.deepEqual(one.next(), [2, 2, 2]);
  assert.deepEqual(two.next(), [1, 1, 1]);
});

test('globals', async () => {
  const parentURL = project({
    'main.mjs': `import cjs from './lib.cjs'; export const seen = [tenant, process.env.TENANT, cjs, typeof other, globalThis.tenant];
      export { late } from './late.mjs';`,
    'lib.cjs': 'module.exports = [tenant, process.env.TENANT];',
    'late.mjs': `const process = 'its own'; export const late = process;`,
  });
  const graphFor = (tenant) => newGraph({
    parentURL,
    globals: { tenant, process: Object.create(process, { env: { value: { TENANT: tenant } } }) },
  });
  const one = await graphFor('one').import('./main.mjs');
  const two = await graphFor('two').import('./main.mjs');
  assert.deepEqual(one.seen, ['one', 'one', ['one', 'one'], 'undefined', undefined]);
  assert.deepEqual(two.seen, ['two', 'two', ['two', 'two'], 'undefined', undefined]);
  assert.equal(two.late, 'its own');
});

test('a graph made after a file changed runs the change', async () => {
  const parentURL = project({ 'main.mjs': `export { value, added } from './dep.mjs';`, 'dep.mjs': 'export const value = 1, added = 0;' });
  const before = newGraph({ parentURL });
  assert.equal((await before.import('./main.mjs')).value, 1);
  const dep = new URL('dep.mjs', parentURL);
  writeFileSync(dep, 'export { value } from "./other.mjs"; export const added = 1;');
  utimesSync(dep, new Date(), new Date(Date.now() + 5000));
  writeFileSync(new URL('other.mjs', parentURL), 'export const value = 2;');
  const { value, added } = await newGraph({ parentURL }).import('./main.mjs');
  assert.deepEqual([value, added], [2, 1]);
  assert.equal((await before.import('./main.mjs')).value, 1);
});

test('a file that comes and goes', async () => {
  const parentURL = project({ 'main.mjs': `import './dep.mjs';`, 'dep.mjs': '' });
  await newGraph({ parentURL }).import('./main.mjs');
  rmSync(new URL('dep.mjs', parentURL));
  await assert.rejects(newGraph({ parentURL }).import('./main.mjs'), { code: 'ERR_MODULE_NOT_FOUND' });
  writeFileSync(new URL('dep.mjs', parentURL), '');
  await newGraph({ parentURL }).import('./main.mjs');
});

test('a disposed graph is collected', { skip: typeof gc !== 'function' }, async () => {
  const parentURL = project({ 'main.mjs': `export const big = new Array(1000).fill({}); setInterval(() => big, 1000); export const f = () => big;` });
  const refs = [];
  for (let i = 0; i < 20; i++) {
    const graph = new ModuleGraph({ parentURL });
    refs.push(new WeakRef(graph), new WeakRef(await graph.import('./main.mjs')));
    graph.dispose();
  }
  for (let i = 0; i < 10; i++) {
    await sleep(5);
    gc();
  }
  const alive = refs.filter((ref) => ref.deref() !== undefined).length;
  assert.ok(alive <= 2, `${alive} of ${refs.length} still alive`);
});

test('the working directory is the default parent', async () => {
  const cwd = process.cwd();
  process.chdir(fileURLToPath(project({ 'x.mjs': 'export default 1;' })));
  try {
    assert.equal((await newGraph().import('./x.mjs')).default, 1);
  } finally {
    process.chdir(cwd);
  }
});

test('bad options', () => {
  assert.throws(() => new ModuleGraph({ globals: 1 }), { code: 'ERR_INVALID_ARG_TYPE' });
  assert.throws(() => new ModuleGraph({ globals: { 'a b': 1 } }), { code: 'ERR_INVALID_ARG_TYPE' });
  assert.throws(() => new ModuleGraph({ onError: 1 }), { code: 'ERR_INVALID_ARG_TYPE' });
});

test('a syntax error names the file', async () => {
  await assert.rejects(load({ 'main.mjs': 'const a = ;' }), (error) => {
    assert.equal(error.name, 'SyntaxError');
    assert.match(error.stack, /main\.mjs/);
    return true;
  });
});
