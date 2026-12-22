import Fastify from "fastify";

const fastify = Fastify({ logger: true });

fastify.get<{ Querystring: { name: string; excited?: boolean } }>(
  "/hello",
  {
    schema: {
      querystring: {
        type: "object",
        required: ["name"],
        properties: { name: { type: "string", minLength: 2 }, excited: { type: "boolean" } },
      },
      response: {
        200: { type: "object", properties: { hello: { type: "string" }, length: { type: "integer" } } },
      },
    },
  },
  async (request) => {
    const { name, excited } = request.query;
    return { hello: excited ? `${name}!` : name, length: name.length, dropped: "not in the schema" };
  },
);

process.on("SIGTERM", async () => {
  await fastify.close();
  console.log("closed");
});

await fastify.listen({ port: 0, host: "127.0.0.1" });
