const path = require("node:path");
const Boom = require("@hapi/boom");
const Hapi = require("@hapi/hapi");
const Inert = require("@hapi/inert");
const Joi = require("joi");

async function main() {
  const server = Hapi.server({ port: 0, host: "127.0.0.1", routes: { files: { relativeTo: path.join(__dirname, "public") } } });
  await server.register(Inert);

  const rooms = new Map([["blue", 4]]);
  server.route([
    { method: "GET", path: "/{file*}", handler: { directory: { path: ".", index: ["index.html"] } } },
    {
      method: "GET",
      path: "/rooms/{name}",
      handler: (request) => {
        const seats = rooms.get(request.params.name);
        if (!seats) throw Boom.notFound("no such room");
        return { name: request.params.name, seats };
      },
    },
    {
      method: "POST",
      path: "/rooms",
      options: {
        validate: {
          payload: Joi.object({ name: Joi.string().alphanum().required(), seats: Joi.number().integer().min(1).required() }),
          failAction: (request, h, err) => {
            throw err;
          },
        },
      },
      handler: (request, h) => {
        rooms.set(request.payload.name, request.payload.seats);
        return h.response(request.payload).code(201);
      },
    },
  ]);

  await server.start();
  console.log(`Listening on http://127.0.0.1:${server.info.port}`);
  process.on("SIGTERM", async () => {
    await server.stop();
    console.log("closed");
  });
}

main();
