const figlet = require("figlet");
const { default: gradient } = require("gradient-string");
const { default: boxen } = require("boxen");

const [name = "Harbor", font = "Standard"] = process.argv.slice(2);
const title = figlet.textSync(name, { font });

console.log(gradient(["#00c6ff", "#0072ff"]).multiline(title));
console.log(boxen(`${name} is ready\nPress q to quit`, { padding: 1, borderStyle: "round", title: "status" }));
