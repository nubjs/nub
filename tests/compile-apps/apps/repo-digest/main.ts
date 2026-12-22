import { once } from "node:events";
import { Octokit } from "@octokit/rest";
import { WebClient } from "@slack/web-api";
import { standIn } from "./stand-in.ts";

const server = standIn();
await once(server, "listening");
const address = server.address() as { port: number };
const base = `http://127.0.0.1:${address.port}`;

const octokit = new Octokit({ auth: "token", baseUrl: `${base}/github` });
const slack = new WebClient("xoxb-token", { slackApiUrl: `${base}/slack/` });

const issues = await octokit.paginate(octokit.rest.issues.listForRepo, { owner: "octocat", repo: "hello", per_page: 2 });
const lines = issues.map((issue) => `#${issue.number} ${issue.title}`);
console.log(lines);

const sent = await slack.chat.postMessage({ channel: "C1", text: lines.join("\n") });
console.log(sent.ok, sent.ts, sent.message?.text);

try {
  await octokit.rest.repos.get({ owner: "octocat", repo: "missing" });
} catch (error) {
  console.log((error as { status: number }).status, (error as Error).name);
}
server.close();
