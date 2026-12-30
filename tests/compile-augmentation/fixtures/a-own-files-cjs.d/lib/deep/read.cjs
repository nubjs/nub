const fs = require("fs");
const path = require("path");

exports.folder = __dirname;
exports.read = () => [
  fs.readFileSync(path.join(__dirname, "beside.txt"), "utf8").trim(),
  fs.readFileSync(path.join(__dirname, "..", "..", "data", "plain.txt"), "utf8").trim(),
];
