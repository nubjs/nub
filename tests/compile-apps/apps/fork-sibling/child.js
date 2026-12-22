const { sum } = require("./sum.js");

process.on("message", ({ numbers }) => {
  process.send({ sum: sum(numbers), args: process.argv.slice(2) }, () => process.disconnect());
});
