// Starts the report each way a task can, with what a task runner that passes on only the
// variables it knows leaves behind (Turborepo's strict mode): `NODE_OPTIONS`, no `__NUB_*`.
const { spawnSync } = require("node:child_process");
const env = Object.fromEntries(
  Object.entries(process.env).filter(([name]) => !name.startsWith("__NUB_")),
);
for (const [label, command, ...args] of [
  ["node", "node", "report.ts"],
  ["nub", env.NUB, "report.ts"],
  ["nub-run", env.NUB, "run", "report"],
  ["execPath", process.execPath, "report.ts"],
  ["member", env.NUB, "run", "report"],
  ["compat", env.NUB, "--node", "plain.cjs"],
  ["compat-run", env.NUB, "run", "--node", "plain"],
]) {
  const { status } = spawnSync(command, args, {
    cwd: label === "member" ? `${__dirname}/member` : __dirname,
    stdio: "inherit",
    env: { ...env, LABEL: label },
  });
  if (status !== 0) process.exitCode = 1;
}
