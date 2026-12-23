---
name: linux-vm-test
description: >-
  For a PERSON at the terminal: run ad-hoc Nub tests and debugging probes on real
  local Linux guests. An agent uses `gcloud-vm`, `remote-build` or CI instead,
  because local guests run on the dev Mac, where nothing is built or tested. For
  Linux-specific sandbox, kernel, distro, architecture, package, or runtime
  behavior that Docker cannot reproduce faithfully. Selects persistent Lima
  for source-mounted iteration or ephemeral Tart for clean-image reproduction.
  Local guests run on the developer Mac, so they take only synthetic, offline
  probes of first-party code; anything that fetches or runs third-party code
  goes to a Google Cloud VM (`remote-build`, `gcloud-vm`) or CI instead.
metadata:
  internal: true
---

# Linux VM testing

Use a real VM only when the behavior depends on a Linux kernel or guest OS. Prefer containers for userspace-only clean-cache/config experiments (inside a builder script or CI when they fetch anything) and `ci-adhoc-test` for unavailable architectures, distributions, or release-platform proof.

Two local backends serve different purposes:

- Lima `landlock-vm`: persistent Ubuntu arm64 debugger with the host home mounted read-only.
- Tart: disposable Ubuntu arm64 guest for clean-machine or alternate-image reproduction.

**An agent does not use a local guest.** It runs on the dev Mac, and nothing is built or tested there (AGENTS.md § Builds and tests never run on the dev Mac): use `gcloud-vm` for kernel-level work, `remote-build` or CI for the rest. What follows is for a person at the terminal.

## What a local guest may run

**A local VM is not disposable infrastructure for third-party code.** It shares the Mac's network, and Lima as configured mounts the host home, so anything inside can read the developer's credentials (`~/.ssh`, `~/.npmrc`, tokens). Both backends take only **synthetic, offline probes of first-party code**: hand-written fixtures exercising kernel, Landlock, seccomp or syscall behavior, with no registry or Verdaccio packages, lifecycle scripts, external projects, dlx, global installs, Node downloads or other package managers. Those go to a Google Cloud VM — a `remote-build --job adhoc` script, or a fresh `gcloud-vm` box for kernel-level work — or to CI (AGENTS.md § Third-party code and persistent writes never run on a developer machine). Inside a guest, still point HOME and every XDG dir at a temp root (`sandbox_user_env` in `tests/lib/host-guard.sh`) for anything that could write PATH, a profile or a global dir. A guest is not marked disposable; never set `__NUB_DISPOSABLE_HOST` in one.

## Preflight

Inspect both backends before changing VM state:

```sh
limactl list
tart list
limactl shell landlock-vm -- bash -lc \
  'uname -srm; . /etc/os-release; echo "$PRETTY_NAME"; df -h "$HOME" /tmp'
```

Run the Lima examples from the checkout or worktree root on the Mac. Check the mount at that same path in the guest:

```sh
limactl shell landlock-vm -- findmnt -T "$PWD"
```

The host home is mounted read-only. Never build in that mount. If the guest disk is full, report it and ask before reclaiming space. Never stop, delete, or clean an existing VM merely to make room.

## Persistent Lima debugging

Run a short probe synchronously against the exact host source state:

```sh
limactl shell landlock-vm -- bash -lc \
  'cd "$1" && <probe>' _ "$PWD"
```

Trace a guest command without modifying the host checkout:

```sh
limactl shell landlock-vm -- bash -lc \
  'strace -f -o /tmp/nub.strace -- <command>'
limactl shell landlock-vm -- bash -lc \
  'bpftrace -l "tracepoint:syscalls:sys_enter_*" | head'
```

For a Linux Rust build, copy the exact source state into guest-local storage and use a guest-only target directory:

```sh
limactl shell landlock-vm -- bash -lc '
  mkdir -p "$HOME/src" "$HOME/.cache/nub/linux-vm-target"
  src="$1"
  dest="$HOME/src/nub-<slug>"
  rsync -a --delete \
    --exclude .git --exclude target --exclude node_modules \
    "$src/" "$dest/"
  cd "$dest"
  export CARGO_TARGET_DIR="$HOME/.cache/nub/linux-vm-target/<slug>"
  cargo build -p nub-cli --profile fast
  cargo test -p nub-cli --test <test_stem>    # an offline test file only; install-backed suites go to remote-build
' _ "$PWD"
```

Repeat the copy after host edits. Use the exact host worktree under test, a distinct guest target for each branch or probe, and direct Cargo commands because the copied tree intentionally omits Git metadata. Remove only probe-owned files after capturing evidence; do not sweep guest caches or unrelated targets.

Start or stop the persistent VM only when required:

```sh
limactl start landlock-vm
limactl stop landlock-vm
```

## Clean Tart reproduction

The command hook refuses scripts under `tests/` to agents on the Mac, this helper included, so an agent uses `gcloud-vm` for a clean guest. For a person at the terminal, the checked-in helper owns lifecycle:

```sh
tests/vm/tart-vm.sh up <name> <image>
tests/vm/tart-vm.sh exec <name> -- bash -lc '<probe>'
tests/vm/tart-vm.sh run <name> ./probe.sh
tests/vm/tart-vm.sh down <name>
tests/vm/tart-vm.sh rm <name>
```

Use a unique VM name. A Tart guest is disposable but still runs on the Mac, so the same first-party-only limit applies. The `run` operation copies one script when `sshpass` is installed and otherwise streams its body; it does not copy a fixture tree or checkout. Fetch or copy multi-file fixtures deliberately. Finish a throwaway run with `rm`; `down` intentionally preserves the disk.

## Evidence

Record:

- Host commit plus dirty-state summary.
- Guest distro, kernel, and architecture.
- Exact command and environment overrides.
- Exit status, stdout, and stderr.
- Relevant trace or log path.

Copy concise results to the host before deleting a Tart guest. Do not claim x86_64 coverage from these Apple-Silicon arm64 VMs. Use `ci-adhoc-test` when the claim requires x86_64-native behavior or another unavailable platform.
