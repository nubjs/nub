import { Worker } from "node:worker_threads";

function run(n: number): Promise<number> {
  return new Promise((resolve, reject) => {
    const worker = new Worker(new URL("./worker.ts", import.meta.url), { workerData: { n } });
    worker.once("message", resolve);
    worker.once("error", reject);
  });
}

const results = await Promise.all([10, 20, 25].map(run));
console.log(results.join(" "));
