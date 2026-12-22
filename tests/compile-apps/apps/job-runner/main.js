const { fork } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const path = require("node:path");
const bunyan = require("bunyan");
const { default: PQueue } = require("p-queue");

const log = bunyan.createLogger({
  name: "jobs",
  serializers: { err: bunyan.stdSerializers.err },
  streams: [{ level: "info", stream: process.stdout }, { level: "debug", path: "jobs.log" }],
});

async function run(name, payload) {
  const child = fork(path.join(__dirname, "jobs", `${name}.js`));
  child.send(payload);
  const [result] = await once(child, "message");
  const [code] = await once(child, "exit");
  log.info({ job: name, result, code }, "finished");
}

async function main() {
  const queue = new PQueue({ concurrency: 1 });
  queue.add(() => run("resize", { width: 800, height: 600, max: 400 }));
  queue.add(() => run("count", { text: "the quick brown fox" }));
  await queue.onIdle();
  log.debug("queue is empty");
  await new Promise((resolve) => setTimeout(resolve, 100));
  console.log("lines in the file:", fs.readFileSync("jobs.log", "utf8").trim().split("\n").length);
}

main();
