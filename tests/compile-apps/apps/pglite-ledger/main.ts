import { PGlite } from "@electric-sql/pglite";

const db = new PGlite();
await db.exec(`
  CREATE TABLE entries (id SERIAL PRIMARY KEY, account TEXT NOT NULL, cents INTEGER NOT NULL, meta JSONB);
  CREATE INDEX ON entries (account);
`);
await db.transaction(async (tx) => {
  await tx.query("INSERT INTO entries (account, cents, meta) VALUES ($1, $2, $3)", ["cash", 1250, { note: "sale" }]);
  await tx.query("INSERT INTO entries (account, cents, meta) VALUES ($1, $2, $3)", ["cash", -300, { note: "refund" }]);
  await tx.query("INSERT INTO entries (account, cents) VALUES ($1, $2)", ["bank", 9000]);
});

type Row = { account: string; total: number; notes: string[] };
const { rows } = await db.query<Row>(`
  SELECT account, SUM(cents)::int AS total, array_remove(array_agg(meta->>'note' ORDER BY id), NULL) AS notes
  FROM entries GROUP BY account ORDER BY account
`);
console.log(rows);

try {
  await db.query("INSERT INTO entries (account) VALUES ('cash')");
} catch (error) {
  console.log((error as Error).message);
}
await db.close();
