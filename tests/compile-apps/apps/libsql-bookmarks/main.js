const { createClient } = require("@libsql/client");
const { nanoid } = require("nanoid");

async function main() {
  const db = createClient({ url: "file:bookmarks.db" });
  await db.execute("CREATE TABLE bookmarks (id TEXT PRIMARY KEY, url TEXT UNIQUE NOT NULL, title TEXT)");
  await db.batch(
    [
      { sql: "INSERT INTO bookmarks VALUES (?, ?, ?)", args: [nanoid(), "https://example.com/a", "First"] },
      { sql: "INSERT INTO bookmarks VALUES (:id, :url, :title)", args: { id: nanoid(), url: "https://example.com/b", title: null } },
    ],
    "write",
  );

  const { rows, columns } = await db.execute("SELECT length(id) AS id, url, title FROM bookmarks ORDER BY url");
  console.log(columns, rows.map((row) => ({ ...row })));

  await db.execute({ sql: "INSERT INTO bookmarks VALUES (?, ?, ?)", args: [nanoid(), "https://example.com/a", "Again"] }).catch((error) => {
    console.log(error.code, error.message);
  });
  db.close();
}

main();
