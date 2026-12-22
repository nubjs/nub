// Starts a second command on another Node, below the `nub` that runs this file.
const { spawnSync } = require("node:child_process");
const { INNER_NODE, INNER_NUB, INNER_COMMAND } = process.env;
const [command, ...args] = INNER_COMMAND.split(" ");
const env = { ...process.env, NODE_EXECUTABLE: INNER_NODE };
if (command === "nub") {
  // What a task runner that passes on only the variables it knows leaves behind.
  for (const name of Object.keys(env)) if (name.startsWith("__NUB_")) delete env[name];
}
const { status } = spawnSync(command === "nub" ? INNER_NUB : command, args, {
  cwd: __dirname,
  stdio: "inherit",
  env,
});
process.exitCode = status ?? 1;
