// Shared Yarn PnP ESM-resolution helper, used by BOTH realms that resolve ESM
// imports: the main-thread preload (preload-common.cjs, fast tier) and the
// compat-tier loader worker (preload-async-hooks.mjs). CJS resolution does NOT live
// here — it just strips the `conditions` option and delegates to PnP's own patched
// `_resolveFilename` (see installCjsRequireHooks). ESM is different: PnP does not
// patch the ESM loader, so `import` of a PnP dep must be resolved explicitly, AND it
// must pass the *import* conditions — otherwise a dual package (separate `import` /
// `require` exports) resolves to its CJS build and `import { x }` fails. So we go
// through `pnpapi.resolveRequest` (the only PnP resolver that accepts conditions).
const {
  JSONParse,
  RegExpPrototypeTest,
  Set,
  SetPrototypeAdd,
  StringPrototypeCharCodeAt,
  StringPrototypeEndsWith,
  StringPrototypeSlice,
} = require("./primordials.cjs");

const { readFileSync } = require("node:fs");
const { dirname, join, sep } = require("node:path");
const { fileURLToPath, pathToFileURL } = require("node:url");

// A directory issuer for resolveRequest: cwd with a trailing separator so PnP treats
// it as a directory. `path.sep` (not a literal "/") keeps it correct on Windows.
const cwdIssuer = () => process.cwd() + sep;

// Module format of a resolved file. `.mjs`/`.cjs` are unambiguous; a `.js` file
// inherits its nearest package's `type`, read by walking up to package.json via the
// zip-patched `fs` (`.pnp.cjs` patches `fs`, so reads inside `.zip` work in both
// realms). No pnpapi needed. Undefined leaves the format to the loader, as without
// PnP: for a `.js` whose package has no `type`, so Node's syntax detection runs, and
// for any other file (a `.ts` labelled "commonjs" reads to Nub as a format another
// hook chose, and it steps aside). A file in a zip or a virtual path stays
// "commonjs" where its package has no `type`, since only PnP's patched `fs` reads it.
const IN_ARCHIVE = /\.zip[\\/]|[\\/]__virtual__[\\/]/;
function formatOf(resolvedPath) {
  if (StringPrototypeEndsWith(resolvedPath, ".mjs")) return "module";
  if (StringPrototypeEndsWith(resolvedPath, ".cjs")) return "commonjs";
  if (!StringPrototypeEndsWith(resolvedPath, ".js")) return undefined;
  const untyped = RegExpPrototypeTest(IN_ARCHIVE, resolvedPath) ? "commonjs" : undefined;
  let dir = dirname(resolvedPath);
  for (let i = 0; i < 16; i++) {
    try {
      const text = readFileSync(join(dir, "package.json"), "utf8");
      // Node reads past a byte order mark, and `JSON.parse` doesn't.
      const pj = JSONParse(StringPrototypeCharCodeAt(text, 0) === 0xFEFF ? StringPrototypeSlice(text, 1) : text);
      return pj.type === "module" ? "module" : pj.type === "commonjs" ? "commonjs" : untyped;
    } catch {}
    const up = dirname(dir);
    if (up === dir) break;
    dir = up;
  }
  return untyped;
}

// Resolve a `specifier` through PnP for a hook `context`, applying the correct
// exports conditions so a dual package resolves to the right build. Returns a Node
// resolve-hook result `{ url, format, shortCircuit }`, or `null` if PnP can't resolve
// it (the caller then delegates). Throwing is also a fall-through signal.
//
// Conditions: trust `context.conditions` when Node populates it (Node 24+/26 for both
// import and require; Node 22.15 for import). But Node 22.15 hands the resolve hook
// an EMPTY `conditions` for a `require()` — so when it's empty, infer the side from
// `importAttributes` (`undefined` ⇒ a require, an object ⇒ an import) and apply the
// matching default. Without this a 22.15 `require()` of a dual package would wrongly
// get the `import` build.
//
// `suffixed` is an import of a relative or absolute path with a `?` or `#`, split as
// Node splits it (`{ file, suffix }`, transform-core `suffixedImportPath`). Node
// resolves such a path, whoever imports it, unless the path is in a zip or a virtual
// path, which only PnP's `fs` can read: there PnP resolves it with no extension
// probing, and the URL keeps the query and hash, as in Yarn's own ESM loader.
// Elsewhere this returns null, for Node.
function pnpResolveEsm(api, specifier, context, suffixed = null) {
  if (suffixed !== null && (suffixed.file === null || !RegExpPrototypeTest(IN_ARCHIVE, suffixed.file))) {
    return null;
  }
  const parentURL = context && context.parentURL;
  const issuer = parentURL ? fileURLToPath(parentURL) : cwdIssuer();
  let conds = context && context.conditions;
  if (!conds || !conds.length) {
    const isImport = !!context && context.importAttributes !== undefined;
    conds = isImport ? ["node", "import"] : ["node", "require"];
  }
  const conditions = new Set();
  for (const condition of conds) SetPrototypeAdd(conditions, condition);
  const resolved = suffixed === null
    ? api.resolveRequest(specifier, issuer, { conditions })
    : api.resolveRequest(suffixed.file, issuer, { conditions, extensions: [] });
  if (!resolved) return null;
  const url = pathToFileURL(resolved).href + (suffixed === null ? "" : suffixed.suffix);
  return { url, format: formatOf(resolved), shortCircuit: true };
}

module.exports = { pnpResolveEsm, cwdIssuer };
//# sourceURL=nub-runtime/pnp-util.cjs
