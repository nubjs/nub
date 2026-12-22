const path = require("node:path");
const compression = require("compression");
const cookieParser = require("cookie-parser");
const express = require("express");
const { engine } = require("express-handlebars");

const app = express();
app.engine("handlebars", engine({ helpers: { upper: (s) => s.toUpperCase() } }));
app.set("view engine", "handlebars");
app.set("views", path.join(__dirname, "views"));
app.use(compression());
app.use(cookieParser("secret"));
app.use(express.static(path.join(__dirname, "public")));

app.get("/", (req, res) => {
  res.render("home", { title: "Menu", dishes: [{ name: "Soup", price: 6 }, { name: "Bread", price: 3 }] });
});
app.get("/about", (req, res) => {
  res.cookie("seen", "yes", { signed: true });
  res.render("about", { title: "About" });
});

const server = app.listen(0, "127.0.0.1", () => {
  console.log(`Listening on http://127.0.0.1:${server.address().port}`);
});

process.on("SIGTERM", () => {
  server.close(() => console.log("closed"));
});
