// The CommonJS half of `a-own-files`, in the shapes a compiler to CommonJS writes, with a
// folder of commands that the program lists and loads.
"use strict";
const path_1 = __importDefault(require("path"));
const node_fs_1 = require("node:fs");
const { join: at } = require("path");
const deep = require("./lib/deep/read.cjs");
function __importDefault(mod) {
  return mod && mod.__esModule ? mod : { default: mod };
}

const root = path_1.default.resolve(__dirname);
const read = (file) => (0, node_fs_1.readFileSync)(file, "utf8").trim();
const commands = at(__dirname, "commands");
console.log(
  JSON.stringify({
    kept: read(path_1.default.join(root, "data", "plain.txt")),
    concatenated: read(__dirname + "/data/pages/one.txt"),
    folder: (0, node_fs_1.readdirSync)(at(__dirname, "data/pages")).sort(),
    commands: (0, node_fs_1.readdirSync)(commands)
      .sort()
      .map((name) => require(path_1.default.join(commands, name)).name),
    deep: deep.read(),
    places: [
      path_1.default.dirname(__filename) === __dirname,
      path_1.default.relative(__dirname, deep.folder).replaceAll("\\", "/"),
      process.argv[1] === __filename,
    ],
  }),
);
