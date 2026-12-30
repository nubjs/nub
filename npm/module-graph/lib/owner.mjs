// Whose code is running, and what it opened.
//
// AsyncLocalStorage answers the first: the store follows a graph's code through promises,
// timers and socket callbacks. An async_hooks `init` hook answers the second: Node calls
// it for every handle and timer made, and whichever graph's code is running owns it.
//
// `dispose()` closes the raw handle under a socket or a server, not the JavaScript object
// over it, so the graph's own code hears nothing: no 'close', no 'error', no callback.
import { AsyncLocalStorage, createHook } from 'node:async_hooks';
import cluster from 'node:cluster';
import { setMaxListeners } from 'node:events';
import util from 'node:util';
import { Worker } from 'node:worker_threads';

import { disposedError } from './errors.mjs';

/** `{ owner, owns }`; unset in the host's code. */
export const context = new AsyncLocalStorage();

const TIMER = 1;
const HANDLE = 2;
const REQUEST = 3;
const PARSER = 4;
const QUERY = 5;
const LATE = 6;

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
  ELDHISTOGRAM: HANDLE,
  HTTP2SESSION: HANDLE,
  // A file that is the body of an HTTP/2 response.
  STREAMPIPE: HANDLE,
  // Closed because Node 26 ends the process over one that is garbage collected open.
  FILEHANDLE: LATE,
  HTTP2STREAM: LATE,
  // In flight when the graph goes, these would report the closed handle as an error.
  TCPCONNECTWRAP: REQUEST,
  PIPECONNECTWRAP: REQUEST,
  WRITEWRAP: REQUEST,
  SHUTDOWNWRAP: REQUEST,
  UDPSENDWRAP: REQUEST,
  GETADDRINFOREQWRAP: REQUEST,
  GETNAMEINFOREQWRAP: REQUEST,
  FSREQPROMISE: REQUEST,
  QUERYWRAP: QUERY,
  // One for each connection to an HTTP server, and one for each request of a client. Node
  // holds on to a parser, and through it to every handler, until its socket says 'close'.
  HTTPINCOMINGMESSAGE: PARSER,
  HTTPCLIENTREQUEST: PARSER,
};

// Whether V8 keeps the context, as it does from Node 24 on unless Node was started with
// `--no-async-context-frame`. Before that, each async resource carries its own.
const hasFrames = !('_enable' in AsyncLocalStorage.prototype);
// Where Node reports an uncaught error, on the main thread and in a worker.
const REPORTERS = ['node:internal/process/execution', 'node:internal/main/worker_thread'];
/** Whether the code that threw is gone. A native addon or a promise hook can report an error to code that goes on. */
const unwound = () => REPORTERS.includes(util.getCallSites(200).at(-1)?.scriptName);
const kOwner = Symbol('module graph');
/** For timers that no graph's disposal may stop. */
const asHost = (fn) => context.run(undefined, fn);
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
  if (kind === LATE) {
    if (type === 'FILEHANDLE') adoptFile(resource);
    else adoptStream(resource);
    return;
  }
  const scope = context.getStore();
  if (scope === undefined || !scope.owns) return;
  if (kind === QUERY) {
    adoptQuery(resource, scope.owner);
    return;
  }
  if (kind === REQUEST) {
    resource[kOwner] = scope.owner;
    // Node reports an error thrown in the callback of a TLS or HTTP/2 write, like that of a
    // DNS query, only after it has left the context.
    if (type !== 'FSREQPROMISE') intercept(resource, 'oncomplete', claiming);
    return;
  }
  if (kind === TIMER && isShared(resource)) return;
  // Not every resource of such a type is the handle: an agent resets one with a stand-in.
  if (type.endsWith('WRAP') && typeof resource.close !== 'function') return;
  scope.owner.opened(type, resource);
  if (type === 'TCPSERVERWRAP' || type === 'PIPESERVERWRAP') adoptConnections(resource);
  else if (type === 'WORKER') intercept(resource, 'onexit', claiming);
  else if (type === 'HTTPINCOMINGMESSAGE' && !hasFrames) adoptUpgrades(resource.socket.server, scope);
}

