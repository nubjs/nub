export default async function (app) {
  app.get("/:id", async (request) => app.books.get(request.params.id) ?? app.httpErrors.notFound("no such book"));
}
