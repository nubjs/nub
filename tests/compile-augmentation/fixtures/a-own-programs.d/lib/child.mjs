import { shared } from "./shared.mjs";

process.send(`child ${shared}`);
