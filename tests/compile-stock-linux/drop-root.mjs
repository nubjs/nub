// Loads a chunk, starts a worker and forks, each only after it gave up root's rights.
import { fork } from "node:child_process";
import { Worker } from "node:worker_threads";

if (process.argv[2] === "forked") {
  process.send("fork ran");
  process.disconnect();
} else {
  process.setgid(1234);
  process.setuid(1234);
  const { chunk } = await import("./late.mjs");
  const says = (source) =>
    new Promise((resolve) => source.on("message", resolve).on("error", resolve));
  const worker = await says(new Worker(new URL("./worker.mjs", import.meta.url)));
  const forked = await says(fork(process.argv[1], ["forked"]));
  console.log([chunk, worker, forked].join(", "));
}