/** Put `wrap(listener)` in place of a function that Node has set on a handle, or is about to. */
function intercept(handle, name, wrap) {
  if (typeof handle[name] === 'function') {
    handle[name] = wrap(handle[name]);
    return;
  }
  let current;
  Object.defineProperty(handle, name, {
    configurable: true,
    enumerable: true,
    get: () => current,
    set(listener) {
      current = typeof listener === 'function' ? wrap(listener) : listener;
    },
  });
}

// Node makes the connections a server accepts outside of any context, and so their
// callbacks run without one. Resetting such a handle inside the server's context puts them
// in it, and calls the hook above with the handle again.
function adoptConnections(server, inContext = (accept) => accept()) {
  intercept(server, 'onconnection', (listener) => function (error, connection) {
    inContext(() => {
      connection?.asyncReset(connection);
      Reflect.apply(listener, this, arguments);
    });
  });
}

// An upgrade ends the connection's parser first, and the context that it carried goes too.
function adoptUpgrades(server, scope) {
  if (server === undefined || Object.hasOwn(server, kOwner)) return;
  const { emit } = server;
  Object.defineProperty(server, kOwner, { value: scope.owner });
  Object.defineProperty(server, 'emit', {
    configurable: true,
    writable: true,
    value: function (event) {
      if (event !== 'upgrade' && event !== 'connect') return Reflect.apply(emit, this, arguments);
      return context.run(scope, () => Reflect.apply(claiming(emit), this, arguments));
    },
  });
}

// A DNS query isn't among the active requests, so it is silenced here.
function adoptQuery(query, owner) {
  intercept(query, 'oncomplete', (listener) => {
    const complete = claiming(listener);
    return function () {
      if (!owner.disposed) Reflect.apply(complete, this, arguments);
    };
  });
}

// A stream that an HTTP/2 client opens is made like an accepted connection. Node sets its
// `owner` in the session's context.
function adoptStream(stream) {
  Object.defineProperty(stream, 'owner', {
    configurable: true,
    set(value) {
      if (context.getStore()?.owns) stream.asyncReset(stream);
      Object.defineProperty(stream, 'owner', { configurable: true, enumerable: true, writable: true, value });
    },
  });
}

// Node makes a file's handle outside of any context too, and the first to ask it for its
// number is whoever opened the file.
function adoptFile(file) {
  Object.defineProperty(file, 'fd', {
    configurable: true,
    get() {
      delete file.fd;
      const scope = context.getStore();
      if (scope?.owns) scope.owner.opened('FILEHANDLE', file);
      return file.fd;
    },
  });
}

// A cluster worker listens on a handle of the primary's. That comes in a message, as does
// every connection when the primary hands them out, and a message has no context.
function adoptClusterServers() {
  const { _getServer } = cluster;
  cluster._getServer = function (server, options, listen) {
    const scope = context.getStore();
    if (scope === undefined || !scope.owns) return Reflect.apply(_getServer, this, arguments);
    const inContext = AsyncLocalStorage.snapshot();
    const adopt = (error, handle) => {
      if (handle) {
        // A real handle, or an object of the cluster module's that stands for one.
        if (handle.asyncReset) handle.asyncReset(handle);
        else scope.owner.opened('TCPSERVERWRAP', handle);
        adoptConnections(handle, inContext);
      }
      listen(error, handle);
    };
    return Reflect.apply(_getServer, this, [server, options, (...reply) => inContext(adopt, ...reply)]);
  };
}

/** The connection's own handle, which TLS has one of its own over. */
function handleUnder(handle) {
  while (handle?._parent) handle = handle._parent;
  return handle;
}

// What Node does when a socket closes. Not before the stack has unwound, as the parser may
// be on it: a request handler can dispose of its own graph.
function freeParser(holder) {
  const { parser } = holder;
  setImmediate(() => {
    if (holder.parser !== parser) return;
    const { socket } = parser;
    holder.parser = null;
    if (socket) socket.parser = null;
    parser.remove();
    parser.close();
  });
}

