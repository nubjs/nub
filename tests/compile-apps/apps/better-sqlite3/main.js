import Database from "better-sqlite3";

const db = new Database("foobar.db");
db.pragma("journal_mode = WAL");
db.exec("DROP TABLE IF EXISTS users; CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)");

const insert = db.prepare("INSERT INTO users (name, age) VALUES (@name, @age)");
const insertMany = db.transaction((users) => {
  for (const user of users) insert.run(user);
});
insertMany([
  { name: "Joey", age: 2 },
  { name: "Sally", age: 4 },
  { name: "Junior", age: 1 },
]);

const row = db.prepare("SELECT * FROM users WHERE id = ?").get(2);
console.log(`${row.name} ${row.age}`);
console.log(JSON.stringify(db.prepare("SELECT count(*) AS n, sum(age) AS total FROM users").get()));
db.close();
