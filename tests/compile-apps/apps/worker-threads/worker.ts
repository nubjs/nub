import { parentPort, workerData } from "node:worker_threads";
import { fib } from "./fib.ts";

const { n } = workerData as { n: number };
parentPort!.postMessage(fib(n));
