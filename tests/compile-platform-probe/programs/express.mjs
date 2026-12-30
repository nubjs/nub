// A server that says when it listens, and ends once it has answered.
import express from "express";
import compression from "compression";
import cookieParser from "cookie-parser";
import cors from "cors";
import helmet from "helmet";
import morgan from "morgan";
import { z } from "zod";

const app = express();
app.use(cors(), helmet(), cookieParser(), compression(), morgan("tiny"), express.json());
const params = z.object({ id: z.coerce.number() });
app.get("/items/:id", (request, response) => {
  const { id } = params.parse(request.params);
  response.on("finish", () => setImmediate(() => process.exit(0)));
  response.json({ id, name: `item ${id}` });
});
const server = app.listen(0, "127.0.0.1", () => console.log(`port ${server.address().port}`));
