const { hash, verify, verifySync } = require("@node-rs/argon2");

hash("correct horse").then(async (digest) => {
  console.log(digest.split("$").slice(0, 4).join("$"));
  console.log(`${await verify(digest, "correct horse")} ${verifySync(digest, "wrong")}`);
});
