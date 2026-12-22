exports.up = async ({ context: db }) => {
  db.exec("CREATE TABLE orders (id INTEGER PRIMARY KEY, product INTEGER REFERENCES products(id))");
};

exports.down = async ({ context: db }) => {
  db.exec("DROP TABLE orders");
};
