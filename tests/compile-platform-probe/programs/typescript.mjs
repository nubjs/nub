// A tool with the TypeScript compiler in it.
import ts from "typescript";

console.log(ts.version, ts.transpile("const a: number = 1"));
