// A script that is started by a path runs with what it imports, for a worker and a forked
// process, from an ES module and from CommonJS.
import { fork } from "node:child_process";
import path, { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import commonjs from "./lib/start.cjs";

const here = dirname(fileURLToPath(import.meta.url));
const once = (child) => new Promise((resolve, reject) => child.once("message", resolve).once("error", reject));

const script = new URL("./lib/worker.mjs", import.meta.url);
const workers = [new Worker(join(import.meta.dirname, "lib/worker.mjs")), new Worker(script), commonjs.worker()];
const children = [fork(path.resolve(here, "lib", "child.mjs")), fork(join(here, "lib/alone.cjs")), commonjs.child()];
const said = await Promise.all([...workers, ...children].map(once));
for (const child of children) child.disconnect();
await Promise.all(workers.map((worker) => worker.terminate()));
console.log(JSON.stringify(said));