/** Give up a request and its connection, without a word to whoever made it. */
function drop(request) {
  if (request === undefined) return;
  for (const emitter of [request, request.res]) {
    emitter?.removeAllListeners();
    emitter?.on('error', noop);
  }
  request.socket.destroy();
  freeParser(request);
}

/** The object of Node's that a handle works for, and the key it has the handle under. */
function linkTo(handle) {
  for (const symbol of Object.getOwnPropertySymbols(handle)) {
    const user = handle[symbol];
    if (user === null || typeof user !== 'object') continue;
    const key = Object.getOwnPropertySymbols(user).find((key) => user[key] === handle);
    if (key !== undefined) return { user, key };
  }
  return undefined;
}

function isOver(type, resource) {
  if (KINDS[type] === TIMER) return resource._destroyed;
  if (KINDS[type] === PARSER) return !(resource.req ?? resource.socket).parser;
  if (type === 'LISTENER') return !resource.emitter.listeners(resource.event).includes(resource.listener);
  if (type === 'WORKER') return resource.messagePort === undefined;
  if (type === 'FILEHANDLE') return resource.fd < 0;
  if (type === 'HTTP2SESSION') return linkTo(resource) === undefined;
  if (type === 'STREAMPIPE') return resource.isClosed();
  // `false` for a handle that is open and unref'd, nothing once it has closed.
  if (type !== 'MESSAGEPORT') return resource.hasRef !== undefined && resource.hasRef() === undefined;
  // A port says `false` either way, but a closed one can't be ref'd again.
  if (resource.hasRef()) return false;
  resource.ref();
  const isOpen = resource.hasRef();
  resource.unref();
  return !isOpen;
}

// The timer behind `AbortSignal.timeout()`. Node keeps such a signal alive, with whoever
// listens to it, until this runs.
const isAbortTimer = (callback) => String(callback).includes('gcPersistentSignals');

/** Let Node finish with something, while the event that this ends in reaches nobody. */
function quietly(prototype, method, finish, instead = noop) {
  const own = Object.getOwnPropertyDescriptor(prototype, method);
  Object.defineProperty(prototype, method, { configurable: true, writable: true, value: instead });
  try {
    finish();
  } finally {
    if (own === undefined) delete prototype[method];
    else Object.defineProperty(prototype, method, own);
  }
}

