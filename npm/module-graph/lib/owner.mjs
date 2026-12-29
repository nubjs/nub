// Whose code is running, and what it opened.
//
// AsyncLocalStorage answers the first: the store follows a graph's code through promises,
// timers and socket callbacks. An async_hooks `init` hook answers the second: Node calls
// it for every handle and timer made, and whichever graph's code is running owns it.
//
// `dispose()` closes the raw handle under a socket or a server, not the JavaScript object
// over it, so the graph's own code hears nothing: no 'close', no 'error', no callback.
import { AsyncLocalStorage, createHook } from 'node:async_hooks';
import { setMaxListeners } from 'node:events';

import { disposedError } from './errors.mjs';

/** `{ owner, owns }`; unset in the host's code. */
export const context = new AsyncLocalStorage();

const TIMER = 1;
const HANDLE = 2;
const REQUEST = 3;

// Left out on purpose, as closing one would take it from everybody: SIGNALWRAP and
// STATWATCHER, which Node shares between all listeners of a signal or a watched file, and
// TTYWRAP, which is the terminal. TLSWRAP closes with the socket under it.
const KINDS = {
  __proto__: null,
  Timeout: TIMER,
  Immediate: TIMER,
  TCPWRAP: HANDLE,
  TCPSERVERWRAP: HANDLE,
  PIPEWRAP: HANDLE,
  PIPESERVERWRAP: HANDLE,
  UDPWRAP: HANDLE,
  FSEVENTWRAP: HANDLE,
  MESSAGEPORT: HANDLE,
  PROCESSWRAP: HANDLE,
  WORKER: HANDLE,
  // In flight when the graph goes, these would report the closed handle as an error.
  TCPCONNECTWRAP: REQUEST,
  PIPECONNECTWRAP: REQUEST,
  WRITEWRAP: REQUEST,
  SHUTDOWNWRAP: REQUEST,
  UDPSENDWRAP: REQUEST,
  GETADDRINFOREQWRAP: REQUEST,
  GETNAMEINFOREQWRAP: REQUEST,
};

const kOwner = Symbol('module graph');
const noop = () => {};

// Timers Node makes once and keeps for the whole process, whoever ran first: the clock
// behind every `fetch` timeout, and the reset of the HTTP `Date` header it caches.
const SHARED_TIMERS = new Set(['onTick', 'onTimeout', 'resetCache']);

function isShared(timer) {
  if (!SHARED_TIMERS.has(timer._onTimeout?.name)) return false;
  const { stackTraceLimit } = Error;
  Error.stackTraceLimit = 10;
  const { stack } = new Error();
  Error.stackTraceLimit = stackTraceLimit;
  return /node:internal\/(?:deps\/undici|http)\b/.test(String(stack));
}

function init(id, type, trigger, resource) {
  const kind = KINDS[type];
  if (kind === undefined) return;
  const scope = context.getStore();
  if (scope === undefined || !scope.owns) return;
  if (kind === REQUEST) {
    resource[kOwner] = scope.owner;
    return;
  }
  if (kind === TIMER ? isShared(resource) : typeof (resource.close ?? resource.stopThread) !== 'function') return;
  scope.owner.opened(type, resource);
  if (type === 'TCPSERVERWRAP' || type === 'PIPESERVERWRAP') adoptConnections(resource);
}

// Node makes the connections a server accepts outside of any context, and so their
// callbacks run without one. Resetting such a handle inside the server's context puts them
// in it, and calls the hook above with the handle again.
function adoptConnections(server) {
  let onconnection;
  Object.defineProperty(server, 'onconnection', {
    configurable: true,
    enumerable: true,
    get: () => onconnection,
    set(listener) {
      onconnection = function (error, connection) {
        connection?.asyncReset(connection);
        return Reflect.apply(listener, this, arguments);
      };
    },
  });
}

function isOver(type, resource) {
  if (KINDS[type] === TIMER) return resource._destroyed;
  if (type === 'WORKER') return resource.messagePort === undefined;
  // `false` for a handle that is open and unref'd, nothing once it has closed.
  if (type !== 'MESSAGEPORT') return resource.hasRef() === undefined;
  // A port says `false` either way, but a closed one can't be ref'd again.
  if (resource.hasRef()) return false;
  resource.ref();
  const isOpen = resource.hasRef();
  resource.unref();
  return !isOpen;
}

function close(type, resource) {
  switch (type) {
    case 'Timeout':
      clearTimeout(resource);
      break;
    case 'Immediate':
      clearImmediate(resource);
      break;
    case 'WORKER':
      resource.onexit = noop;
      resource.stopThread();
      break;
    case 'PROCESSWRAP':
      // Closed once it has exited, or the child would stay a zombie.
      resource.onexit = () => resource.close();
      resource.kill(9);
      resource.unref();
      break;
    case 'MESSAGEPORT':
      resource.removeAllListeners?.('close');
      resource.close();
      break;
    default:
      // The process's own stdin, stdout and stderr, opened by whoever used them first.
      if (!(resource.fd >= 0 && resource.fd <= 2)) resource.close();
  }
}

let installed = false;

