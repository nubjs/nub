// One graph's modules: linked, evaluated and required as Node does it, over the sources
// that every graph shares.
import { createRequire, Module as NodeModule } from 'node:module';
import { dirname } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import vm from 'node:vm';

import { coded, disposedError } from './errors.mjs';
import { context, sharePool } from './owner.mjs';
import { builtinURL, resolveImport, resolveRequire } from './resolve.mjs';
import { generation, sourceOf } from './sources.mjs';

const hostRequire = createRequire(import.meta.url);
const [nodeMajor] = process.versions.node.split('.').map(Number);

const NEW = 0;
const RUNNING = 1;
const DONE = 2;
const FAILED = 3;

/** In place of an export's key: the module's namespace object. */
const NAMESPACE = Symbol('namespace');
/** In place of an export's key: every name but `default`, for `export *` from CommonJS. */
const EVERYTHING = Symbol('everything');
const AMBIGUOUS = Symbol('ambiguous');

class Module {
  state = NEW;
  error;
  /** Settled once a module that waits for a top-level `await` is done or failed. */
  promise = null;
  deps = [];
  // Modules that import each other finish together, when the first one reached does.
  root = this;
  isCyclic = false;
  isAsync = false;
  depth = -1;
  low = -1;
  space = null;

  constructor(registry, key, url) {
    this.registry = registry;
    this.key = key;
    this.url = url;
  }

  start() {}
  bind() {}

  fail(error) {
    this.state = FAILED;
    this.error = error;
    this.promise = null;
  }
}

const isObject = (value) => value !== null && (typeof value === 'object' || typeof value === 'function');

/** Properties of a function, or of what a compiler emits, that aren't enumerable. */
const HIDDEN = new Set(['__esModule', 'length', 'name', 'prototype', 'arguments', 'caller']);

/** CommonJS, JSON, an addon or a builtin: `module.exports`, whose names a run decides. */
class ValueModule extends Module {
  #load;
  #waiting = [];
  exports;

  constructor(registry, key, url, source, load) {
    super(registry, key, url);
    this.source = source;
    this.esDefault = source?.esDefault === true;
    this.#load = load;
  }

  run() {
    this.exports = this.#load();
    this.state = DONE;
    for (const [key, set, slot] of this.#waiting) this.#tell(key, set, slot);
    this.#waiting = null;
  }

  has(name) {
    if (name === 'default') return !this.esDefault || this.exports.default !== undefined;
    if (this.source?.format === 'json') return false;
    if (name === 'module.exports') return nodeMajor >= 23 && this.source?.format === 'commonjs';
    const { exports, source } = this;
    if (isObject(exports) && name in exports) return true;
    return source !== null && source.format === 'commonjs' && source.declares(name);
  }

  read(name) {
    if (name === 'default') return this.esDefault ? this.exports.default : this.exports;
    if (name === 'module.exports') return this.exports;
    return this.exports?.[name];
  }

  names() {
    const { exports } = this;
    const names = new Set(['default']);
    if (this.source?.format === 'json') return names;
    if (!isObject(exports)) return names;
    for (const name of Object.keys(exports)) names.add(name);
    if (this.source?.format === 'commonjs') {
      for (const name of Object.getOwnPropertyNames(exports)) {
        if (!names.has(name) && !HIDDEN.has(name) && this.source.declares(name)) names.add(name);
      }
    }
    if (this.esDefault) {
      if (!this.has('default')) names.delete('default');
    } else {
      if (this.has('module.exports')) names.add('module.exports');
      if (exports.__esModule) names.add('__esModule');
    }
    return names;
  }

  /** Call `set(slot, value)` with what `key` stands for, now or when the module has run. */
  listen(key, set, slot) {
    if (this.state === DONE) this.#tell(key, set, slot);
    else this.#waiting?.push([key, set, slot]);
  }

  #tell(key, set, slot) {
    if (key === NAMESPACE) {
      set(slot, this.namespace());
    } else if (key === EVERYTHING) {
      for (const name of this.names()) if (name !== 'default') set(name, readQuietly(this, name));
    } else if (this.has(key)) {
      set(slot, this.read(key));
    }
  }

