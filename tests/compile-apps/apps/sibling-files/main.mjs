import fs from "node:fs";
import mail from "./mail.cjs";

const page = fs.readFileSync(new URL("./templates/page.html", import.meta.url), "utf8");

console.log(page.replace("{{title}}", "Hello").trim());
console.log(mail.render("Ada"));
