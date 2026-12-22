// Guards trunk-red: its close rule, by running the workflow's real shell step against a stub
// `gh`, and its coverage, by checking every workflow that runs on main is one it watches.
// trunk-red only ever runs from the default branch's copy, so no pull-request run can
// exercise a change to it, and a wrong close hides a red trunk from everyone. The stub
// applies the step's own --jq filters with real jq.
//
// Run: node --test scripts/trunk-red.test.mts
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Line-oriented, like ci-optin.test.mts: the repo has no YAML parser dependency.
function reportStep() {
  const lines = readFileSync(".github/workflows/trunk-red.yml", "utf8").split("\n");
  const start = lines.indexOf("        run: |") + 1;
  assert.ok(start > 0, "trunk-red.yml has no `run: |` step");
  const end = lines.findIndex((l, i) => i >= start && l !== "" && !l.startsWith(" ".repeat(10)));
  return lines.slice(start, end === -1 ? undefined : end).map((l) => l.slice(10)).join("\n");
}

const STUB_GH = String.raw`#!/usr/bin/env bash
d="$STUB_DIR"
jqexpr=""; wf=""; body=""; prev=""
for a in "$@"; do
  case "$prev" in --jq) jqexpr="$a" ;; --workflow) wf="$a" ;; --body) body="$a" ;; esac
  prev="$a"
done
case "$1 $2" in
  "issue list") [[ -e "$d/body" ]] && echo 977; exit 0 ;;
  "issue view") [[ -e "$d/unreadable" ]] && exit 1; cat "$d/body"; exit 0 ;;
  "api --paginate")
    case "$3" in
      repos/nubjs/nub/actions/runs/500/attempts/2/jobs*) jq -r "$jqexpr" "$d/jobs.json"; exit $? ;;
      repos/nubjs/nub/check-runs/*/annotations)
        jq -r "$jqexpr" "$d/annotations-$(cut -d/ -f5 <<< "$3").json"; exit $? ;;
      */comments) cat "$d/comments"; exit 0 ;;
    esac ;;
  "run list") jq -r "$jqexpr" "$d/runs-$wf.json"; exit $? ;;
  "issue close"|"issue comment"|"issue create")
    echo "$2" >> "$d/actions"; printf '%s\0' "$body" >> "$d/bodies"; exit 0 ;;
  "label create") exit 0 ;;
esac
echo "unexpected: gh $*" >&2; exit 99
`;

type Run = { conclusion: string; databaseId: number; event: string };
type Scenario = {
  event: [string, string];
  reports?: (string | [string, number])[];
  runs?: Record<string, Run[]>;
  unreadable?: boolean;
  cancelledJobs?: Record<string, string[]>;
};

const report = ([workflow, runId]: [string, number]) =>
  `\`${workflow}\` failed on main at \`abc123456\`.\n\n` +
  `https://github.com/nubjs/nub/actions/runs/${runId}\n\nTrunk-only legs ...\n`;
const green = (databaseId: number, event = "push") => ({ conclusion: "success", databaseId, event });
const red = (databaseId: number, event = "push") => ({ conclusion: "failure", databaseId, event });
const cancelled = (databaseId: number) => ({ conclusion: "cancelled", databaseId, event: "push" });

