const pty = require("node-pty");

const [shell, args] = process.platform === "win32" ? ["cmd.exe", ["/c", "echo hello from a terminal"]] : ["/bin/sh", ["-c", "test -t 1 && echo hello from a terminal"]];
const term = pty.spawn(shell, args, { cols: 80, rows: 24 });

let output = "";
let exitCode;
const finish = () => {
  if (exitCode === undefined || !output.includes("terminal")) return;
  console.log(JSON.stringify({ exitCode, said: output.match(/hello from a terminal/)?.[0] ?? output }));
  process.exit();
};
term.onData((data) => {
  output += data;
  finish();
});
term.onExit((e) => {
  exitCode = e.exitCode;
  finish();
});
