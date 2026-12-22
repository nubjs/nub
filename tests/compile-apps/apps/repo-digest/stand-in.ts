import http from "node:http";

// Answers the few calls the program makes, in the shape the two services use.
export function standIn(): http.Server {
  const issues = [1, 2, 3].map((number) => ({ id: number, number, title: `Issue ${number}` }));
  const server = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const url = new URL(req.url ?? "/", `http://${req.headers.host}`);
    const send = (status: number, value: unknown, headers = {}) => {
      res.writeHead(status, { "content-type": "application/json; charset=utf-8", ...headers });
      res.end(JSON.stringify(value));
    };
    if (url.pathname === "/github/repos/octocat/hello/issues") {
      const page = Number(url.searchParams.get("page") ?? 1);
      const next = new URL(url);
      next.searchParams.set("page", String(page + 1));
      send(200, issues.slice((page - 1) * 2, page * 2), page === 1 ? { link: `<${next}>; rel="next"` } : {});
    } else if (url.pathname === "/slack/chat.postMessage") {
      send(200, { ok: true, channel: "C1", ts: "1700000000.000100", message: { text: new URLSearchParams(body).get("text") } });
    } else {
      send(404, { message: "Not Found" });
    }
  });
  return server.listen(0, "127.0.0.1");
}
