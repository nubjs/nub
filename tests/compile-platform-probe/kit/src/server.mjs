import cluster from "node:cluster"; import http from "node:http";
cluster.schedulingPolicy = cluster.SCHED_RR; // On Windows the system would choose who answers.
if (cluster.isPrimary) {
  let port, up = 0; const ws = [1, 2, 3].map(() => cluster.fork()); await new Promise((ok) => cluster.on("listening", (w, a) => { port = a.port; if (++up === 3) ok(); }));
  const seen = new Set(); for (let i = 0; i < 12; i++) seen.add(await (await fetch(`http://127.0.0.1:${port}/`, { headers: { connection: "close" } })).text());
  console.log("server\t" + JSON.stringify([[...seen].sort(), ws.length])); for (const w of ws) w.kill(); await new Promise((ok) => cluster.on("exit", () => --up === 0 && ok())); console.log("gone\ttrue");
} else http.createServer((q, s) => s.end(String(cluster.worker.id))).listen(0, "127.0.0.1");
