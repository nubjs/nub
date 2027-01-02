// Specifiers to files. TypeScript's own rules (tsconfig `paths`, `./x` for `x.ts`) are
// answered by the resolver Nub's runner uses, and everything else by Node itself.
import * as nodeModule from 'node:module';
import { fileURLToPath } from 'node:url';

import * as core from '../runtime/transform-core.mjs';
import { coded } from './errors.mjs';
import { context } from './owner.mjs';

const { createRequire, isBuiltin } = nodeModule;

// Node resolves from the module that asks, and `import.meta.resolve` takes no other
// parent without a flag. A hook that answers one private specifier does: it passes the
// real specifier and parent on to Node's own resolver, or to other hooks below it.
const REQUEST = 'module-graph:';
let registered = false;

function nodeResolve(specifier, parentURL) {
  if (nodeModule.registerHooks === undefined) return resolveOnHookThread(specifier, parentURL);
  let failure;
  const hooks = nodeModule.registerHooks({
    resolve(request, asked, next) {
      if (request !== REQUEST) return next(request, asked);
      try {
        return next(specifier, core.nextResolveContext({ ...asked, parentURL }));
      } catch (error) {
        failure = error;
        throw error;
      }
    },
  });
  try {
    const url = import.meta.resolve(REQUEST);
    // `import.meta.resolve` returns the URL of a file that isn't there.
    if (failure === undefined) return url;
  } catch (error) {
    failure ??= error;
  } finally {
    hooks.deregister();
  }
  throw failure;
}

// Below Node 22.15, where hooks run on a thread of their own.
function resolveOnHookThread(specifier, parentURL) {
  if (!registered) {
    registered = true;
    // The thread is the process's, even when a graph's code is what needed it first.
    context.exit(() => nodeModule.register('./resolve-hook.mjs', import.meta.url));
  }
  const url = import.meta.resolve(REQUEST + encodeURIComponent(JSON.stringify([specifier, parentURL])));
  if (!url.startsWith(REQUEST)) return url;
  const { message, code, missing } = JSON.parse(decodeURIComponent(url.slice(REQUEST.length)));
  const error = coded(code, message);
  if (missing !== undefined) error.url = missing;
  throw error;
}

export function builtinURL(specifier) {
  if (!isBuiltin(specifier)) return null;
  return specifier.startsWith('node:') ? specifier : `node:${specifier}`;
}

/** The URL an `import` of `specifier` loads. */
export function resolveImport(specifier, parentURL) {
  const builtin = builtinURL(specifier);
  if (builtin !== null) return builtin;
  let found = core.resolveSpec(specifier, parentURL);
  if (found?.redirect) {
    found = core.resolveRedirect(found.redirect, {}, (request, { parentURL }) => ({
      url: nodeResolve(request, parentURL),
    }));
  }
  // `data:`: the runner's stand-in for a polyfill package. A graph loads the package.
  if (found && !found.url.startsWith('data:')) return found.url;
  try {
    return nodeResolve(specifier, parentURL);
  } catch (error) {
    const parentPath = parentURL.startsWith('file:') ? fileURLToPath(parentURL) : '';
    const source = core.outDirSourceURL(error, specifier, parentPath, false);
    if (source !== null) return source;
    throw error;
  }
}

/** The path a `require()` of `specifier` loads. `from` is Node's own `require` there. */
export function resolveRequire(specifier, parentPath, from, options) {
  if (options?.paths === undefined) {
    let found = core.resolveCjsPath(specifier, parentPath);
    if (found !== null && typeof found === 'object') found = resolvePackages(found);
    if (found !== null) return core.cjsRealPath(found);
  }
  try {
    return from.resolve(specifier, options);
  } catch (error) {
    const lookup = () => options?.paths ?? from.resolve.paths(specifier) ?? [];
    const source = core.outDirSource(error, specifier, parentPath, false, lookup);
    if (source !== null) return source;
    throw error;
  }
}

// tsconfig `paths` that name installed packages, each asked for by its own name.
function resolvePackages({ packages, otherwise }) {
  for (const { specifier, packageJson, file } of packages) {
    if (!core.namesABuiltin(specifier)) {
      try {
        return createRequire(packageJson).resolve(specifier);
      } catch (error) {
        if (!core.isPackageRefusal(error)) throw error;
      }
    }
    if (file) return file;
  }
  return otherwise ?? null;
}
