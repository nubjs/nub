const lang = process.argv[2] ?? "en";

const { area } = await import("./shapes.js");
const { default: messages } = await import(`./locales/${lang}.js`);

console.log(messages.area.replace("{n}", area(3, 4)));
