try {
  await import("data:text/javascript;base64");
} catch (err) {
  console.log("CODE", err.code);
}
