# Reference answers

What npm, pnpm and Node answer for the inputs in `cases.mjs`, recorded so that ordinary tests can compare Nub with them. No test here runs those tools, so nothing is installed or downloaded in CI.

| File | Recorded from | Read by |
| --- | --- | --- |
| `semver.json` | npm's `semver`: `engines` checks, versions a range picks, version order | `aube-semver`, `nub-core` |
| `members.json` | npm's workspace lookup and pnpm 10, 11, 12: which directories a workspace pattern names, and every spelling of `packages:` | `aube-workspace` |
| `graph.json` | pnpm 10, 11, 12: which specs link siblings, what `--filter` selects, the order of a recursive run | `aube-workspace` |
| `env.json` | Node's `util.parseEnv` | `nub-core` |
| `settings.json` | pnpm 12's source: the name of every setting it reads from `pnpm-workspace.yaml`. pnpm 11, 12: which of them `config set --global` refuses | `aube-settings`, `nub-cli` |

The tools do not always agree with each other. Where they differ, the test names the one Nub answers as and why; where Nub answers as none of them, it holds Nub's answer and the reason. A difference in no such list fails the test, and so does an entry that is no longer one.

## Recording

Add inputs to `cases.mjs`, or raise a version in `record.mjs`, then record on the builder and commit the JSON:

```sh
nub scripts/remote-build.ts --job adhoc --script tests/reference-answers/record.sh --detach
```

`record.sh` prints each file between markers. `record.mjs <dir>` writes them to a directory instead, and refuses to run on a developer machine because it installs npm's and pnpm's own packages.
