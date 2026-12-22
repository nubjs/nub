const path = require("node:path");
const { DatabaseSync } = require("node:sqlite");
const { JSONStorage, Umzug } = require("umzug");

const db = new DatabaseSync("shop.db");
const umzug = new Umzug({
  migrations: { glob: ["migrations/*.js", { cwd: __dirname }] },
  context: db,
  storage: new JSONStorage({ path: "migrations.json" }),
  logger: undefined,
});
const tables = () => db.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").all().map((t) => t.name);

async function main() {
  console.log("pending", (await umzug.pending()).map((m) => m.name));
  console.log("applied", (await umzug.up()).map((m) => m.name));
  console.log("tables", tables(), db.prepare("SELECT * FROM products").all());
  console.log("reverted", (await umzug.down()).map((m) => m.name));
  console.log("tables", tables());
}

main();
