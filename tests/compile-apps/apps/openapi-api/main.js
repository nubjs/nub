const path = require("node:path");
const express = require("express");
const OpenApiValidator = require("express-openapi-validator");

const app = express();
app.use(express.json());
app.use(
  OpenApiValidator.middleware({
    apiSpec: path.join(__dirname, "openapi.yaml"),
    validateRequests: true,
    validateResponses: true,
  }),
);

const pets = [{ id: 1, name: "Rex", kind: "dog" }];
app.get("/pets/:id", (req, res) => {
  const pet = pets.find((p) => p.id === req.params.id);
  if (pet) res.json(pet);
  else res.status(404).json({ message: "no such pet" });
});
app.post("/pets", (req, res) => {
  const pet = { id: pets.length + 1, ...req.body };
  pets.push(pet);
  res.status(201).json(pet);
});
app.use((err, req, res, next) => {
  res.status(err.status ?? 500).json({ message: err.message, errors: err.errors });
});

const server = app.listen(0, "127.0.0.1", () => {
  console.log(`Listening on http://127.0.0.1:${server.address().port}`);
});

process.on("SIGTERM", () => {
  server.close(() => console.log("closed"));
});
