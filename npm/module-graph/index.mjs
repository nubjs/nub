import './lib/addon.mjs';
import './runtime/floor-builtin.mjs';

import { isAbsolute } from 'node:path';
import { pathToFileURL } from 'node:url';

import { restoreEnvironment } from './lib/addon.mjs';
import { coded, disposedError } from './lib/errors.mjs';
import { context, Owner } from './lib/owner.mjs';
import { Registry, shared } from './lib/registry.mjs';

restoreEnvironment();

const IDENTIFIER = /^[\p{ID_Start}$_][\p{ID_Continue}$\u200c\u200d]*$/u;

const invalid = (name, expected) =>
  coded('ERR_INVALID_ARG_TYPE', `The "${name}" option must be ${expected}`, TypeError);

export class ModuleGraph {
  #owner;
  #modules;
  #parentURL;

  static get current() {
    return context.getStore()?.owner.graph;
  }

  constructor(options = {}) {
    const { parentURL, globals = {}, onError } = options;
    if (globals === null || typeof globals !== 'object') throw invalid('globals', 'an object');
    if (onError !== undefined && typeof onError !== 'function') throw invalid('onError', 'a function');
    for (const name of Object.keys(globals)) {
      if (!IDENTIFIER.test(name)) throw invalid('globals', `keyed by identifiers, and "${name}" isn't one`);
    }
    this.#parentURL = parentURL === undefined ? undefined : toURL(parentURL);
    this.#owner = new Owner(this, onError);
    this.#modules = new Registry(this.#owner, globals);
  }

  import(specifier) {
    const owner = this.#owner;
    if (owner.disposed) return Promise.reject(disposedError());
    const parentURL = this.#parentURL ?? pathToFileURL(`${process.cwd()}/`).href;
    return owner.untilDisposed(owner.run(() => this.#modules.import(toURL(specifier), parentURL)));
  }

  run(fn, ...args) {
    if (this.#owner.disposed) throw disposedError();
    return this.#owner.run(fn, ...args);
  }

  dispose() {
    if (this.#owner.disposed) return;
    this.#owner.dispose();
    this.#modules.clear();
  }

  [Symbol.dispose]() {
    this.dispose();
  }
}

// A graph's code that imports this package makes its graphs inside the one it runs in.
shared.set(import.meta.url, { ModuleGraph });

const toURL = (specifier) => (isAbsolute(`${specifier}`) ? pathToFileURL(`${specifier}`).href : `${specifier}`);
