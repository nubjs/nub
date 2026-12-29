// ES modules run as Node runs them. `same` runs each case both ways and compares.
import assert from 'node:assert/strict';
import test from 'node:test';

import { load, newGraph, project, same, sameError, since } from './harness.mjs';

test('every form of export', async () => {
  const log = await same({
    'main.mjs': `
      import * as forms from './forms.mjs';
      import { a, c, rest, q0, fn, gen, K, u, 'some name' as named } from './forms.mjs';
      log(Object.keys(forms), a, c(), rest, q0, fn(), [...gen()], new K().k, u, named, forms.default());`,
    'forms.mjs': `
      export const { a, b: [c = () => 'c'], ...rest } = { a: 1, b: [], d: 4 }, q0 = 1;
      export function fn() { return 'fn'; }
      export function* gen() { yield 1; yield 2; }
      export class K { k = 'k'; }
      export var u;
      const inner = 'inner';
      export { inner as 'some name' };
      export default () => 'default';`,
  });
  assert.equal(log[0].length, 10);
});

test('the name of a default export', async () => {
  const forms = [
    'function () {}', 'function* () {}', 'async () => {}', 'class {}', 'class { static x = 1 }', '(class {})',
    '(function () {})', 'function named() {}', 'class Named {}', '() => {}',
  ];
  const files = Object.fromEntries(forms.map((form, i) => [`${i}.mjs`, `export default ${form}`]));
  files['main.mjs'] = forms.map((_, i) => `import f${i} from './${i}.mjs'; log(f${i}.name);`).join('\n');
  const log = await same(files);
  assert.deepEqual(log.slice(0, 4), ['default', 'default', 'default', 'default']);
});

test('an importer sees every later write to an export', async () => {
  const log = await same({
    'main.mjs': `
      import * as ns from './state.mjs';
      import { x, y, fn, K, loop, write } from './state.mjs';
      export { x as again } from './state.mjs';
      const show = () => log([x, y, typeof fn, typeof K, loop, ns.x, ns.y]);
      show();
      for (const how of Object.keys(write)) { write[how](); show(); }`,
    'state.mjs': `
      export let x = 0, y = 0;
      export function fn() {}
      export class K {}
      export var loop;
      export const write = {
        assign() { x = 1; },
        compound() { x += 5; },
        logical() { y ||= 7; },
        update() { x++; --y; },
        chain() { x = y = 20; },
        array() { [x, y] = [y + 1, x + 2]; },
        object() { ({ a: x, y } = { a: 30, y: 31 }); },
        nested() { [{ x }, ...[y]] = [{ x: 40 }, 41]; },
        fnName() { fn = 1; },
        className() { K = 2; },
        forOf() { for (loop of [1, 2, 3]); },
        forIn() { for (loop in { key: 1 }); },
        arrow() { const set = (v) => x = v; set(50); },
        inDefault() { const f = (a = x = 60) => a; f(); },
        shadowed() { let x = 0; x = 99; },
        throwing() { try { [x, y] = [70, null.y]; } catch {} },
      };`,
  });
  assert.deepEqual(log.at(-1).slice(0, 2), [60, 41]);
});

test('re-exports', async () => {
  const log = await same({
    'main.mjs': `
      import * as all from './all.mjs';
      import { renamed, space, deep, both, own } from './all.mjs';
      log(Object.keys(all), renamed, space.b, deep, both, own, 'clash' in all, 'default' in all);`,
    'all.mjs': `
      export { a as renamed, default as deep } from './a.mjs';
      export * as space from './b.mjs';
      export * from './a.mjs';
      export * from './b.mjs';
      export const own = 'own';`,
    'a.mjs': `export const a = 1, own = 'a'; export { both } from './c.mjs'; export const clash = 'a'; export default 'default';`,
    'b.mjs': `export const b = 2; export { both } from './c.mjs'; export const clash = 'b'; export default 'no';`,
    'c.mjs': `export const both = 'both';`,
  });
  assert.equal(log.at(-2), false);
});

test('a namespace object', async () => {
  const log = await same({
    'main.mjs': `
      import * as ns from './lib.mjs';
      const again = await import('./lib.mjs');
      log(again === ns, Object.prototype.toString.call(ns), Object.keys(ns), 'c' in ns, 'nope' in ns, ns.nope, { ...ns, a: ns.a() });`,
    'lib.mjs': `export const c = 1; export let b = 2; export function a() { return 'a'; } export default 3;`,
  });
  assert.equal(log[0], true);
});

