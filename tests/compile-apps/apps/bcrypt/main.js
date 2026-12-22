const bcrypt = require("bcrypt");

const salt = "$2b$04$abcdefghijklmnopqrstuu";
const hash = bcrypt.hashSync("correct horse", salt);
console.log(hash);

bcrypt.compare("correct horse", hash).then((same) => {
  console.log(`${same} ${bcrypt.compareSync("wrong", hash)}`);
});
