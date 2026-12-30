// The same tool, which also runs a script in a child process.
import { fork } from "node:child_process";
import "./cli.mjs";

fork(process.env.CHILD_SCRIPT).on("message", (said) => console.log(said));
