import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadFilesSync } from "@graphql-tools/load-files";
import { mergeTypeDefs } from "@graphql-tools/merge";
import { makeExecutableSchema } from "@graphql-tools/schema";
import { createHandler } from "graphql-http/lib/use/http";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const typeDefs = mergeTypeDefs(loadFilesSync(path.join(__dirname, "schema"), { extensions: ["graphql"] }));

const authors = [{ id: "1", name: "Austen" }];
const books = [{ id: "1", title: "Emma", author: "1" }, { id: "2", title: "Persuasion", author: "1" }];
const resolvers = {
  Query: { books: () => books, author: (_, { id }) => authors.find((a) => a.id === id) },
  Book: { author: (book) => authors.find((a) => a.id === book.author) },
  Author: { books: (author) => books.filter((b) => b.author === author.id) },
};

const handler = createHandler({ schema: makeExecutableSchema({ typeDefs, resolvers }) });
const server = http.createServer(handler);
server.listen(0, "127.0.0.1", () => {
  console.log(`Listening on http://127.0.0.1:${server.address().port}`);
});

process.on("SIGTERM", () => {
  server.close(() => console.log("closed"));
});
