// A program that finds its own files from its own folder, in each spelling an ES module has
// for that. Each has to be in the artifact where the program looks, for the entry and for
// a module in another folder alike, and every way to ask where a module is has to give the
// same answer. This program also asks whether it is the one that was started, which
// corrects where its modules say they are.
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path, { dirname, join as j } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { deep, places } from "./lib/deep/read.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const pages = j(here, "data", "pages");
const read = (file) => readFileSync(file, "utf8").trim();
const isMain = (url) => url === pathToFileURL(process.argv[1]).href;

const files = { plain: { path: "./data/plain.txt" }, page: { path: "./data/pages/one.txt" } };
const name = process.argv[2] ?? "one";
const publicDir = j(here, "public");
const out = {
  literal: read(path.join(import.meta.dirname, "data/plain.txt")),
  template: read(`${here}/data/plain.txt`),
  concatenated: read(here + "/data/plain.txt"),
  computed: read(j(pages, `${name}.txt`)),
  fromList: read(path.resolve(here, files[process.argv[3] ?? "plain"].path)),
  listed: readdirSync(pages).sort(),
  url: readdirSync(new URL("./data/pages/", import.meta.url)).sort(),
  served: existsSync(publicDir) && readdirSync(publicDir),
  missing: existsSync(j(here, "not-there")),
  main: isMain(import.meta.url),
  deep: deep(name),
  places: [
    new Set([
      import.meta.dirname,
      here,
      dirname(import.meta.filename),
      dirname(fileURLToPath(new URL("./x", import.meta.url))),
    ]).size,
    places(isMain),
    path.relative(here, places().folder).replaceAll("\\", "/"),
  ],
};
console.log(JSON.stringify(out));
