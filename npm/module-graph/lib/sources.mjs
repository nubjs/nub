// Files, read and compiled once for the whole process, whatever number of graphs run them.
//
// Each compiles to a function that takes the graph's `globals` and returns the module as
// another function (crates/nub-native/src/factory.rs). Every graph calls the same two, so
// V8 keeps one copy of the bytecode, of the type feedback and of the optimized code.
import { readFileSync, statSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

import * as core from '../runtime/transform-core.mjs';
import { commonjsImports, moduleFactory } from './addon.mjs';
import { coded } from './errors.mjs';

// For an `import()` that Node itself runs, in code made with `new Function`.
const importModuleDynamically = vm.constants?.USE_MAIN_CONTEXT_DEFAULT_LOADER;

const sources = new Map();

/**
 * How many times a changed file has replaced the source an earlier graph runs. Links
 * between sources are reused only among graphs that have seen the same ones.
 */
export let generation = 0;

/** The current source of a URL. `parentURL` names the importer in an error. */
export function sourceOf(url, type, parentURL) {
  const key = type === 'text' ? `text:${url}` : url;
  const known = sources.get(key);
  if (known !== undefined && known.isCurrent()) return known;
  const source = new Source(url, type, parentURL);
  sources.set(key, source);
  if (known !== undefined) generation++;
  return source;
}

class Source {
  /** `module`, `commonjs`, `json` or `addon`. */
  format;
  path = null;
  /** Specifiers this file imports and requires, resolved. */
  imports = new Map();
  requires = new Map();
  /** Links of a `generation`, kept by registry.mjs. */
  links = null;
  shape = null;
  #stamp = null;
  #code;
  #compiled = new Map();
  #declared = null;

  constructor(url, type, parentURL) {
    this.url = url;
    if (url.startsWith('data:')) {
      this.#define(...readDataURL(url));
      return;
    }
    if (!url.startsWith('file:')) {
      throw coded('ERR_UNSUPPORTED_ESM_URL_SCHEME', `A module graph can't load ${url}`);
    }
    this.path = fileURLToPath(url);
    this.#stamp = statFile(this.path, url, parentURL);
    this.#define(...readFile(this.path, url, type));
  }

  /** A graph made after a file was edited runs the edit. */
  isCurrent() {
    if (this.#stamp === null) return true;
    const stat = statSync(this.path, { throwIfNoEntry: false });
    return stat?.mtimeMs === this.#stamp.mtimeMs && stat.size === this.#stamp.size;
  }

  #define(format, code, esDefault = false) {
    // An extension Node doesn't know: `require()` runs it as CommonJS, `import` refuses.
    this.isUnknown = format === null;
    format ??= 'commonjs';
    this.format = format;
    // Compiled TypeScript with an `export default` of its own, whatever `module.exports` is.
    this.esDefault = esDefault;
    if (format === 'module') this.#defineModule(code);
    else if (format === 'commonjs') this.#defineCommonJs(code);
  }

  #defineModule(code) {
    const factory = moduleFactory(this.path ?? this.url, code);
    if (factory.errors.length > 0) {
      const [{ message, codeframe }] = factory.errors;
      throw new SyntaxError(codeframe ?? message);
    }
    this.requests = factory.requests;
    this.bindings = factory.imports;
    this.locals = factory.locals;
    this.exports = new Map(factory.exports.map((e) => [e.name, e]));
    this.stars = factory.stars;
    this.isAsync = factory.isAsync;
    this.#code = {
      parameters: [],
      head: '"use strict";return (',
      column: factory.prologueLength,
      body: factory.code,
    };
  }

  #defineCommonJs(code) {
    const imports = /\bimport\s*\(/.test(code) ? commonjsImports(code) : null;
    if (imports !== null) code = imports.code;
    this.#code = {
      parameters: imports === null ? [] : [imports.name],
      head: 'return (function(exports,require,module,__filename,__dirname){',
      column: 0,
      // A comment as long as the hashbang, so that columns and lines stay put.
      body: `${code.replace(/^#!/, '//')}\n}`,
    };
  }

  /**
   * Whether Node finds an export of this name in the text of a CommonJS file. What it
   * finds can be imported even where the file never sets it, such as a name that only the
   * development build of a package has.
   */
  declares(name) {
    if (this.format !== 'commonjs') return false;
    // Without the brace that closes the function.
    this.#declared ??= new Set(core.scannedNames(this.#code.body.slice(0, -2), this.path, new Set([this.url])));
    return this.#declared.has(name);
  }

  /** The module's function, given the names and values of the graph's `globals`. */
  instantiate(names, values, dynamicImport) {
    const { parameters } = this.#code;
    const key = names.join();
    let compiled = this.#compiled.get(key);
    if (compiled === undefined) {
      compiled = this.#compile([...names, ...parameters]);
      this.#compiled.set(key, compiled);
    }
    return parameters.length === 0 ? compiled(...values) : compiled(...values, dynamicImport);
  }

  #compile(parameters) {
    const { head, column, body } = this.#code;
    const opening = `(function(${parameters.join()}){${head}`;
    registerSourceMap(this.url, body);
    const script = new vm.Script(`${opening}${body}\n)})`, {
      // What Node names the two kinds of module in a stack trace.
      filename: this.format === 'module' ? this.url : this.path,
      columnOffset: -(opening.length + column),
      importModuleDynamically,
    });
    return script.runInThisContext();
  }
}

