// The native addon, loaded before anything that needs it. transform-core.mjs loads it
// too, as it is evaluated, from a path in the environment: that variable is set here and
// taken back by `restoreEnvironment`, so a child process doesn't inherit it.
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const { platformKey, resolveAddonPath } = require('../runtime/loader-platform.cjs');

const beside = fileURLToPath(new URL('../runtime/addons/nub-native.node', import.meta.url));
const path = existsSync(beside) ? beside : resolveAddonPath(require);
if (path === null) {
  throw new Error(
    `The native addon for ${platformKey()} isn't installed. ` +
      'It comes as an optional dependency, so check that your install didn\'t leave those out.',
  );
}

const before = process.env.__NUB_ADDON_PATH;
process.env.__NUB_ADDON_PATH = path;

export function restoreEnvironment() {
  if (before === undefined) delete process.env.__NUB_ADDON_PATH;
  else process.env.__NUB_ADDON_PATH = before;
}

export const { moduleFactory, commonjsImports } = require(path);
