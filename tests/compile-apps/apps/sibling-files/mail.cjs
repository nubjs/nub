const fs = require("node:fs");
const path = require("node:path");

exports.render = (name) => {
  const template = fs.readFileSync(path.join(__dirname, "templates", "mail.txt"), "utf8");
  return template.replace("{{name}}", name).trim();
};