  namespace() {
    if (this.space !== null) return this.space;
    const names = [...this.names()].sort();
    this.space = makeNamespace(this.source ?? builtinShapes(this.url), names);
    for (const name of names) this.space[name] = readQuietly(this, name);
    return this.space;
  }

  get required() {
    return this.exports;
  }
}

// A getter that throws leaves its name undefined, as in Node's import of CommonJS.
function readQuietly(module, name) {
  try {
    return module.read(name);
  } catch {
    return undefined;
  }
}

/**
 * An ES module. It is also the object its compiled code calls `$m`, which sets `set` and
 * `get`, and calls `L` with the index of each export it has just written.
 */
class EsModule extends Module {
  set = null;
  get = null;
  L = null;
  #body = null;
  #targets = null;
  /** What waits for each local, as `set, slot` pairs. */
  #listeners = null;
  /** Imports from CommonJS that haven't run yet, by index. */
  #unresolved = null;
  #meta = null;

  constructor(registry, key, url, source) {
    super(registry, key, url);
    this.source = source;
    this.isAsync = source.isAsync;
  }

  /** Up to the module's first statement, by when its function declarations exist. */
  start() {
    if (this.source.isAsync) return;
    this.#body = this.registry.instantiate(this.source).call(undefined, this);
    this.#body.next();
  }

  findImports() {
    this.#targets = this.registry.linksOf(this);
  }

