# node-module-graph

Run many separate instances of an app in one Node.js process:

```ts
import { ModuleGraph } from "node-module-graph";

const acme = new ModuleGraph({ parentURL: import.meta.url });
const globex = new ModuleGraph({ parentURL: import.meta.url });

const a = await acme.import("./app.ts");
const b = await globex.import("./app.ts"); // fresh module state, nothing compiled again

await acme.run(() => a.start(3000));
await globex.run(() => b.start(3001));

acme.dispose(); // closes the servers, sockets, and timers acme opened
```

Each instance has its own copy of every module's state. They all share the compiled code, so another instance is cheap. These are the costs for an app that uses Express, React, Zod, Lodash, and date-fns:

| One more instance | Memory | Time to start |
| --- | --- | --- |
| Process | 70 MB | 430 ms |
| `ModuleGraph` | 3 MB | 18 ms |

## Installation

```sh
npm install node-module-graph
```

It works on Node 18.19 and later, with no flags. TypeScript and JSX files run without a build step. Start Node with `--enable-source-maps` to see their own line numbers in stack traces.

## Usage

### Importing an app

Pass `.import()` anything you would pass to `import()`:

```ts
const graph = new ModuleGraph({ parentURL: import.meta.url });

const app = await graph.import("./app.ts");
const { z } = await graph.import("zod");
```

The first module you import is the main one, where `import.meta.main` is `true`. Without `parentURL`, relative paths start from the working directory.

### Replacing globals

Give each instance its own version of a global variable:

```ts
const graph = new ModuleGraph({
  parentURL: import.meta.url,
  globals: {
    process: Object.create(process, { env: { value: tenant.env } }),
    console: tenant.logger,
  },
});
```

Every module in the graph sees these, including packages. `globalThis` is still shared, and so is anything imported from `node:process`.

### Calling into an app

Use `.run()` to call an app's functions:

```ts
server.on("request", (req, res) => {
  graph.run(() => app.handle(req, res));
});
```

The graph then owns what the call opens, and gets its uncaught errors. A function called without `.run()` works too, but what it opens stays open after `.dispose()`.

### Handling errors

Pass `onError` to keep one instance's uncaught errors from ending the process:

```ts
const graph = new ModuleGraph({
  parentURL: import.meta.url,
  onError(error, kind) {
    log.error({ tenant: "acme", kind, error }); // "uncaughtException" | "unhandledRejection"
  },
});
```

An error thrown while a module loads rejects `.import()` instead, and one thrown inside `.run()` is thrown to its caller.

### Disposing

Call `.dispose()` to close everything the instance opened:

```ts
graph.dispose();
```

A graph can also be disposed at the end of a block:

```ts
using graph = new ModuleGraph({ parentURL: import.meta.url });
```

The app isn't told, and none of its `close`, `exit`, or `error` handlers run. If it has a shutdown function, call that first.

Functions you got from the app still work, but `.import()` and `.run()` fail with `ERR_INVALID_STATE`. This is what gets closed:

| Closed by `.dispose()` | Left alone |
| --- | --- |
| Timers | Files opened with `node:fs`, except for `FileHandle`s |
| Servers, sockets, and WebSockets | Idle `node:http` and `fetch` connections, which Node shares |
| `node:http` and `fetch` requests | Sockets your own server accepted and passed to the app |
| Child processes and workers | Listeners on objects of yours, or on `process.stdout` |
| `FileHandle`s and `fs.watch()` watchers | `fs.watchFile()` |
| Listeners on `process` | |
| Graphs the app made | |

### Finding the current graph

Code that runs in several graphs can ask which one it is in:

```ts
ModuleGraph.current; // => ModuleGraph | undefined
```

## Limitations

> [!WARNING]
> A graph isn't a sandbox. Its code can reach everything in the process, so don't run code you don't trust in one.

### Shared state

`globalThis`, built-in modules, and native addons are the same in every graph. An app that patches `Array.prototype` patches it for all of them. Some packages keep their state on `globalThis` too, like Sentry and OpenTelemetry.

### Call speed

All instances run the same optimized code. V8 optimizes less when many instances create their own classes, and code that is mostly class methods ran about seven times slower with 40 instances. The app in the table above took twice as long per call.

A bare `node:http` server also answers about 5% fewer requests per second in a graph on Node 26, and 17% fewer on Node 22.

### ES modules

Modules behave as they do in Node, except for a few rare cases:

- An import that is read before its module has run is `undefined`, where Node throws a `ReferenceError`.
- Assigning to an import doesn't throw.
- `import source`, `import defer`, and WebAssembly modules aren't supported.
- The `load` hooks of other loaders don't apply.
