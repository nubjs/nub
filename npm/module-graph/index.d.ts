export interface ModuleGraphOptions {
  /**
   * What the relative specifiers passed to `import()` are relative to, usually
   * `import.meta.url`. The working directory if left out.
   */
  parentURL?: string | URL;
  /**
   * Values this graph's modules see in place of the global variables of the same names.
   * `globalThis` itself is shared, so `globalThis.name` is still the real one.
   */
  globals?: Record<string, unknown>;
  /**
   * Called with each error this graph's code doesn't catch. Without it, they go to the
   * graph this one was made in, or are the process's.
   */
  onError?: (error: unknown, kind: "uncaughtException" | "unhandledRejection") => void;
}

/**
 * One instance of an app: every module it loads has state of its own, and shares its
 * compiled code with every other graph that loads the same file.
 *
 * This is not a security boundary: a graph's code can reach everything in the process.
 */
export class ModuleGraph {
  constructor(options?: ModuleGraphOptions);

  /** The graph whose code is running, if any. */
  static readonly current: ModuleGraph | undefined;

  /**
   * Import a module in this graph. The first one is the graph's main module, for
   * `import.meta.main` and `require.main`.
   */
  import<Namespace = any>(specifier: string | URL): Promise<Namespace>;

  /**
   * Call `fn` as this graph's code: the graph owns the timers, servers, sockets, workers
   * and processes it opens, and gets the errors it doesn't catch.
   */
  run<Args extends unknown[], Result>(fn: (...args: Args) => Result, ...args: Args): Result;

  /**
   * Close everything this graph opened, without calling any of its handlers. Functions it
   * exported still work.
   */
  dispose(): void;

  [Symbol.dispose](): void;
}
