const RE2 = require("re2");

const date = new RE2("(?<year>\\d{4})-(?<month>\\d{2})", "g");
const text = "from 2024-05 to 2025-11";
console.log(JSON.stringify([...text.matchAll(date)].map((m) => ({ ...m.groups, at: m.index }))));
console.log(text.replace(date, "$2/$1"));
try {
  new RE2("(a)\\1");
} catch (e) {
  console.log(e.name);
}