  bind() {
    const { bindings } = this.source;
    // An async module has no `set` before it runs: `go` binds it then.
    if (bindings.length === 0 || this.set === null) return;
    const targets = this.#targets;
    this.#targets = null;
    targets.forEach((target, index) => {
      if (target.any !== undefined || isPending(target)) {
        this.#unresolved ??= new Map();
        this.#unresolved.set(index, bindings[index]);
        const set = (slot, value) => {
          if (this.#unresolved.delete(slot)) this.set(slot, value);
        };
        for (const { module, key } of target.any ?? [target]) module.listen(key, set, index);
      } else {
        target.module.listen(target.key, this.set, index);
      }
    });
  }

  /** Called by the compiled code of an async module, before its first statement. */
  go() {
    this.bind();
    this.#requireImports();
  }

  #requireImports() {
    if (!(this.#unresolved?.size > 0)) return;
    const [{ request, name }] = this.#unresolved.values();
    throw missingExport(this.source.requests[request].specifier, name, true);
  }

  run() {
    if (this.isCyclic) this.L = tell;
    if (this.source.isAsync) return this.registry.instantiate(this.source).call(undefined, this);
    this.#requireImports();
    this.#body.next();
    this.#body = null;
  }

  finish() {
    this.state = DONE;
    this.promise = null;
    this.L = null;
    if (this.#listeners === null) return;
    this.tell(...this.#listeners.keys());
    for (const index of this.#listeners.keys()) {
      if (this.source.locals[index].live) this.L = tell;
      else this.#listeners.delete(index);
    }
    if (this.L === null) this.#listeners = null;
  }

  tell(...indexes) {
    for (const index of indexes) {
      const listeners = this.#listeners?.get(index);
      if (listeners === undefined) continue;
      const value = this.get(index);
      for (let i = 0; i < listeners.length; i += 2) listeners[i](listeners[i + 1], value);
    }
  }

  listen(key, set, slot) {
    if (key === NAMESPACE) {
      set(slot, this.namespace());
      return;
    }
    const { hoisted, live } = this.source.locals[key];
    if (this.get !== null && (this.state !== NEW || hoisted)) {
      try {
        set(slot, this.get(key));
      } catch (error) {
        // Not initialized yet: it will be told.
        if (this.state === DONE) throw error;
      }
      if (this.state === DONE && !live) return;
    }
    this.#listeners ??= new Map();
    const listeners = this.#listeners.get(key);
    if (listeners === undefined) this.#listeners.set(key, [set, slot]);
    else listeners.push(set, slot);
    if (this.state !== NEW) this.L = tell;
  }

  get meta() {
    if (this.#meta !== null) return this.#meta;
    const { url, registry } = this;
    const meta = { __proto__: null };
    if (url.startsWith('file:')) {
      meta.filename = fileURLToPath(url);
      meta.dirname = dirname(meta.filename);
    }
    meta.main = registry.mainURL === url;
    meta.resolve = (specifier) => registry.resolveURL(`${specifier}`, url);
    meta.url = url;
    return (this.#meta = meta);
  }

  import(specifier, options) {
    return this.registry.importFrom(this.source, specifier, options);
  }

  namespace() {
    return (this.space ??= this.#makeNamespace(false));
  }

  // The object is what `ns.name` reads, so it stays a plain one with a fixed shape: each
  // export is stored on it and stored again when the module writes to it.
  #makeNamespace(isInterop) {
    const names = new Set();
    const values = new Set();
    collectNames(this, names, values, new Set());
    const targets = new Map();
    for (const name of names) {
      const target = findExport(this, name);
      if (target !== null && target !== AMBIGUOUS) targets.set(name, target);
    }
    const keys = [...targets.keys()];
    if (isInterop) keys.push('__esModule');
    const space = makeNamespace(this.source, keys.sort());
    if (!isInterop) this.space = space;
    const set = (name, value) => {
      space[name] = value;
    };
    for (const [name, target] of targets) {
      for (const { module, key } of target.any ?? [target]) module.listen(key, set, name);
    }
    if (isInterop) space.__esModule = true;
    const setNew = (name, value) => {
      if (!names.has(name)) space[name] = value;
    };
    for (const module of values) module.listen(EVERYTHING, setNew);
    return space;
  }

  #required;
  /** What `require()` of this module returns. */
  get required() {
    if (this.#required === undefined) {
      const space = this.namespace();
      if ('module.exports' in space) this.#required = space['module.exports'];
      else if ('default' in space && !space.__esModule) this.#required = this.#makeNamespace(true);
      else this.#required = space;
    }
    return this.#required;
  }
}

/** The value of `$m.L` while somebody may be waiting for this module's exports. */
function tell(...indexes) {
  this.tell(...indexes);
}

const isPending = ({ module, key }) =>
  module instanceof ValueModule && module.state !== DONE && key !== NAMESPACE;

function missingExport(specifier, name, isCommonJs) {
  return new SyntaxError(
    isCommonJs
      ? `Named export '${name}' not found. The requested module '${specifier}' is a CommonJS module, ` +
        `which doesn't export that name.`
      : `The requested module '${specifier}' does not provide an export named '${name}'`,
  );
}

/**
 * The module and key that `name` of `module` stands for, through any re-exports; `any` of
 * several where only running CommonJS can tell; `null` when there is none.
 */
function findExport(module, name, seen = []) {
  if (module instanceof ValueModule) {
    return module.state === DONE && !module.has(name) ? null : { module, key: name };
  }
  if (seen.some(([m, n]) => m === module && n === name)) return null;
  seen.push([module, name]);
  const { source, deps } = module;
  const own = source.exports.get(name);
  if (own !== undefined) {
    if (own.request === undefined) return { module, key: own.local };
    const dep = deps[own.request];
    return own.importName === undefined ? { module: dep, key: NAMESPACE } : findExport(dep, own.importName, seen);
  }
  if (name === 'default') return null;
  let found = null;
  const any = [];
  for (const request of source.stars) {
    const target = findExport(deps[request], name, seen);
    if (target === null) continue;
    if (target === AMBIGUOUS) return AMBIGUOUS;
    if (target.any !== undefined) any.push(...target.any);
    else if (isPending(target)) any.push(target);
    else if (found === null) found = target;
    else if (found.module !== target.module || found.key !== target.key) return AMBIGUOUS;
  }
  if (found !== null || any.length === 0) return found;
  return any.length === 1 ? any[0] : { any };
}

function collectNames(module, names, values, seen) {
  if (module instanceof ValueModule) {
    if (module.state === DONE) for (const name of module.names()) names.add(name);
    else values.add(module);
    return;
  }
  if (seen.has(module)) return;
  seen.add(module);
  for (const name of module.source.exports.keys()) names.add(name);
  for (const request of module.source.stars) {
    const starred = new Set();
    collectNames(module.deps[request], starred, values, seen);
    starred.delete('default');
    for (const name of starred) names.add(name);
  }
}

/** Modules that a graph's code shares with its host, as it does builtins, by URL. */
export const shared = new Map();

const namespacePrototype = Object.freeze({ __proto__: null, [Symbol.toStringTag]: 'Module' });

// Made by a constructor that names every export, for the same hidden class in every graph:
// a call site that reads `ns.name` then stays as fast with fifty graphs as with one.
function makeNamespace(source, names) {
  const key = names.join('\n');
  if (source.shape?.key !== key) {
    const fields = names.map((name) => `this[${JSON.stringify(name)}]=void 0;`);
    const make = new vm.Script(`(function(){${fields.join('')}})`).runInThisContext();
    make.prototype = namespacePrototype;
    source.shape = { key, make };
  }
  return new source.shape.make();
}

const shapes = new Map();
function builtinShapes(url) {
  let source = shapes.get(url);
  if (source === undefined) shapes.set(url, (source = { shape: null }));
  return source;
}

export class Registry {
  #modules = new Map();
  /** `require.cache`. */
  #cache = { __proto__: null };
  #names;
  #values;
  #stack = [];
  #added = [];
  #generation = generation;
  #nodeModule;
  #main;
  mainURL;

  constructor(owner, globals) {
    this.owner = owner;
    this.#names = Object.keys(globals);
    this.#values = Object.values(globals);
  }

  clear() {
    this.#modules.clear();
    this.#cache = { __proto__: null };
    this.#main = this.#nodeModule = undefined;
  }

  instantiate(source) {
    return source.instantiate(this.#names, this.#values, (specifier, options) =>
      this.importFrom(source, specifier, options),
    );
  }

  // ── import ──────────────────────────────────────────────────────────

  /** The namespace of the module a specifier names. The first one is the graph's main. */
  async import(specifier, parentURL) {
    const url = resolveImport(specifier, parentURL);
    this.mainURL ??= url;
    return this.#importURL(url, undefined, parentURL);
  }

  /** An `import()` in the graph's code. */
  importFrom(source, specifier, options) {
    const { owner } = this;
    if (owner.disposed) {
      // A call from the host fails; the graph's own leftover code stops here.
      const isLeftover = context.getStore()?.owner === owner;
      return isLeftover ? new Promise(() => {}) : Promise.reject(disposedError());
    }
    return (async () => {
      const url = this.#resolve(source, `${specifier}`);
      // The rest of the statement that called comes first, as it does in Node.
      await undefined;
      return this.#importURL(url, checkedType(options?.with?.type), source.url);
    })();
  }

  async #importURL(url, type, parentURL) {
    const module = this.#open(url, type, parentURL);
    try {
      this.#evaluate(module);
    } catch {
      // Kept on the module, below.
    }
    for (const needed of [module.root, module]) {
      while (needed.state === RUNNING) await (needed.promise ?? undefined);
      if (needed.state === FAILED) throw needed.error;
    }
    return module.namespace();
  }

  #resolve(source, specifier) {
    let url = source.imports.get(specifier);
    if (url === undefined) {
      url = resolveImport(specifier, source.url);
      source.imports.set(specifier, url);
    }
    return url;
  }

  /** `import.meta.resolve`, which answers with the URL of a file that isn't there. */
  resolveURL(specifier, parentURL) {
    try {
      return resolveImport(specifier, parentURL);
    } catch (error) {
      if (error.code === 'ERR_MODULE_NOT_FOUND' && error.url !== undefined) return error.url;
      throw error;
    }
  }

  // ── Linking ─────────────────────────────────────────────────────────

  /** The module at `url`, linked with all it imports and not yet run. */
  #open(url, type, parentURL) {
    const known = this.#modules.get(moduleKey(url, type));
    if (known !== undefined) return known;
    this.#added = [];
    try {
      const module = this.#link(url, type, parentURL);
      for (const added of this.#added) if (added instanceof EsModule) added.findImports();
      for (const added of this.#added) added.start();
      for (const added of this.#added) added.bind();
      return module;
    } catch (error) {
      for (const { key } of this.#added) this.#modules.delete(key);
      throw error;
    } finally {
      this.#added = [];
      this.#stack = [];
    }
  }

  #link(url, type, parentURL) {
    const key = moduleKey(url, type);
    const known = this.#modules.get(key);
    if (known !== undefined) return known;
    const module = this.#make(key, url, type, parentURL);
    this.#modules.set(key, module);
    this.#added.push(module);
    if (!(module instanceof EsModule)) return module;

    // Tarjan's algorithm: what is still on the stack below `module` imports it too.
    const stack = this.#stack;
    module.depth = module.low = stack.length;
    stack.push(module);
    const { source } = module;
    for (const { specifier, type } of source.requests) {
      const dep = this.#link(this.#resolve(source, specifier), checkedType(type), url);
      module.deps.push(dep);
      if (dep === module) module.isCyclic = true;
      if (dep.depth >= 0) module.low = Math.min(module.low, dep.low);
      module.isAsync ||= dep.isAsync;
    }
    if (module.low !== module.depth) return module;
    const members = stack.splice(module.depth);
    const isAsync = members.some((member) => member.isAsync);
    for (const member of members) {
      member.root = module;
      member.depth = -1;
      member.isAsync = isAsync;
      if (members.length > 1) member.isCyclic = true;
    }
    return module;
  }

  #make(key, url, type, parentURL) {
    if (url.startsWith('node:')) {
      const module = new ValueModule(this, key, url, null, () => this.#builtin(url));
      module.run();
      return module;
    }
    if (shared.has(url)) {
      const source = { format: 'shared', esDefault: true, shape: null };
      const module = new ValueModule(this, key, url, source, () => shared.get(url));
      module.run();
      return module;
    }
    const source = sourceOf(url, type, parentURL);
    if (source.format === 'module') return new EsModule(this, key, url, source);
    if (source.isUnknown) {
      const [extension] = /\.[^./\\]*$/.exec(source.path) ?? [''];
      throw coded('ERR_UNKNOWN_FILE_EXTENSION', `Unknown file extension "${extension}" for ${source.path}`, TypeError);
    }
    return new ValueModule(this, key, url, source, () => {
      return (this.#cache[source.path] ?? this.#load(source)).exports;
    });
  }

  /**
   * Where each import of an ES module leads. The answer depends on the sources alone, so
   * graphs that run the same ones look it up once between them.
   */
  linksOf(module) {
    const { source } = module;
    const isShared = this.#generation === generation;
    if (isShared && source.links?.generation === generation) {
      return source.links.targets.map((target) => {
        if (target.any !== undefined) return { any: target.any.map((t) => this.#localize(t)) };
        return this.#localize(target);
      });
    }
    const find = (request, name) => {
      const dep = module.deps[request];
      if (name === undefined) return { module: dep, key: NAMESPACE };
      const target = findExport(dep, name);
      if (target === null || target === AMBIGUOUS) {
        throw missingExport(source.requests[request].specifier, name, dep instanceof ValueModule);
      }
      return target;
    };
    for (const { request, importName } of source.exports.values()) if (request !== undefined) find(request, importName);
    let isFixed = true;
    const targets = source.bindings.map(({ request, name }) => {
      const target = find(request, name);
      // What a CommonJS module that has already run exports is this graph's own answer.
      if (target.module instanceof ValueModule && target.module.source !== null) isFixed &&= target.module.state !== DONE;
      return target;
    });
    if (isShared && isFixed) {
      const share = ({ module, key }) => ({ at: module.key, key });
      source.links = {
        generation,
        targets: targets.map((target) => (target.any === undefined ? share(target) : { any: target.any.map(share) })),
      };
    }
    return targets;
  }

  #localize({ at, key }) {
    return { module: this.#modules.get(at), key };
  }

  // ── Evaluation ──────────────────────────────────────────────────────

  // In the order the specification has it: a module after all it imports, and in the same
  // turn unless one of those has a top-level `await`.
  #evaluate(module) {
    if (module.state !== NEW) return;
    module.state = RUNNING;
    const waits = [];
    try {
      for (const dep of module.deps) {
        this.#evaluate(dep);
        const needed = dep.root === module.root ? dep : dep.root;
        if (needed.state === FAILED) throw needed.error;
        if (needed.promise !== null) waits.push(needed.promise);
      }
      if (waits.length === 0) {
        const running = this.#run(module);
        if (running !== undefined) module.promise = running;
        return;
      }
    } catch (error) {
      module.fail(error);
      throw error;
    }
    module.promise = Promise.all(waits).then(() => {
      for (const dep of module.deps) {
        const needed = dep.root === module.root ? dep : dep.root;
        if (needed.state === FAILED) return module.fail(needed.error);
      }
      try {
        return this.#run(module);
      } catch (error) {
        module.fail(error);
      }
    });
  }

  /** Run a module's own code; a promise that never rejects when it doesn't finish at once. */
  #run(module) {
    // What a disposed graph hadn't run yet never runs.
    if (this.owner.disposed) return new Promise(() => {});
    if (module instanceof ValueModule) {
      module.run();
      return undefined;
    }
    const running = module.run();
    if (running === undefined) {
      module.finish();
      return undefined;
    }
    return running.then(
      () => module.finish(),
      (error) => module.fail(error),
    );
  }

  // ── CommonJS ────────────────────────────────────────────────────────

  #builtin(url) {
    if (url === 'node:module') return this.#moduleBuiltin();
    const exports = hostRequire(url);
    if (url === 'node:http' || url === 'node:https') sharePool(exports.globalAgent);
    return exports;
  }

  // `node:module` with a `createRequire` that stays in the graph: bundles call it.
  #moduleBuiltin() {
    if (this.#nodeModule !== undefined) return this.#nodeModule;
    const registry = this;
    const facade = function Module(...args) {
      return Reflect.construct(NodeModule, args, new.target ?? facade);
    };
    facade.prototype = NodeModule.prototype;
    const own = {
      Module: facade,
      createRequire(from) {
        const native = NodeModule.createRequire(from);
        const path = typeof from === 'string' && !from.startsWith('file:') ? from : fileURLToPath(from);
        const module = new NodeModule(path);
        module.filename = path;
        module.paths = NodeModule._nodeModulePaths(dirname(path));
        return registry.#makeRequire(module, new Map(), native);
      },
    };
    // Hooks are the process's, and so is the thread that runs them.
    if (NodeModule.register !== undefined) {
      own.register = (...args) => context.exit(() => NodeModule.register(...args));
    }
    const exports = {};
    for (const name of Object.keys(NodeModule)) exports[name] = NodeModule[name];
    Object.assign(facade, exports, own);
    Object.setPrototypeOf(facade, NodeModule);
    return (this.#nodeModule = facade);
  }

  #makeRequire(module, resolved, native) {
    const registry = this;
    const nodeRequire = () => (native ??= createRequire(module.filename));
    const resolve = (specifier, options) => {
      if (options !== undefined) return resolveRequire(specifier, module.filename, nodeRequire(), options);
      let path = resolved.get(specifier);
      if (path === undefined) {
        path = resolveRequire(specifier, module.filename, nodeRequire());
        resolved.set(specifier, path);
      }
      return path;
    };
    function require(specifier) {
      if (registry.owner.disposed) throw disposedError();
      // Let Node word the error.
      if (typeof specifier !== 'string' || specifier === '') return nodeRequire()(specifier);
      const builtin = builtinURL(specifier);
      if (builtin !== null) return registry.#builtin(builtin);
      const path = resolve(specifier);
      const cached = registry.#cache[path];
      if (cached !== undefined) return cached.exports;
      return registry.#load(sourceOf(pathToFileURL(path).href), module).exports;
    }
    require.resolve = (specifier, options) => {
      if (typeof specifier !== 'string') return nodeRequire().resolve(specifier);
      return builtinURL(specifier) === null ? resolve(specifier, options) : specifier;
    };
    require.resolve.paths = (specifier) => nodeRequire().resolve.paths(specifier);
    require.main = this.#main;
    require.extensions = NodeModule._extensions;
    require.cache = this.#cache;
    return require;
  }

  /** Load a file that isn't in `require.cache` for the first time. */
  #load(source, parent) {
    const { path, url } = source;
    const cache = this.#cache;
    const module = new NodeModule(path, parent);
    module.filename = path;
    if (source.format === 'module') {
      module.exports = this.#requireEsModule(url, parent);
      module.loaded = true;
      cache[path] = module;
      return module;
    }
    cache[path] = module;
    let isLoaded = false;
    try {
      if (source.format === 'addon') module.exports = hostRequire(path);
      else if (source.format === 'json') NodeModule._extensions['.json'](module, path);
      else this.#runCommonJs(source, module);
      isLoaded = true;
    } finally {
      if (!isLoaded) {
        delete cache[path];
        const at = parent?.children.indexOf(module) ?? -1;
        if (at >= 0) parent.children.splice(at, 1);
      }
    }
    module.loaded = true;
    return module;
  }

  #runCommonJs(source, module) {
    const { path, url } = source;
    module.paths = NodeModule._nodeModulePaths(dirname(path));
    if (url === this.mainURL) {
      module.id = '.';
      this.#main = module;
    }
    const require = this.#makeRequire(module, source.requires);
    // The method of Node's own class would load into the host's cache.
    Object.defineProperty(module, 'require', { configurable: true, writable: true, value: require });
    const { exports } = module;
    this.instantiate(source).call(exports, exports, require, module, path, dirname(path));
  }

  #requireEsModule(url, parent) {
    const module = this.#open(url, undefined, parent && pathToFileURL(parent.filename).href);
    const { root } = module;
    if (root.state === RUNNING && root.promise === null) {
      throw coded('ERR_REQUIRE_CYCLE_MODULE', `Cannot require() ES Module ${module.source.path} in a cycle.`);
    }
    if (root.state === RUNNING || (root.state === NEW && root.isAsync)) {
      throw coded(
        'ERR_REQUIRE_ASYNC_MODULE',
        `require() cannot be used on an ES module with a top-level await: ${module.source.path}`,
      );
    }
    this.#evaluate(module);
    if (root.state === FAILED) throw root.error;
    if (module.state === FAILED) throw module.error;
    return module.required;
  }
}

const moduleKey = (url, type) => (type === 'text' ? `text:${url}` : url);

function checkedType(type) {
  if (type === undefined || type === 'json' || type === 'text') return type;
  throw coded('ERR_IMPORT_ATTRIBUTE_UNSUPPORTED', `Import attribute "type" with value "${type}" is not supported`, TypeError);
}
