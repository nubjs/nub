// An enum, so this file runs only under Nub's transpiler.
enum Tag {
  Report = "report",
}

// Nub's preload by name, or the launch file that loads it and then the user's.
const preloads = (process.env.NODE_OPTIONS ?? "").match(/[\\/]preload(-chain\.runtime-[\w.]+)?\.[cm]js/g) ?? [];
const user = (globalThis as { userPreloads?: number }).userPreloads ?? 0;
console.error(`${Tag.Report}:${process.version} nub-preloads=${preloads.length} user-preloads=${user}`);
