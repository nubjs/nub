# The user's home folder on Windows

Windows has three answers to where the home folder is: `HOME`, `USERPROFILE`, and the folder of the signed-in account. They can be three places, and each tool has its own order for them.

Measured on GitHub's `windows-latest` runner with Node 26.15.1, npm 11.21.3, pnpm 10.34.10, 11.29.1, and 12.30.1, Yarn 1.22.22 and 4.19.0, and Bun 1.5.0.

## What the tools do

npm asks `HOME` first. pnpm, Yarn, and Bun never ask it.

| Tool | What was measured | Order |
| --- | --- | --- |
| Node | `os.homedir()` | `USERPROFILE`, the account |
| npm 11 | `.npmrc`, `npm login` | `HOME`, `USERPROFILE`, the account |
| pnpm 10 | `.npmrc`, `pnpm login`, `pnpm config set` | `USERPROFILE`, the account |
| pnpm 11 and 12 | `.npmrc` | `USERPROFILE`, the account |
| pnpm 11 and 12 | `pnpm login` | `%LOCALAPPDATA%\pnpm\config\auth.ini`, whatever the home is |
| Yarn 1 | `.npmrc`, `.yarnrc` | `USERPROFILE`, the account |
| Yarn 4 | `.yarnrc.yml` | `USERPROFILE`, the account |
| Bun 1.5 | `.npmrc`, `.bunfig.toml` | `USERPROFILE`, else no file |

By their source code, all of them take `HOME` on macOS and Linux. Without it they take the account's folder, except Bun, which reads no file.

## Where the answers differ

`cmd` and PowerShell leave `HOME` unset, so there all tools agree. A shell that comes from Unix sets it.

- An MSYS2 shell sets `HOME` to a folder of its own, `C:\msys64\home\<user>`.
- Git Bash sets it to `HOMEDRIVE` and `HOMEPATH` joined. That is the account's folder, unless a company keeps the home drive on the network.
- A program that `git.exe` starts gets the same `HOME`, from `cmd` too.

After `npm login` in an MSYS2 shell, npm finds the login there and pnpm doesn't.

## How Nub looks a home folder up

[[crates/nub-home/src/lib.rs]] is the only place that does. `nub-core` and the engine's `aube-util` export it as `home`, and it has a function for each question.

| Question | Order on Windows |
| --- | --- |
| [[crates/nub-home/src/lib.rs#user_home]]: a `~/` in a setting, and files that other tools keep | `USERPROFILE`, the account |
| [[crates/nub-home/src/lib.rs#npm_home]]: npm's configuration | `HOME`, `USERPROFILE`, the account |
| [[crates/nub-home/src/lib.rs#bun_home]]: Bun's configuration | `USERPROFILE` |
| [[crates/nub-home/src/lib.rs#shell_home]]: the shell's profile, and what the engine stores | `HOME`, `USERPROFILE` |
| [[crates/nub-home/src/lib.rs#account_home]]: a folder that has to be trusted, and what Nub stores outside the engine | the account |

The user's `.npmrc` goes by the order of the project's package manager, which [[crates/nub-home/src/lib.rs#NpmrcHome]] stands for: Node's in a pnpm or Yarn project, Bun's in a Bun project, and npm's in every other project and outside of one. `nub login`, `nub logout`, and `nub config set --global` write the file that an install in the same folder reads.

A compiled program trusts a runtime it finds in the cache, and whoever starts the program chooses its variables. That lookup therefore asks the account.

A lookup that picks an order by itself still works in `cmd`, so nobody notices it. `scripts/home-folder.test.mts` fails on one anywhere outside the crate, and lists the few lines that name a variable without a lookup.

## Changelog

Revision history.

- 2026-12-23 — Initial publication.