function install() {
  if (installed) return;
  installed = true;
  // Node 18 clones through one channel, which it makes on the first call.
  structuredClone(null);
  createHook({ trackPromises: false, init }).enable();

  const { emit } = process;
  Object.defineProperty(process, 'emit', {
    configurable: true,
    writable: true,
    value: function (event, ...args) {
      if (event === 'uncaughtException' || event === 'unhandledRejection') {
        if (claim(args[0], typeof args[1] === 'string' ? args[1] : event)) return true;
      }
      return Reflect.apply(emit, this, [event, ...args]);
    },
  });

  const { queueMicrotask: nativeQueueMicrotask, fetch: nativeFetch } = globalThis;
  // Below Node 24 an error thrown in a microtask arrives without its context, so it is
  // caught in there.
  if (parseInt(process.versions.node) < 24) {
    globalThis.queueMicrotask = function queueMicrotask(callback) {
      if (typeof callback !== 'function' || context.getStore() === undefined) return nativeQueueMicrotask(callback);
      nativeQueueMicrotask(() => {
        try {
          callback();
        } catch (error) {
          if (!claim(error, 'uncaughtException')) throw error;
        }
      });
    };
  }
  if (typeof nativeFetch === 'function') {
    globalThis.fetch = function fetch(input, init = undefined) {
      const owner = context.getStore()?.owner;
      return owner ? owner.fetch(nativeFetch, input, init) : Reflect.apply(nativeFetch, this, arguments);
    };
  }
}

// Give an uncaught error to the graph it happened in, or to one that graph was made in.
function claim(error, kind) {
  let owner = context.getStore()?.owner;
  if (owner === undefined) return false;
  // Its own `dispose()` cut off a response it was reading.
  if (owner.disposed && error !== undefined && error === owner.abort?.signal.reason) return true;
  while (owner !== undefined && owner.onError === undefined) owner = owner.parent;
  if (owner === undefined) return false;
  owner.outside(() => {
    try {
      owner.onError(error, kind);
    } catch (escaped) {
      process.nextTick(() => {
        throw escaped;
      });
    }
  });
  return true;
}

const pooled = new WeakSet();

/**
 * `http.globalAgent` keeps its sockets for whoever asks next, so none of them is a
 * graph's. The request and its callbacks still are.
 */
export function sharePool(agent) {
  if (pooled.has(agent)) return;
  pooled.add(agent);
  const { createConnection } = agent;
  agent.createConnection = function (...args) {
    const owner = context.getStore()?.owner;
    const connect = () => Reflect.apply(createConnection, this, args);
    return owner ? context.run(owner.unowned, connect) : connect();
  };
}

export class Owner {
  disposed = false;
  abort;
  parent = context.getStore()?.owner;
  outside = AsyncLocalStorage.snapshot();
  #scope = { owner: this, owns: true };
  unowned = { owner: this, owns: false };
  #opened = new Map();
  #sweepAt = 64;
  #children = new Set();
  #imports = new Set();

  constructor(graph, onError) {
    install();
    this.graph = graph;
    this.onError = onError;
    if (this.parent?.disposed) this.disposed = true;
    else this.parent?.#children.add(this);
  }

  run(fn, ...args) {
    return context.run(this.#scope, fn, ...args);
  }

  /** What `promise` gives, or a rejection as soon as the graph is disposed. */
  untilDisposed(promise) {
    return new Promise((resolve, reject) => {
      this.#imports.add(reject);
      const settle = (how) => (value) => {
        this.#imports.delete(reject);
        how(value);
      };
      promise.then(settle(resolve), settle(reject));
    });
  }

  opened(type, resource) {
    // Whatever its leftover code opens closes again, once the call that made it is done.
    if (this.disposed) {
      queueMicrotask(() => close(type, resource));
      return;
    }
    this.#opened.set(resource, type);
    if (this.#opened.size < this.#sweepAt) return;
    for (const [resource, type] of this.#opened) {
      if (isOver(type, resource)) this.#opened.delete(resource);
    }
    this.#sweepAt = Math.max(64, this.#opened.size * 2);
  }

  // Node's `fetch` pools connections for the whole process. So the graph owns its
  // requests, which its disposal aborts, and nobody owns the sockets they ran on.
  fetch(fetch, input, init) {
    if (this.disposed) return new Promise(noop);
    if (this.abort === undefined) {
      this.abort = new AbortController();
      setMaxListeners(0, this.abort.signal);
    }
    return new Promise((resolve, reject) => {
      let { signal } = this.abort;
      const own = init?.signal !== undefined ? init.signal : input?.signal;
      if (own) signal = AbortSignal.any([own, signal]);
      const options = { __proto__: init ?? null, signal };
      const settle = (how) => (value) => {
        if (!this.disposed) how(value);
      };
      context.run(this.unowned, fetch, input, options).then(settle(resolve), settle(reject));
    });
  }

  dispose() {
    this.disposed = true;
    this.parent?.#children.delete(this);
    this.outside(() => {
      for (const child of this.#children) child.graph.dispose();
      for (const request of process._getActiveRequests()) {
        if (request[kOwner] === this) request.oncomplete = noop;
      }
      for (const [resource, type] of this.#opened) close(type, resource);
      this.#opened.clear();
      this.abort?.abort();
    });
    for (const reject of this.#imports) reject(disposedError());
    this.#imports.clear();
  }
}
