import fs from "node:fs/promises";
import * as prettier from "prettier";

for (const file of process.argv.slice(2)) {
  const text = await fs.readFile(file, "utf8");
  const options = await prettier.resolveConfig(file);
  const formatted = await prettier.format(text, { ...options, filepath: file });
  process.stdout.write(formatted);
}
