import { Piscina } from "piscina";

const piscina = new Piscina({
  // The URL must be a file:// URL
  filename: new URL("./worker.mjs", import.meta.url).href,
});

const results = await Promise.all([1, 2, 3].map((n) => piscina.run({ a: n, b: 6 })));
console.log(results.join(" "));
await piscina.destroy();
