// A parent with no loader starts a `node` whose environment adds one.
const { spawnSync } = require("node:child_process");
const NODE_OPTIONS = `${process.env.NODE_OPTIONS ?? ""} --import ./hook.mjs`;
const child = spawnSync("node", ["p.ts"], { stdio: "inherit", env: { ...process.env, NODE_OPTIONS } });
process.exitCode = child.status ?? 1;
