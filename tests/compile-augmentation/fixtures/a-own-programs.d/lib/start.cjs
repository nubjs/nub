"use strict";
const { fork } = require("node:child_process");
const path = require("node:path");
const { Worker } = require("node:worker_threads");

exports.worker = () => new Worker(path.join(__dirname, "pool.cjs"));
exports.child = () => fork(path.join(__dirname, "job.cjs"));
