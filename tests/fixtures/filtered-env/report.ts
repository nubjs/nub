// An enum, so this file runs only under Nub's transpiler.
enum Tag {
  Report = "report",
}

const { LABEL, NODE_OPTIONS = "" } = process.env;
const { preloads = [] } = globalThis as { preloads?: string[] };
// A consumer that re-parses NODE_OPTIONS keeps one value per flag name.
const count = (flag: string) => NODE_OPTIONS.split(flag).length - 1;
const single = count("--require") <= 1 && count("--import") <= 1;
console.log(`${Tag.Report} ${LABEL} ${process.version} ${preloads} ${single ? "single" : NODE_OPTIONS}`);
