import { readFileSync } from "node:fs";
import { join } from "node:path";
import { parentPort } from "node:worker_threads";
import { shared } from "./shared.mjs";

parentPort.postMessage(`worker ${shared} ${readFileSync(join(import.meta.dirname, "words.txt"), "utf8").trim()}`);
