import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const read = (file) => readFileSync(file, "utf8").trim();

export const deep = (name) => [
  read(join(here, "beside.txt")),
  read(join(import.meta.dirname, "..", "..", "data/plain.txt")),
  read(join(here, "words", name + ".txt")),
  read(new URL(`./words/${name}.txt`, import.meta.url)),
  readdirSync(new URL("../../data/pages/", import.meta.url)).sort(),
  // The bundle puts this one beside its chunks and points the URL there.
  read(new URL("./embedded.txt", import.meta.url)),
];

export const places = (isMain) => {
  const all = [
    import.meta.dirname,
    here,
    dirname(import.meta.filename),
    dirname(fileURLToPath(new URL("./x", import.meta.url))),
  ];
  if (!isMain) return { folder: here };
  return { answers: new Set(all).size, main: isMain(import.meta.url) };
};