test('import cycles', async () => {
  await same({
    'main.mjs': `
      import { b, callsA } from './b.mjs';
      export function a() { return 'a' + typeof later; }
      export var later = 1;
      export const value = 'value';
      log('main', b, callsA(), a());`,
    'b.mjs': `
      import { a, later, value } from './main.mjs';
      import * as main from './main.mjs';
      log('b', a(), later, main.a === a);
      export const b = 'b';
      export const callsA = () => [a(), later, value, main.value];`,
  });
  await same({
    'main.mjs': `
      import * as self from './main.mjs';
      import { early as viaImport, late } from './main.mjs';
      export function early() { return 'early'; }
      log(viaImport(), self.early === early);
      const value = 'late';
      export { value as late };
      log(late, self.late);`,
  });
  await same({
    'main.mjs': `import { change } from './x.mjs'; import { readX } from './y.mjs'; log('main', readX()); change(); log(readX());`,
    'x.mjs': `import { y } from './y.mjs'; log('x', y); export let x = 'x1'; export const change = () => { x = 'x2'; };`,
    'y.mjs': `import { z } from './z.mjs'; import { x } from './x.mjs'; export const y = 'y'; log('y', z); export const readX = () => x;`,
    'z.mjs': `import { y } from './y.mjs'; export const z = 'z'; log('z'); await new Promise((r) => setTimeout(r, 5));`,
  });
});

test('modules run in order, with and without a top-level await', async () => {
  const pause = 'await new Promise((resolve) => setTimeout(resolve, 2));';
  const log = await same({
    'main.mjs': `
      import './one.mjs'; import './slow.mjs'; import './two.mjs'; import './waits.mjs'; import './three.cjs'; import './four.mjs';
      log('main');`,
    'one.mjs': `log('one');`,
    'slow.mjs': `log('slow starts'); ${pause} log('slow ends');`,
    'two.mjs': `import './one.mjs'; log('two');`,
    'waits.mjs': `import './slow.mjs'; log('waits');`,
    'three.cjs': `log('three');`,
    'four.mjs': `import fs from 'node:fs'; log('four starts', typeof fs.readFile); ${pause} log('four ends');`,
  });
  assert.equal(log[0], 'one');
  await same({
    'main.mjs': `import { a } from './a.mjs'; import { b } from './b.mjs'; log('main', a, b); export { a, b };`,
    'a.mjs': `import { b } from './b.mjs'; ${pause} export const a = 'a'; log('a', b);`,
    'b.mjs': `import * as a from './a.mjs'; ${pause} export const b = 'b'; log('b', typeof a);`,
  });
});

test('import()', async () => {
  const log = await same({
    'main.mjs': `
      const pending = import('./lazy.mjs').then((ns) => log('loaded', ns.default));
      log('after the call');
      await pending;
      const [one, two] = await Promise.all([import('./lazy.mjs'), import('./lazy.mjs')]);
      log(one === two);
      await import('./missing.mjs').catch((error) => log(error.code));
      await import('nope-not-a-package').catch((error) => log(error.code));
      const f = async (name) => (await import(\`./\${name}.mjs\`)).default;
      log(await f('lazy'));
      await import('./throws.mjs').catch((error) => log(error.message));
      await import('./throws.mjs').catch((error) => log(error.message));`,
    'lazy.mjs': `log('lazy runs'); export default 'lazy';`,
    'throws.mjs': `log('throws runs'); throw new Error('thrown');`,
  });
  assert.deepEqual(log.slice(0, 3), ['after the call', 'lazy runs', 'loaded']);
});

test('errors', async () => {
  const bad = await sameError({ 'main.mjs': `import './dep.mjs'; log('no');`, 'dep.mjs': `log('dep'); throw new TypeError('bad');` });
  assert.match(bad.error.stack, /dep\.mjs:1:19/);
  const missing = await sameError({ 'main.mjs': `import { nope } from './dep.mjs';`, 'dep.mjs': `log('never runs');` });
  assert.equal(missing.error.message, missing.nativeError.message);
  await sameError({ 'main.mjs': `export { nope } from './dep.mjs';`, 'dep.mjs': '' });
  await sameError({
    'main.mjs': `import { clash } from './stars.mjs';`,
    'stars.mjs': `export * from './a.mjs'; export * from './b.mjs';`,
    'a.mjs': 'export let clash = 1;',
    'b.mjs': 'export let clash = 2;',
  });
  await sameError({ 'main.mjs': `import './nope.mjs';` });
  await sameError({ 'main.mjs': `import './dir';`, 'dir/index.mjs': '' });
  await sameError({ 'main.mjs': 'export const = 1;' });
  await sameError({ 'main.mjs': 'let a; let a;' });
  await sameError({ 'main.mjs': 'export { undeclared };' });
  const later = await sameError({ 'main.mjs': `await null; throw new RangeError('late');` });
  assert.equal(later.error.message, 'late');
  await sameError({ 'main.mjs': `import './slow.mjs'; log('no');`, 'slow.mjs': `await null; throw new RangeError('late');` });
});

