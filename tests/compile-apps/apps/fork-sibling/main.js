const { fork } = require("node:child_process");

if (process.env.PARENT_PID) {
  console.log("the child process started the parent program");
  process.exit(3);
}

const child = fork(`${__dirname}/child.js`, ["--from", "parent"], {
  env: { ...process.env, PARENT_PID: String(process.pid) },
});

child.on("message", (message) => {
  console.log("parent got", JSON.stringify(message));
});
child.on("exit", (code) => {
  console.log(`child exited with ${code}`);
  process.exitCode = code;
});
child.send({ numbers: [1, 2, 3] });
