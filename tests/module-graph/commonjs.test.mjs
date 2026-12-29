import assert from 'node:assert/strict';
import test from 'node:test';

import { load, newGraph, project, same, since } from './harness.mjs';

test('require() loads each file once per graph', async () => {
  const parentURL = project({
    'main.cjs': `const a = require('./dep.js'), b = require('./dep'); exports.next = a.next; exports.isSame = a === b;`,
    'dep.js': 'let n = 0; exports.next = () => ++n;',
  });
  const [one, two] = [newGraph({ parentURL }), newGraph({ parentURL })];
  const first = (await one.import('./main.cjs')).default;
  const second = (await two.import('./main.cjs')).default;
  assert.equal(first.isSame, true);
  assert.deepEqual([first.next(), first.next(), second.next()], [1, 2, 1]);
  assert.equal((await one.import('./main.cjs')).default, first);
});

test('what a CommonJS module can see', async () => {
  await same({
    'main.cjs': `
      log(this === exports, module.exports === exports, __filename === module.filename, module.path === __dirname);
      log(module.loaded, module.children.length, module.paths[0] === __dirname + require('path').sep + 'node_modules');
      const child = require('./child.cjs');
      log(child.parent === module, module.children.length, child.required.value);
      log(Object.keys(require.cache).filter((file) => file.startsWith(__dirname)).length);
      log(typeof require.resolve('./child.cjs'), require.resolve('fs'), Array.isArray(require.resolve.paths('x')));
      log(typeof require.extensions['.js'], module.require === undefined, module instanceof require('module'));
      try { require('./nope.cjs'); } catch (error) { log(error.code, error.requireStack[0] === __filename); }
      try { require(''); } catch (error) { log(error.code); }
      delete require.cache[require.resolve('./child.cjs')];
      log(require('./child.cjs') === child);
      return;
      log('never');`,
    'child.cjs': `exports.parent = module.parent; exports.required = module.require('./leaf.json');`,
    'leaf.json': '{ "value": 1 }',
  }, 'main.cjs');
});

test('the main CommonJS module', async () => {
  const { default: main } = await load({
    'main.cjs': `module.exports = { isMain: require.main === module, id: module.id, dep: require('./dep.cjs') };`,
    'dep.cjs': `module.exports = require.main === module;`,
  }, { entry: 'main.cjs' });
  assert.deepEqual(main, { isMain: true, id: '.', dep: false });
});

test('a CommonJS cycle, and a module that throws', async () => {
  await same({
    'main.cjs': `
      exports.early = 1; const b = require('./b.cjs'); exports.late = 2; log(b.saw);
      for (let i = 0; i < 2; i++) try { require('./throws.cjs'); } catch (error) { log(error.message); }
      log(module.children.length);`,
    'b.cjs': `exports.saw = { ...require('./main.cjs') };`,
    'throws.cjs': `log('runs'); throw new Error('no');`,
  }, 'main.cjs');
});

test('names that Node finds in the text of a CommonJS file', async () => {
  const log = await same({
    'main.mjs': `
      import { always, inDevelopment } from './index.cjs';
      import * as hidden from './hidden.cjs';
      import { value } from './hidden.cjs';
      log(always, inDevelopment, value, hidden.value);`,
    'index.cjs': `
      if (!process.env.NOT_SET) module.exports = require('./production.cjs');
      else module.exports = require('./development.cjs');`,
    'development.cjs': `exports.always = 1; exports.inDevelopment = 2;`,
    'production.cjs': `exports.always = 1;`,
    'hidden.cjs': `Object.defineProperty(exports, 'value', { value: 3 });`,
  });
  assert.deepEqual(log, [1, undefined, 3, 3]);
});

test('import() from CommonJS', async () => {
  await same({
    'main.cjs': `
      const imported = import('./lib.mjs');
      log('first');
      exports.done = imported.then((ns) => log(ns.value));`,
    'lib.mjs': `log('lib'); export const value = 1;`,
  }, 'main.cjs');
});

test('require() of an ES module', { skip: !since(22, 12) }, async () => {
  await same({
    'main.cjs': `
      const lib = require('./lib.mjs');
      log(lib.a, lib.default, lib.__esModule, Object.keys(lib), require('./plain.mjs').__esModule, require('./only.mjs'));
      lib.up(); log(lib.a);
      for (const name of ['./tla.mjs', './tla-below.mjs']) try { require(name); } catch (error) { log(error.code); }
      try { require('./throws.mjs'); } catch (error) { log(error.message); }`,
    'lib.mjs': 'export let a = 1; export const up = () => { a++; }; export default "default";',
    'plain.mjs': 'export const a = 1;',
    'only.mjs': `const only = 'only'; export { only as 'module.exports' };`,
    'tla.mjs': 'await null;',
    'tla-below.mjs': `import './tla.mjs';`,
    'throws.mjs': `throw new Error('no');`,
  }, 'main.cjs');
});

test('createRequire() stays in the graph', async () => {
  const main = await load({
    'main.mjs': `
      import module, { createRequire } from 'node:module';
      import * as ns from 'module';
      const require = createRequire(import.meta.url);
      export const lib = require('./lib.cjs');
      export { default as imported } from './lib.cjs';
      export const viaDefault = module.createRequire(import.meta.url)('./lib.cjs');
      export const viaRequire = require('module').createRequire(import.meta.url)('./lib.cjs');
      export const builtins = [module.builtinModules.length > 10, ns.isBuiltin('fs'), typeof module._extensions];`,
    'lib.cjs': 'exports.lib = {};',
  });
  assert.equal(main.lib, main.imported);
  assert.equal(main.viaDefault, main.lib);
  assert.equal(main.viaRequire, main.lib);
  assert.deepEqual(main.builtins, [true, true, 'object']);
});

test('packages, their conditions and "imports"', async () => {
  await same({
    'main.mjs': `
      import dual from 'dual'; import { viaRequire } from './side.cjs'; import inner from '#inner'; import sub from 'dual/sub';
      log(dual, viaRequire, inner, sub);
      await import('dual/private.js').catch((error) => log(error.code));`,
    'side.cjs': `exports.viaRequire = require('dual');`,
    'inner.mjs': `export default 'inner';`,
    'package.json': '{ "imports": { "#inner": "./inner.mjs" } }',
    'node_modules/dual/package.json': JSON.stringify({
      name: 'dual',
      exports: { '.': { import: './index.mjs', require: './index.cjs' }, './sub': './sub.mjs' },
    }),
    'node_modules/dual/index.mjs': `export default 'esm';`,
    'node_modules/dual/index.cjs': `module.exports = 'cjs';`,
    'node_modules/dual/sub.mjs': `export default import.meta.url.endsWith('dual/sub.mjs');`,
    'node_modules/dual/private.js': '',
  });
});
