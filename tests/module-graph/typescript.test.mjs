import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { load, newGraph, project } from './harness.mjs';

test('TypeScript, JSX, and extensions left off', async () => {
  const main = await load({
    'package.json': '{ "type": "module" }',
    'main.ts': `
      import { Color, type Shape } from './color';
      import { view } from './view.js';
      export const color: Color = Color.Green;
      export const shape: Shape = { sides: 3 };
      export { view };`,
    'color.ts': 'export enum Color { Red, Green } export interface Shape { sides: number }',
    'view.tsx': `/** @jsxRuntime classic @jsx h */ const h = (...args: unknown[]) => args; export const view = <a b="c">d</a>;`,
  }, { entry: 'main.ts' });
  assert.equal(main.color, 1);
  assert.deepEqual(main.view, ['a', { b: 'c' }, 'd']);
});

test('tsconfig "paths"', async () => {
  const main = await load({
    'tsconfig.json': '{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }',
    'package.json': '{ "type": "module" }',
    'main.ts': `import { x } from '@/x'; import { createRequire } from 'node:module'; export { x };
      export const y = createRequire(import.meta.url)('@/y.cts');`,
    'src/x.ts': `export const x: number = 1;`,
    'src/y.cts': `export = 'y';`,
  }, { entry: 'main.ts' });
  assert.deepEqual([main.x, main.y], [1, 'y']);
});

test('a project that compiles to CommonJS', async () => {
  const main = await load({
    'tsconfig.json': '{ "compilerOptions": { "module": "commonjs", "esModuleInterop": true } }',
    'main.ts': `import dep, { n, up } from './dep'; import path from 'path'; up();
      export const seen = [typeof require, dep, n, typeof path.join]; export default 'main';`,
    'dep.ts': `export let n = 0; export const up = () => { n++; }; export default 'dep';`,
  }, { entry: 'main.ts' });
  assert.deepEqual(main.seen, ['function', 'dep', 1, 'function']);
  assert.equal(main.default, 'main');
});

test('legacy decorators, whose helpers are the package\'s own dependency', async () => {
  const main = await load({
    'tsconfig.json': '{ "compilerOptions": { "experimentalDecorators": true } }',
    'package.json': '{ "type": "module" }',
    'main.ts': `const seen: string[] = []; const mark = (_: unknown, key: string) => { seen.push(key); };
      class A { @mark method() {} } export { seen, A };`,
  }, { entry: 'main.ts' });
  assert.deepEqual(main.seen, ['method']);
});

test('data files', async () => {
  const main = await load({
    'package.json': '{ "type": "module" }',
    'main.ts': `import yaml from './a.yaml'; import toml from './a.toml'; import json from './a.json'; export { yaml, toml, json };`,
    'a.yaml': 'x: 1',
    'a.toml': 'x = 2',
    'a.json': '{ "x": 3 }',
  }, { entry: 'main.ts' });
  assert.deepEqual([main.yaml.x, main.toml.x, main.json.x], [1, 2, 3]);
});

test('TypeScript state is per graph', async () => {
  const parentURL = project({ 'package.json': '{ "type": "module" }', 'main.ts': 'export let n: number = 0; export const up = () => ++n;' });
  const one = await newGraph({ parentURL }).import('./main.ts');
  const two = await newGraph({ parentURL }).import('./main.ts');
  one.up();
  assert.deepEqual([one.n, two.n], [1, 0]);
});

test('stack traces point at the TypeScript source with --enable-source-maps', () => {
  const parentURL = project({
    'app.ts': `
      interface Removed { a: string }
      enum Kept { A }
      export const where = (): string => new Error('here').stack!;`,
    'host.mjs': `
      import { ModuleGraph } from 'node-module-graph';
      const app = await new ModuleGraph({ parentURL: import.meta.url }).import('./app.ts');
      console.log(app.where());`,
  });
  const host = fileURLToPath(new URL('host.mjs', parentURL));
  const { stdout, stderr } = spawnSync(process.execPath, ['--enable-source-maps', host], { encoding: 'utf8' });
  assert.match(stdout, /app\.ts:4:\d+/, stderr);
});
