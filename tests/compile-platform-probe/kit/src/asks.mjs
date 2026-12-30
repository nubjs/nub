// Whether a module is the program, asked in the usual ways by the program and by what it imports.
import "./lib/esm.mjs";
import "./lib/cjs.cjs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { realpathSync } from "node:fs";
const isMain = (at) => fileURLToPath(at) === process.argv[1];
console.log("program\t" + JSON.stringify([
  import.meta.url === pathToFileURL(process.argv[1]).href,
  fileURLToPath(import.meta.url) === realpathSync(process.argv[1]),
  import.meta.filename === process.argv[1],
  import.meta.main,
  (({ url }) => url === pathToFileURL(process.argv[1]).href)(import.meta),
  isMain(import.meta.url),
]));