function statFile(path, url, parentURL) {
  const stat = statSync(path, { throwIfNoEntry: false });
  const importer = parentURL === undefined ? '' : ` imported from ${parentURL}`;
  if (stat === undefined) {
    const error = coded('ERR_MODULE_NOT_FOUND', `Cannot find module '${path}'${importer}`);
    error.url = url;
    throw error;
  }
  if (stat.isDirectory()) {
    throw coded('ERR_UNSUPPORTED_DIR_IMPORT', `Directory import '${path}' is not supported${importer}`);
  }
  return stat;
}

function readFile(path, url, type) {
  if (type === 'text') return ['module', core.loadTextImport(url).source];
  const extension = core.extname(url);
  if (core.dataExtsFor(url)[extension]) return ['module', core.loadData(url, extension).source];
  if (extension === '.json') return ['json'];
  if (extension === '.node') return ['addon'];
  let loaded = null;
  // `true`: a project whose tsconfig says `"module": "commonjs"` runs as CommonJS.
  if (core.nubCompiles(url)) loaded = core.loadTranspile(url, extension, undefined, true);
  else if (!core.isDependency(url)) loaded = core.maybeTranspilePlainJs(url, extension);
  if (loaded !== null) {
    const { format, source } = loaded;
    return [format, source, format === 'commonjs' && hasOwnDefault(source, extension)];
  }
  const format = core.nodeFileFormat(url);
  if (format === 'wasm') {
    throw coded('ERR_UNKNOWN_MODULE_FORMAT', `A module graph can't load WebAssembly modules: ${path}`);
  }
  const source = readFileSync(path, 'utf8');
  return [format, source.charCodeAt(0) === 0xfeff ? source.slice(1) : source];
}

// Whether an importer's default is the file's `export default`, as Nub's own loader has
// it, or `module.exports`, as for a file written in CommonJS or with `export =`.
function hasOwnDefault(source, extension) {
  const at = source.lastIndexOf(core.MANIFEST_PREFIX);
  if (at < 0 || extension === '.cts') return false;
  const [manifest] = source.slice(at + core.MANIFEST_PREFIX.length).split('\n', 1);
  return !JSON.parse(manifest).assign;
}

function readDataURL(url) {
  const match = /^data:([^,;]*)[^,]*?(;base64)?,(.*)$/s.exec(url);
  const [, mime, base64, data] = match ?? [];
  const text = base64 ? Buffer.from(data, 'base64').toString() : decodeURIComponent(data ?? '');
  if (mime === 'text/javascript') return ['module', text];
  if (mime === 'application/json') return ['module', `export default JSON.parse(${JSON.stringify(text)});`];
  throw coded('ERR_UNKNOWN_MODULE_FORMAT', `A module graph can't load ${mime ?? url}`);
}

// Node reads source maps from the modules it compiles and from what `eval` names, and not
// from a `vm.Script`. So the map goes in through an `eval` of nothing under the same name.
function registerSourceMap(url, body) {
  if (!process.sourceMapsEnabled) return;
  const comment = /\/\/# sourceMappingURL=\S+(?=\s*(?:\/\/# \w+=\S*\s*)*\}?\s*$)/.exec(body);
  if (comment === null) return;
  try {
    (0, eval)(`0\n//# sourceURL=${url}\n${comment[0]}`);
  } catch {
    // Code generation from strings is turned off: traces keep the compiled positions.
  }
}