function close(type, resource) {
  switch (type) {
    case 'Timeout': {
      const { _onTimeout: callback } = resource;
      clearTimeout(resource);
      if (isAbortTimer(callback)) quietly(EventTarget.prototype, 'dispatchEvent', callback);
      break;
    }
    case 'Immediate':
      clearImmediate(resource);
      break;
    case 'WORKER': {
      const { onexit } = resource;
      resource.onexit = (...args) => {
        quietly(Worker.prototype, 'emit', () => onexit(...args), function () {
          // Its output is piped to the process's own, which would hold on to it.
          for (const output of [this.stdout, this.stderr]) output.unpipe().removeAllListeners();
        });
      };
      resource.stopThread();
      break;
    }
    case 'LISTENER':
      resource.emitter.removeListener(resource.event, resource.listener);
      break;
    case 'FILEHANDLE':
      if (resource.fd < 0) break;
      // Node aborts the process over one that is closed while an HTTP/2 response is made of it.
      resource.readStop();
      resource.close().catch(noop);
      break;
    case 'HTTP2SESSION': {
      // It keeps its streams alive, and they keep it, until nothing leads to its handle.
      const link = linkTo(resource);
      if (link !== undefined) link.user[link.key] = undefined;
      break;
    }
    case 'STREAMPIPE':
      // Node crashes if both ends are garbage collected before this.
      resource.unpipe();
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
  if (cluster.isWorker) adoptClusterServers();

  // Signals, 'exit' and the like. Left there, they would keep the whole app in memory.
  process.on('newListener', function (event, listener) {
    const scope = context.getStore();
    if (scope?.owns) scope.owner.opened('LISTENER', { emitter: this, event, listener });
  });

  const { emit } = process;
  Object.defineProperty(process, 'emit', {
    configurable: true,
    writable: true,
    value: function (event, ...args) {
      if (event !== 'uncaughtException' && event !== 'unhandledRejection') {
        return Reflect.apply(emit, this, [event, ...args]);
      }
      const kind = typeof args[1] === 'string' ? args[1] : event;
      try {
        return claim(args[0], kind) || Reflect.apply(emit, this, [event, ...args]);
      } finally {
        // After an error in a `process.nextTick` callback, V8 keeps its context, and would give
        // it to the next connection that anybody's server accepts.
        if (hasFrames && kind === args[1] && unwound()) context.enterWith(undefined);
      }
    },
  });

  const { queueMicrotask: nativeQueueMicrotask, fetch: nativeFetch } = globalThis;
  // Where resources carry the context, an error thrown in a microtask arrives without it.
  if (!hasFrames) {
    globalThis.queueMicrotask = function queueMicrotask(callback) {
      if (typeof callback !== 'function' || context.getStore() === undefined) return nativeQueueMicrotask(callback);
      nativeQueueMicrotask(claiming(callback));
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

/** `callback` with its uncaught errors given to their graph on the spot. */
function claiming(callback) {
  return function () {
    try {
      return Reflect.apply(callback, this, arguments);
    } catch (error) {
      if (!claim(error, 'uncaughtException')) throw error;
    }
  };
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
    const connect = () => {
      const socket = Reflect.apply(createConnection, this, args);
      // An upgraded connection leaves the pool for good, to whoever asked for it.
      socket?.once('agentRemove', () => context.getStore()?.owner.adopt(socket));
      return socket;
    };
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
      if (type === 'FILEHANDLE') asHost(() => this.#closeFiles([resource]));
      else queueMicrotask(() => (KINDS[type] === PARSER ? drop(resource.req) : close(type, resource)));
      return;
    }
    if (this.#opened.size >= this.#sweepAt) {
      for (const [resource, type] of this.#opened) {
        if (isOver(type, resource)) this.#opened.delete(resource);
      }
      this.#sweepAt = Math.max(64, this.#opened.size * 2);
    }
    this.#opened.set(resource, type);
  }

  /** Own a connection of the pool's, and the timer it has. */
  adopt(socket) {
    this.opened('TCPWRAP', handleUnder(socket._handle));
    if (socket.timeout) this.run(() => socket.setTimeout(socket.timeout));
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

  #hangUp({ req, socket }) {
    if (this.#opened.has(handleUnder((req?.socket ?? socket)._handle))) freeParser(req ?? socket);
    // Its connection is one of `http.globalAgent`, and of no use to anybody else before the
    // response is in. A connection that somebody handed to the graph's server stays theirs.
    else drop(req);
  }

  #requests() {
    return process._getActiveRequests().filter((request) => request[kOwner] === this);
  }

  // Not while anything is read or written: what is still waiting its turn has just the file's
  // number, which is anybody's once the file is closed.
  #closeFiles(files, delay = 10) {
    if (files.length === 0) return;
    setTimeout(() => {
      if (this.#requests().length > 0) this.#closeFiles(files, delay * 2);
      else for (const file of files) close('FILEHANDLE', file);
    }, delay);
  }

  dispose() {
    this.disposed = true;
    this.parent?.#children.delete(this);
    asHost(() => {
      for (const child of this.#children) child.graph.dispose();
      for (const request of this.#requests()) {
        // Node's shared connections still need to hear of theirs.
        if (!request.handle || this.#opened.has(handleUnder(request.handle))) request.oncomplete = noop;
      }
      const files = [];
      for (const [resource, type] of this.#opened) {
        if (type === 'FILEHANDLE') files.push(resource);
        else if (KINDS[type] !== PARSER) close(type, resource);
        else if (!isOver(type, resource)) this.#hangUp(resource);
      }
      this.#closeFiles(files);
      this.#opened.clear();
      this.abort?.abort();
    });
    for (const reject of this.#imports) reject(disposedError());
    this.#imports.clear();
  }
}
