exports.up = async ({ context: db }) => {
  db.exec("CREATE TABLE products (id INTEGER PRIMARY KEY, name TEXT NOT NULL)");
  db.exec("INSERT INTO products (name) VALUES ('Lamp'), ('Desk')");
};

exports.down = async ({ context: db }) => {
  db.exec("DROP TABLE products");
};
