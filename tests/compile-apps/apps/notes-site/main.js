import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Eta } from "eta";
import matter from "gray-matter";
import rehypeStringify from "rehype-stringify";
import remarkGfm from "remark-gfm";
import remarkParse from "remark-parse";
import remarkRehype from "remark-rehype";
import { unified } from "unified";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const eta = new Eta({ views: path.join(__dirname, "templates") });
const markdown = unified().use(remarkParse).use(remarkGfm).use(remarkRehype).use(rehypeStringify);

await mkdir("site", { recursive: true });
const pages = [];
for (const file of process.argv.slice(2)) {
  const { data, content } = matter(await readFile(file, "utf8"));
  const page = { ...data, slug: path.basename(file, ".md"), html: String(await markdown.process(content)) };
  pages.push(page);
  await writeFile(`site/${page.slug}.html`, eta.render("./page", page));
}
await writeFile("site/index.html", eta.render("./index", { pages }));

for (const name of ["index", ...pages.map((p) => p.slug)]) console.log(await readFile(`site/${name}.html`, "utf8"));
