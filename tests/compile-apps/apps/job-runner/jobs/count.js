process.once("message", ({ text }) => {
  process.send({ words: text.split(" ").length }, () => process.disconnect());
});
