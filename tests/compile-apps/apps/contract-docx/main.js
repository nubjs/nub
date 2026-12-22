const fs = require("node:fs");
const path = require("node:path");
const Docxtemplater = require("docxtemplater");
const PizZip = require("pizzip");

const input = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const content = fs.readFileSync(path.resolve(__dirname, "template.docx"), "binary");
const doc = new Docxtemplater(new PizZip(content), { paragraphLoop: true, linebreaks: true });

doc.render(input);
fs.writeFileSync("contract.docx", doc.toBuffer());

const written = new Docxtemplater(new PizZip(fs.readFileSync("contract.docx")));
console.log(written.getFullText());
