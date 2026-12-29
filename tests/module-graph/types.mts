// Compiled with `tsc --noEmit` by run.mjs, never run.
import { ModuleGraph, type ModuleGraphOptions } from 'node-module-graph';

const options: ModuleGraphOptions = {
  parentURL: import.meta.url,
  globals: { process: Object.create(process, { env: { value: {} } }) },
  onError(error, kind) {
    const known: 'uncaughtException' | 'unhandledRejection' = kind;
    // @ts-expect-error: anything can be thrown
    error.message;
  },
};

interface App {
  handle(path: string, attempt: number): Promise<string>;
}

using graph = new ModuleGraph(options);
new ModuleGraph({ parentURL: new URL(import.meta.url) });
new ModuleGraph();
// @ts-expect-error: no such option
new ModuleGraph({ global: {} });

const app = await graph.import<App>('./app.ts');
const anything = await graph.import(new URL('./app.ts', import.meta.url));
anything.whatever();

const reply: string = await graph.run(() => app.handle('/', 1));
const alsoReply: string = await graph.run(app.handle, '/', 1);
// @ts-expect-error: `handle` takes a number second
graph.run(app.handle, '/', '1');

const current: ModuleGraph | undefined = ModuleGraph.current;
// @ts-expect-error: read-only
ModuleGraph.current = graph;
graph.dispose();
