import { readFileSync } from "node:fs";

const file = new URL("./secret.txt", import.meta.url);
export const deep = readFileSync(file, "utf8").trim();
