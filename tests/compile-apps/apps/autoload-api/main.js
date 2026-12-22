import path from "node:path";
import autoload from "@fastify/autoload";
import Fastify from "fastify";

const app = Fastify();
app.register(autoload, { dir: path.join(import.meta.dirname, "plugins") });
app.register(autoload, { dir: path.join(import.meta.dirname, "routes"), options: { prefix: "/api" } });

await app.listen({ port: 0, host: "127.0.0.1" });
console.log(`Listening on http://127.0.0.1:${app.server.address().port}`);

process.on("SIGTERM", async () => {
  await app.close();
  console.log("closed");
});
