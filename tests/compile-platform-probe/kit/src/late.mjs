// Reaches it only through a specifier made at run time.
const key = ["node:child", "process"].join("_"); const cp = process.getBuiltinModule(key); const r = cp.spawnSync(process.execPath, [`${process.env.DISK}/child.cjs`, "late"], { encoding: "utf8" }); console.log("late\t" + JSON.stringify(JSON.parse(r.stdout).argv));
