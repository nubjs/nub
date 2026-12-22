const { createHash } = require("node:crypto");
const sharp = require("sharp");

async function main() {
  const png = await sharp({
    create: { width: 48, height: 48, channels: 4, background: { r: 255, g: 0, b: 0, alpha: 0.5 } },
  })
    .png()
    .toBuffer();
  const { data, info } = await sharp(png)
    .resize(20, 10)
    .composite([{ input: Buffer.from('<svg><circle cx="5" cy="5" r="4" fill="blue"/></svg>'), left: 0, top: 0 }])
    .raw()
    .toBuffer({ resolveWithObject: true });
  console.log(`${info.width}x${info.height}x${info.channels} ${createHash("sha256").update(data).digest("hex")}`);
  const webp = await sharp(png).webp().toBuffer();
  console.log((await sharp(webp).metadata()).format);
}

main();
