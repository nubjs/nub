const initSqlJs = require("sql.js");

initSqlJs().then((SQL) => {
  const db = new SQL.Database();
  db.run("CREATE TABLE hello (a int, b char); INSERT INTO hello VALUES (0, 'hello'); INSERT INTO hello VALUES (1, 'world');");
  const stmt = db.prepare("SELECT * FROM hello WHERE a=:aval AND b=:bval");
  console.log(JSON.stringify(stmt.getAsObject({ ":aval": 1, ":bval": "world" })));
  stmt.free();
  console.log(JSON.stringify(db.exec("SELECT count(*) AS n FROM hello")[0].values));
});
