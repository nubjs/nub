// A preload of the user's own that keeps the entry's `require.cache` key behind an
// accessor, counting what Node files there.
module.exports = (configurable) => {
  const key = require("node:path").join(__dirname, "main.cjs");
  let value;
  let sets = 0;
  Object.defineProperty(require.cache, key, {
    configurable,
    enumerable: true,
    get: () => value,
    set(mod) {
      value = mod;
      sets++;
    },
  });
  process.on("exit", () => {
    const accessor = typeof Object.getOwnPropertyDescriptor(require.cache, key)?.set === "function";
    console.log(`sets=${sets} accessor=${accessor}`);
  });
};
