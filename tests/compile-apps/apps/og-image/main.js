import { createHash } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { Resvg } from "@resvg/resvg-js";
import satori from "satori";

const font = await readFile(new URL(import.meta.resolve("@fontsource/inter/files/inter-latin-400-normal.woff")));
const card = (title, author) => ({
  type: "div",
  props: {
    style: { width: "100%", height: "100%", display: "flex", flexDirection: "column", justifyContent: "center", padding: 60, background: "#0b1020", color: "white" },
    children: [
      { type: "div", props: { style: { fontSize: 64 }, children: title } },
      { type: "div", props: { style: { fontSize: 28, color: "#8ab4ff" }, children: author } },
    ],
  },
});

const svg = await satori(card(process.argv[2], process.argv[3]), {
  width: 1200,
  height: 630,
  fonts: [{ name: "Inter", data: font, weight: 400, style: "normal" }],
});
const image = new Resvg(svg).render();
await writeFile("card.png", image.asPng());

const png = await readFile("card.png");
console.log(image.width, image.height, png.subarray(1, 4).toString());
console.log(createHash("sha256").update(image.pixels).digest("hex"));
