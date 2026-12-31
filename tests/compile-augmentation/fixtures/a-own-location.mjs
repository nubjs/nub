// A chunk that runs from memory is a `data:` URL, for which Node sets neither of these.
import { basename, join } from "node:path";

const { dirname, filename } = import.meta;
console.log(typeof import.meta.dirname, join(dirname, basename(import.meta.filename)) === filename);
