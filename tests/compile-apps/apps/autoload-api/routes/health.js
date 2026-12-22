export default async function (app) {
  app.get("/health", async () => ({ ok: true, books: app.books.size }));
}
