process.once("message", ({ width, height, max }) => {
  const scale = max / Math.max(width, height);
  process.send({ width: width * scale, height: height * scale }, () => process.disconnect());
});