// `reports` are [workflow, failed run id] pairs, or raw text; the first is the issue body and
// the rest its comments. `runs` maps a workflow to its completed runs, newest first; a workflow
// with no entry makes `gh run list` fail. Omitting `reports` means no issue is open.
// `cancelledJobs` maps each cancelled job of the triggering attempt (run 500, attempt 2) to its
// annotations; omitting it makes the jobs lookup fail.
function trigger({ event, reports, runs = {}, unreadable = false, cancelledJobs }: Scenario) {
  const dir = mkdtempSync(join(tmpdir(), "trunk-red-"));
  try {
    writeFileSync(join(dir, "gh"), STUB_GH);
    chmodSync(join(dir, "gh"), 0o755);
    if (reports) {
      const [body, ...comments] = reports.map((r) => (typeof r === "string" ? r : report(r)));
      writeFileSync(join(dir, "body"), body);
      writeFileSync(join(dir, "comments"), comments.join("\n"));
    }
    if (unreadable) writeFileSync(join(dir, "unreadable"), "");
    for (const [wf, list] of Object.entries(runs)) {
      writeFileSync(join(dir, `runs-${wf}.json`), JSON.stringify(list));
    }
    if (cancelledJobs) {
      // A finished job rides along to show only cancelled ones are read.
      const jobs = [{ id: 9, name: "Lint", conclusion: "success" }];
      Object.entries(cancelledJobs).forEach(([name, messages], i) => {
        jobs.push({ id: i + 1, name, conclusion: "cancelled" });
        writeFileSync(join(dir, `annotations-${i + 1}.json`), JSON.stringify(messages.map((message) => ({ message }))));
      });
      writeFileSync(join(dir, "jobs.json"), JSON.stringify({ jobs }));
    }
    const [WORKFLOW, CONCLUSION] = event;
    const result = spawnSync("bash", ["-c", reportStep()], {
      encoding: "utf8",
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH}`,
        STUB_DIR: dir,
        REPO: "nubjs/nub",
        TITLE: "CI is failing on main",
        WORKFLOW,
        CONCLUSION,
        RUN_URL: "https://github.com/nubjs/nub/actions/runs/500",
        SHA: "0123456789abcdef",
        RUN_ID: "500",
        ATTEMPT: "2",
      },
    });
    const log = `${result.stdout}${result.stderr}`;
    assert.equal(result.status, 0, `the step must not fail the notifier:\n${log}`);
    let actions: string[] = [];
    let bodies: string[] = [];
    try {
      actions = readFileSync(join(dir, "actions"), "utf8").trim().split("\n");
      bodies = readFileSync(join(dir, "bodies"), "utf8").split("\0").slice(0, -1);
    } catch {}
    return { actions, bodies, log };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

const CI_GREEN: [string, string] = ["CI", "success"];

void test("a green from another workflow does not clear a reported red", () => {
  const { actions, log } = trigger({
    event: CI_GREEN,
    reports: [["Aube parity", 200]],
    runs: { "Aube parity": [red(200)] },
  });
  assert.deepEqual(actions, [], log);
  assert.match(log, /still red: Aube parity/);
});

void test("closes once every reported workflow has a green verdict newer than its failure", () => {
  const { actions, log } = trigger({
    event: CI_GREEN,
    reports: [["CI", 200], ["Node matrix", 210]],
    runs: {
      CI: [cancelled(330), green(300)],
      "Node matrix": [cancelled(340), green(310, "schedule")],
    },
  });
  assert.deepEqual(actions, ["close"], log);
});

void test("a re-run of the failed run never falls back to the green before the failure", () => {
  // A re-run keeps its run id: in progress it leaves the completed list, cancelled it is skipped.
  for (const completed of [[green(100)], [cancelled(200), green(100)]]) {
    const { actions, log } = trigger({
      event: CI_GREEN,
      reports: [["Node matrix", 200]],
      runs: { "Node matrix": completed },
    });
    assert.deepEqual(actions, [], log);
  }
});

void test("a successful re-run of the failed run clears it", () => {
  const { actions, log } = trigger({
    event: ["Node matrix", "success"],
    reports: [["Node matrix", 200]],
    runs: { "Node matrix": [green(200), green(100)] },
  });
  assert.deepEqual(actions, ["close"], log);
});

void test("a workflow reported twice must recover from its newest failure, compared numerically", () => {
  // As strings "9999999999" sorts above "41636887252", which would anchor on the older failure.
  const { actions, log } = trigger({
    event: CI_GREEN,
    reports: [["Node matrix", 9999999999], ["Node matrix", 41636887252]],
    runs: { "Node matrix": [green(20000000000)] },
  });
  assert.deepEqual(actions, [], log);
});

void test("a pull-request run from a fork's main branch counts neither way", () => {
  const held = trigger({
    event: CI_GREEN,
    reports: [["Node matrix", 200]],
    runs: { "Node matrix": [green(400, "pull_request"), red(200)] },
  });
  assert.deepEqual(held.actions, [], held.log);

  const closed = trigger({
    event: CI_GREEN,
    reports: [["Node matrix", 200]],
    runs: { "Node matrix": [red(400, "pull_request"), green(300)] },
  });
  assert.deepEqual(closed.actions, ["close"], closed.log);
});

void test("anything unreadable leaves the issue open", () => {
  const cases: Record<string, Omit<Scenario, "event">> = {
    "issue unreadable": { reports: [["CI", 200]], runs: { CI: [green(300)] }, unreadable: true },
    "run list failing": { reports: [["CI", 200], ["WPT Worker", 210]], runs: { CI: [green(300)] } },
    "no report lines": { reports: ["filed by hand\n"], runs: { CI: [green(300)] } },
    "report without a run URL": {
      reports: ["`CI` failed on main at `abc123456`.\n\nno link\n"],
      runs: { CI: [green(300)] },
    },
    "only cancelled runs": { reports: [["CI", 200]], runs: { CI: [cancelled(300)] } },
  };
  for (const [name, scenario] of Object.entries(cases)) {
    const { actions, log } = trigger({ event: CI_GREEN, ...scenario });
    assert.deepEqual(actions, [], `${name}:\n${log}`);
  }
});

void test("a failure comments on the open issue, or files one when none is open", () => {
  const event: [string, string] = ["Node matrix", "failure"];
  assert.deepEqual(trigger({ event, reports: [["CI", 200]] }).actions, ["comment"]);
  assert.deepEqual(trigger({ event }).actions, ["create"]);
});

void test("a green with no open issue does nothing", () => {
  assert.deepEqual(trigger({ event: CI_GREEN }).actions, []);
});

// Annotation text GitHub leaves on a job, copied from real cancelled runs on main.
const TIMED_OUT = "The job has exceeded the maximum execution time of 1h0m0s";
const SUPERSEDED = "Canceling since a higher priority waiting request for CI-push-refs/heads/main exists";
const CANCELED = "The operation was canceled.";
const CI_CANCELLED: [string, string] = ["CI", "cancelled"];

void test("a cancelled run is reported when a job timed out, as a red a later green clears", () => {
  const timedOut = trigger({
    event: CI_CANCELLED,
    cancelledJobs: { "Test (windows-latest, node 24)": [TIMED_OUT, CANCELED], "Test (ubuntu-latest, node 24)": [CANCELED] },
  });
  assert.deepEqual(timedOut.actions, ["create"], timedOut.log);
  const [body] = timedOut.bodies;
  assert.match(body, /^`CI` failed on main at `012345678`: Test \(windows-latest, node 24\) timed out\.\n/);

  // The close rule reads the report back, so the timeout's wording must keep its shape.
  const cleared = trigger({ event: CI_GREEN, reports: [body], runs: { CI: [green(600)] } });
  assert.deepEqual(cleared.actions, ["close"], cleared.log);
});

void test("a superseded cancelled run, or one whose annotations cannot be read, is not reported", () => {
  const superseded = trigger({ event: CI_CANCELLED, cancelledJobs: { Test: [SUPERSEDED, CANCELED] } });
  assert.deepEqual(superseded.actions, [], superseded.log);

  const unreadable = trigger({ event: CI_CANCELLED, reports: [["CI", 200]] });
  assert.deepEqual(unreadable.actions, [], unreadable.log);
  assert.match(unreadable.log, /::warning::could not read/);
});

// The workflow's expressions use only operators JavaScript shares, so they run as they are.
void test("only an event that can change the issue takes a place in the shared queue", () => {
  const yml = readFileSync(join(WORKFLOWS, "trunk-red.yml"), "utf8");
  const expression = (key: string) => {
    const source = yml.match(new RegExp(`^ +${key}: \\$\\{\\{ (.*) \\}\\}$`, "m"))?.[1];
    assert.ok(source, `trunk-red.yml has no ${key} expression`);
    return new Function("github", "contains", "fromJSON", "format", `return ${source}`);
  };
  const [reports, group] = [expression("if"), expression("group")];
  const cases: [conclusion: string, event: string, head: string, counts: boolean][] = [
    ["failure", "push", "old", true],
    ["success", "push", "old", true],
    ["cancelled", "push", "old", false],
    ["cancelled", "push", "newest", true],
    ["cancelled", "schedule", "old", true],
    ["skipped", "push", "newest", false],
    ["failure", "pull_request", "newest", false],
  ];
  for (const [conclusion, event, head_sha, counts] of cases) {
    const github = { sha: "newest", run_id: 7, event: { workflow_run: { conclusion, event, head_sha } } };
    const args = [
      github,
      (list: string[], item: string) => list.includes(item),
      JSON.parse,
      (text: string, value: number) => text.replace("{0}", String(value)),
    ];
    const label = `${conclusion} ${event} on the ${head_sha} commit`;
    assert.equal(reports(...args), counts, `${label}: reported`);
    assert.equal(group(...args), counts ? "trunk-red" : "trunk-red-ignored-7", `${label}: queue`);
  }
});

// Workflows that run on main but whose result is not a verdict on the code. Every other one
// must be watched: Node flag drift failed every night from August to November because it was
// never added to trunk-red's list, so nothing reported it.
const NOT_A_VERDICT = {
  "Download stats snapshot": "records npm download counts",
  "soak-autofix": "a bot that commits its own fixes",
};

const WORKFLOWS = ".github/workflows";

// Runs on main = a schedule, or a push whose branch filter includes main. ci-optin.test.mts
// already forbids a push trigger with no branch filter.
function runsOnMain(file: string) {
  const lines = readFileSync(join(WORKFLOWS, file), "utf8").split("\n");
  const name = lines.find((l) => l.startsWith("name:"))?.replace(/^name:\s*/, "").trim();
  const on = lines.findIndex((l) => l.startsWith("on:"));
  const end = lines.findIndex((l, i) => i > on && /^[^\s#]/.test(l));
  const block = lines.slice(on + 1, end === -1 ? undefined : end);
  const trigger = (key: string) => {
    const i = block.findIndex((l) => l.startsWith(`  ${key}:`));
    if (i === -1) return null;
    const j = block.findIndex((l, k) => k > i && /^ {0,2}[^\s#]/.test(l));
    return block.slice(i + 1, j === -1 ? undefined : j).join("\n");
  };
  const push = trigger("push");
  const branches = push?.match(/^ {4}branches:\s*\[([^\]]*)\]/m)?.[1].split(",").map((b) => b.trim()) ??
    push?.match(/^ {4}branches:\s*\n((?: {6}- .*\n?)+)/m)?.[1].split("\n").map((b) => b.replace(/^\s*- /, "").trim());
  assert.ok(name, `${file} needs a workflow name`);
  return { name, onMain: trigger("schedule") !== null || (branches ?? []).includes("main") };
}

function watched() {
  const lines = readFileSync(join(WORKFLOWS, "trunk-red.yml"), "utf8").split("\n");
  const start = lines.indexOf("    workflows:") + 1;
  const end = lines.findIndex((l, i) => i >= start && !l.startsWith("      - "));
  return lines.slice(start, end).map((l) => l.replace("      - ", "").trim());
}

void test("every workflow that runs on main is watched by trunk-red, unless it is not a verdict", () => {
  const all = readdirSync(WORKFLOWS).filter((f) => f.endsWith(".yml")).map(runsOnMain);
  const onMain = all.filter((w) => w.onMain).map((w) => w.name);
  // Instrument check: a schedule-only, a push-to-main and a probe-branch-only workflow.
  assert.ok(onMain.includes("Node flag drift") && onMain.includes("zizmor"), onMain.join(", "));
  assert.ok(!onMain.includes("busybox-lifecycle-probe"), "a probe pushes on its own branch only");

  const list = watched();
  const missing = onMain.filter((n) => !list.includes(n) && !(n in NOT_A_VERDICT));
  assert.deepEqual(missing, [], "add these to trunk-red.yml's workflows list, or to NOT_A_VERDICT with a reason");
  const names = all.map((w) => w.name);
  const unknown = list.filter((n) => !names.includes(n));
  assert.deepEqual(unknown, [], "trunk-red.yml watches names no workflow has; a renamed workflow goes unwatched");
  assert.deepEqual(list.filter((n) => n in NOT_A_VERDICT), [], "a workflow is either watched or not a verdict");
});
