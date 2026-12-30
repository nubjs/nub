// A file that can hold a secret, named by a URL. The build doesn't embed it, so it ships
// where the flag puts it, and the URL has to lead there from the entry and from a module in
// another folder.
import { readFileSync } from "node:fs";
import { deep } from "./lib/deep/read.mjs";

const own = JSON.parse(readFileSync(new URL("./credentials.json", import.meta.url), "utf8"));
console.log(JSON.stringify([own.user, deep]));