test('a module that failed fails again, with the same error', async () => {
  const graph = newGraph({ parentURL: project({ 'main.mjs': `throw new Error('once');` }) });
  const first = await graph.import('./main.mjs').catch((error) => error);
  const second = await graph.import('./main.mjs').catch((error) => error);
  assert.equal(first.message, 'once');
  assert.equal(first, second);
});

test('import.meta', async () => {
  const { url, filename, dirname, resolved, missing, dep } = await load({
    'main.mjs': `
      export const { url, filename, dirname, main } = import.meta;
      export const resolved = import.meta.resolve('./dep.mjs');
      export const missing = import.meta.resolve('./missing.mjs');
      export { main as dep } from './dep.mjs';`,
    'dep.mjs': `export const { main } = import.meta;`,
  });
  assert.match(url, /^file:.*\/main\.mjs$/);
  assert.match(filename, /main\.mjs$/);
  assert.ok(filename.startsWith(dirname));
  assert.match(resolved, /\/dep\.mjs$/);
  assert.match(missing, /\/missing\.mjs$/);
  assert.equal(dep, false);
});

test('only the first import of a graph is main', async () => {
  const graph = newGraph({
    parentURL: project({ 'a.mjs': 'export const { main } = import.meta;', 'b.mjs': 'export const { main } = import.meta;' }),
  });
  assert.equal((await graph.import('./a.mjs')).main, true);
  assert.equal((await graph.import('./b.mjs')).main, false);
});

test('source text that a careless rewrite would break', async () => {
  await same({
    'main.mjs': `#!/usr/bin/env node
      const f = () => log('called')
      import './dep.mjs'
      (0, f)()
      export { f }
      ;[1].map(log)
      const $m = 1, $mu = 2, $mt = 3, $md = 4, $mi = 5
      export { $m, $mu, $mt }
      log($m, $mu, $mt, $md, $mi, "import x from 'y'", \`export \${1}\`, /import/.test('import'))
      label: for (var i = 0; i < 2; i++) { continue label }
      export { i }
      log(i, typeof this, typeof require, typeof module, (function () { return this })())
      export const é = '\u{1F600}'; /* \u{1F600} */ export const after = 1;
      // the last line is a comment`,
    'dep.mjs': '',
  });
});

test('positions in a stack trace are those of the file', async () => {
  const { where } = await load({
    'main.mjs': `import { x } from './x.mjs'; function where() { return new Error().stack; } export { where };`,
    'x.mjs': 'export const x = 1;',
  });
  assert.match(where(), /at where \(file:.*main\.mjs:1:56\)/);
});

test('CommonJS from an ES module', async () => {
  await same({
    'main.mjs': `
      import def, { named, getter } from './lib.cjs';
      import * as ns from './lib.cjs';
      import * as compiled from './compiled.cjs';
      import fn from './fn.cjs';
      log(def, named, getter, ns.default === def, Object.keys(ns), Object.keys(compiled), compiled.default, fn());
      export * from './lib.cjs';`,
    'lib.cjs': `log('lib'); exports.named = 1; const inner = { x: 'got' };
      Object.defineProperty(exports, 'getter', { enumerable: true, get: function () { return inner.x; } });`,
    'compiled.cjs': `Object.defineProperty(exports, '__esModule', { value: true }); exports.default = 'inner'; exports.x = 1;`,
    'fn.cjs': `module.exports = () => 'fn';`,
  });
  const missing = await sameError({ 'main.mjs': `import { nope } from './lib.cjs'; log('no');`, 'lib.cjs': `exports.yes = 1;` });
  assert.match(missing.error.message, /Named export 'nope' not found/);
});

test('names that only running a CommonJS module tells', async () => {
  const main = await load({
    'main.mjs': `import { two } from './star.mjs'; export { two }; export * from './star.mjs';`,
    'star.mjs': `export * from './a.cjs'; export * from './b.cjs';`,
    'a.cjs': `for (const name of ['one']) exports[name] = name;`,
    'b.cjs': `for (const name of ['two']) exports[name] = name;`,
  });
  assert.equal(main.two, 'two');
  assert.equal(main.one, 'one');
});

test('builtins', async () => {
  await same({
    'main.mjs': `
      import fs, { readFileSync, promises } from 'node:fs';
      import * as path from 'path';
      import { EventEmitter } from 'events';
      log(fs.readFileSync === readFileSync, typeof promises.readFile, path.default.join === path.join, typeof EventEmitter);
      export { join } from 'node:path';`,
  });
});

test('JSON', { skip: !since(20, 10) }, async () => {
  await same({
    'main.mjs': `import data from './data.json' with { type: 'json' }; import * as ns from './data.json' with { type: 'json' };
      log(data, Object.keys(ns), (await import('./data.json', { with: { type: 'json' } })).default === data);`,
    'data.json': '{ "a": [1] }',
  });
});
