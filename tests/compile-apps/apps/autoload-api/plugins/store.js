import fp from "fastify-plugin";

export default fp(async (app) => {
  app.decorate("books", new Map([["1", { id: "1", title: "Emma" }]]));
});
