const { default: pMap } = require("p-map");
const workerpool = require("workerpool");

const pool = workerpool.pool(__dirname + "/hashWorker.js", { maxWorkers: 2 });

async function main() {
  const words = ["alpha", "beta", "gamma", "delta"];
  const hashes = await pMap(words, (word) => pool.exec("hash", [word, 1000]), { concurrency: 2 });
  for (const [i, word] of words.entries()) console.log(word, hashes[i]);
  await pool.exec("fail", []).catch((error) => console.log("error:", error.message));
  await pool.terminate();
}

main();
