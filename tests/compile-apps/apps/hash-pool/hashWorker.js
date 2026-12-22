const crypto = require("node:crypto");
const workerpool = require("workerpool");

workerpool.worker({
  hash: (text, rounds) => crypto.pbkdf2Sync(text, "salt", rounds, 16, "sha256").toString("hex"),
  fail: () => {
    throw new Error("worker refused");
  },
});
