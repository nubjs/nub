const { parentPort } = require("node:worker_threads");
parentPort.postMessage(`pool ${require("./shared.cjs").shared}`);
