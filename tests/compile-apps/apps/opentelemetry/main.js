const { exporter, sdk } = require("./telemetry.js");
const http = require("node:http");
const { SpanKind } = require("@opentelemetry/api");

const serverSpans = () => exporter.getFinishedSpans().filter((span) => span.kind === SpanKind.SERVER);

const server = http.createServer(async (req, res) => {
  if (req.url === "/spans") {
    // A span ends after its response has been read, so give the last one time to arrive.
    for (let i = 0; i < 40 && serverSpans().length === 0; i++) await new Promise((done) => setTimeout(done, 25));
    const spans = serverSpans();
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify(spans.map((span) => ({ name: span.name, target: span.attributes["url.path"] ?? span.attributes["http.target"] }))));
    return;
  }
  res.setHeader("content-type", "text/plain");
  res.end(`you asked for ${req.url}\n`);
});

server.listen(0, "127.0.0.1", () => {
  console.log(`Listening on http://127.0.0.1:${server.address().port}`);
});

process.on("SIGTERM", () => {
  server.close(async () => {
    await sdk.shutdown();
    console.log("closed");
  });
});
