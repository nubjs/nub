// Prints where its Node and its libatomic come from, and whether what it starts runs too.
import { execFileSync, fork, spawnSync } from "node:child_process";
import { readFileSync, readlinkSync } from "node:fs";

const [role] = process.argv.slice(2);
if (role === "forked") {
  process.send("ran");
  process.disconnect();
} else if (role === "started") {
  console.log("ran");
} else {
  const forked = await new Promise((resolve) => {
    fork(process.argv[1], ["forked"], { env: {} })
      .on("message", resolve)
      .on("error", resolve)
      .on("exit", resolve);
  });
  const started = spawnSync(process.execPath, ["started"], { env: {}, encoding: "utf8" });
  // The files that a program inherits, less the one that `ls` reads them from.
  const open = execFileSync("sh", ["-c", "ls /proc/self/fd"], { encoding: "utf8" });
  const maps = readFileSync("/proc/self/maps", "utf8");
  console.log(
    JSON.stringify({
      memory: readlinkSync("/proc/self/exe").startsWith("/memfd:"),
      library: /\S*libatomic\S*/.exec(maps)?.[0],
      forked,
      started: started.stdout.trim() || started.stderr,
      inherited: open.trim().split("\n").length - 1,
      env: Object.keys(process.env).filter((name) => name.startsWith("LD_")),
    }),
  );
}
