---
name: gcloud-vm
description: Provision and use Google Cloud VMs for interactive Linux kernel, Windows, and clean-machine tests. Covers project selection, idle shutdown, VM-specific SSH keys, and troubleshooting. Use remote-build for automated Rust builds.
---

# Google Cloud VMs for Nub

Use the same project as [remote builds](../remote-build/SKILL.md#build-project). From the root of a Nub worktree, list the instances before choosing a VM:

```sh
PROJECT=$(env -u GIT_COMMON_DIR -u GIT_CONFIG git --git-dir=.git config --local --get-all nub.gcloudProject)
keyward --reason "nub: list the VMs" -- \
  gcloud compute instances list --project "${PROJECT:?Set nub.gcloudProject in this clone}"
```

Set `ZONE` and `NAME` from the listing for an existing VM. For a new VM, choose the zone explicitly. Check local operator instructions before starting or stopping a shared instance.

**Third-party code (registry packages, lifecycle scripts, external projects, dlx, other PMs, Node downloads) goes on a fresh VM created for the job and deleted after it**, never a standing shared instance whose disk outlives the run, and never the developer Mac. On such a throwaway Linux box, export `__NUB_DISPOSABLE_HOST=1` for the run so a debug nub's host guard allows the downloads; the guard still refuses persistent user-location writes outside the temp dir, so sandbox HOME and every XDG dir per fixture (`sandbox_user_env` in `tests/lib/host-guard.sh`). The marker has no effect on macOS and must never be set on a developer machine.

## Idle shutdown for interactive VMs

A running instance cannot extend its time budget:

```
ERROR: Max run duration cannot be changed while the instance is running.
```

Changing or removing a run limit requires stopping the instance, which kills the job. Use guest-side idle shutdown for interactive VMs instead.

- Stopping a VM saves compute charges but leaves its disk billable. Delete only disposable VMs created for the job, then verify the full instance list.
- Size Windows VMs for the job. The [Windows licence](https://docs.cloud.google.com/compute/docs/instances/windows/ms-licensing-faq) adds a per-vCPU charge.
- Automated builders in `scripts/remote-build.ts` still use a hard time limit to reclaim a VM if its launcher dies.

### Idle auto-stop — the mechanism that replaces a run-duration cap

Both creation recipes install a guest timer that powers down the VM after 30 idle minutes. A stopped instance retains its disk and can restart.

| OS | Script | Counts as busy |
|---|---|---|
| Linux | [`scripts/vm-idle/linux-startup.sh`](../../../scripts/vm-idle/linux-startup.sh), passed as the box's `startup-script` | an established connection on port 22; a `cargo`, `rustc` or `nub` process; 1-minute load above 0.2 |
| Windows | [`scripts/vm-idle/windows-startup.ps1`](../../../scripts/vm-idle/windows-startup.ps1), appended to the box's `windows-startup-script-ps1` | an established connection on port 22 or 3389; a running scheduled task in the root folder, which is how a long build runs. CPU is deliberately not a signal, because a Defender spike would keep restarting the idle window |

- **An open connection is the load-bearing check**, because an agent driving a long job over SSH holds one the whole time, and the timer must not shoot the box out from under it. It is read from the socket table: `who` lists only sessions with a terminal, so it misses `ssh host command`.
- **Tune the idle time up, never down, for a box you interact with by hand.** Thirty minutes is chosen so a poweroff never lands mid-thought. There is no run-duration backstop behind it any more, so a wedged timer means a box that bills until someone deletes it — check `instances list` when you finish with a box.

## Existing instances

Stop a shared VM only if it was started for this job and no one else is using it. Read the serial console of an unreachable instance. Check `df -h /` if file transfers fail or leave empty files.

Start a selected VM:

```sh
keyward --reason "nub: start $NAME" -- \
  gcloud compute instances start "${NAME:?}" --zone "${ZONE:?}" --project "${PROJECT:?}"
```

Stop it when the job finishes:

```sh
keyward --reason "nub: stop $NAME" -- \
  gcloud compute instances stop "${NAME:?}" --zone "${ZONE:?}" --project "${PROJECT:?}"
```

## SSH

- Connect as `nub`, not the local workstation user.
- Keep interactive VM keys in `~/.cache/nub/vm-keys/<project>/<zone>/<name>/`, separate from the keys that `remote-build --reap` cleans up. For an older VM, confirm which instance owns the original key before moving it. Never fall back to a key by name alone.
- Use `-o IdentitiesOnly=yes -o IdentityAgent=none -i "$KEY"` for every `ssh` and `scp` call. The first option alone still consults the SSH agent.
- **The external IP changes on every start** (no static IP reserved). Never hardcode it or trust a memory/skill note:
  ```sh
  KEY_DIR="$HOME/.cache/nub/vm-keys/${PROJECT:?}/${ZONE:?}/${NAME:?}"
  KEY="$KEY_DIR/id_ed25519"
  SSH_OPTS=(-i "$KEY" -o IdentitiesOnly=yes -o IdentityAgent=none
            -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=15)
  IP=$(keyward --reason "nub: look up the address of $NAME" -- \
        gcloud compute instances describe "$NAME" --zone "${ZONE:?}" --project "${PROJECT:?}" \
        --format='value(networkInterfaces[0].accessConfigs[0].natIP)')
  ssh "${SSH_OPTS[@]}" nub@"$IP" "echo ok"
  ```
- **Re-resolve the IP on every reconnect, not once per session.** A VM can be stopped out from under you mid-session and return on a different IP, so an address resolved at the top of a long run can be dead an hour later. Treat a sudden `Connection refused`/timeout on a previously-working box as "it moved" and re-read the IP before reading the serial console.
- **Always reachability-guard a VM dispatch** (`ConnectTimeout`, `timeout`), and after a fresh start retry with backoff for a few minutes — sshd (Windows especially) isn't up the instant STATUS flips RUNNING. Never let a sub-agent hang on a VM: check reachability, act, report, exit.

### Giving a Linux box a throwaway key

Reuse the key for an existing VM. On a new VM, add its public key to the instance metadata for the `nub` user:

```sh
KEY_DIR="$HOME/.cache/nub/vm-keys/${PROJECT:?}/${ZONE:?}/${NAME:?}"
KEY="$KEY_DIR/id_ed25519"
mkdir -p ~/.cache/nub/vm-keys && chmod 700 ~/.cache/nub/vm-keys
mkdir -p -m 700 "$KEY_DIR"
[ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N "" -C "$NAME" -f "$KEY"
chmod 600 "$KEY" "$KEY.pub"
keyward --reason "nub: give $NAME a throwaway SSH key" -- \
  gcloud compute instances add-metadata "$NAME" --zone "${ZONE:?}" --project "${PROJECT:?}" \
  --metadata ssh-keys="nub:$(cat "$KEY.pub")"
```

- Setting `ssh-keys` replaces the entire value. Do not overwrite the keys on a shared VM.
- A VM with a service account may require extra permissions to change metadata. Create a disposable VM without an attached account instead of widening access.

## Creating a NEW VM on demand

Use a unique name for a disposable VM. The Linux example uses `nub-linux-tmp`:

```sh
# Run from the repository root. Include the idle timer even for a short job.
NAME=nub-linux-tmp
keyward --reason "nub: create the Linux VM $NAME" -- \
gcloud compute instances create "$NAME" \
  --zone "${ZONE:?}" --project "${PROJECT:?}" \
  --machine-type e2-standard-4 \
  --image-family ubuntu-2404-lts-amd64 --image-project ubuntu-os-cloud \
  --boot-disk-size 30GB \
  --no-service-account --no-scopes \
  --metadata-from-file startup-script=scripts/vm-idle/linux-startup.sh

# Then give it a throwaway key exactly as above, with NAME=nub-linux-tmp.
```

### Windows: `ssh-keys` metadata alone does NOT get you in — provision it yourself

Windows Server requires additional SSH setup. Distinguish the failure modes before changing the VM:

| symptom | meaning |
| --- | --- |
| `Operation timed out` | OpenSSH Server is **not installed** — Windows Server 2022 does not ship it enabled, and `enable-windows-ssh=TRUE` does **not** install it |
| `Connection refused` | sshd installed but not started yet (still booting) |
| `Permission denied (publickey…)` | sshd is **up and listening**; only the key is missing |

Do it in ONE creation, with a startup script that installs sshd *and* provisions the key itself. The guest agent did not provision keys here across two resets, so **do not depend on it**:

```sh
# The box's throwaway key, made first because the script below carries its public half.
NAME=nub-win-tmp
KEY_DIR="$HOME/.cache/nub/vm-keys/${PROJECT:?}/${ZONE:?}/${NAME:?}"
KEY="$KEY_DIR/id_ed25519"
mkdir -p ~/.cache/nub/vm-keys && chmod 700 ~/.cache/nub/vm-keys
mkdir -p -m 700 "$KEY_DIR"
[ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N "" -C "$NAME" -f "$KEY"
chmod 600 "$KEY" "$KEY.pub"

cat > "$KEY_DIR/win-ssh.ps1" <<PS
Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0
Set-Service -Name sshd -StartupType Automatic
Start-Service sshd
\$pw = ConvertTo-SecureString (([guid]::NewGuid()).ToString() + '!Aa1') -AsPlainText -Force
if (-not (Get-LocalUser -Name nub -ErrorAction SilentlyContinue)) {
  New-LocalUser -Name nub -Password \$pw -PasswordNeverExpires -AccountNeverExpires
}
Add-LocalGroupMember -Group Administrators -Member nub -ErrorAction SilentlyContinue
# ⛔ An ADMIN user authenticates via administrators_authorized_keys — a key in the user's own
# ~/.ssh/authorized_keys is SILENTLY IGNORED, which is what "Permission denied" was really saying.
\$ak = 'C:\ProgramData\ssh\administrators_authorized_keys'
Set-Content -Path \$ak -Value '$(cat "$KEY.pub")' -Encoding ascii
icacls \$ak /inheritance:r
icacls \$ak /grant 'Administrators:F' /grant 'SYSTEM:F'   # sshd REFUSES a loosely-ACL'd key file
# Key only. The address is public, so passwords get guessed within the hour, and after ten wrong
# ones Windows locks the account, for the key too. Both lines: either way in takes a password.
\$cfg = 'C:\ProgramData\ssh\sshd_config'
\$off = 'PasswordAuthentication no', 'KbdInteractiveAuthentication no'
Set-Content -Path \$cfg -Value (\$off + ((Get-Content \$cfg) -notmatch '^(Password|KbdInteractive)Authentication')) -Encoding ascii
Restart-Service sshd
PS

# Run from the repo root. NOT optional: this is what powers the box off when it goes idle, and the
# licence makes this the most expensive box shape in the project. Still delete it when the job is done.
cat scripts/vm-idle/windows-startup.ps1 >> "$KEY_DIR/win-ssh.ps1"

keyward --reason "nub: create the Windows VM $NAME" -- \
gcloud compute instances create "$NAME" \
  --zone "${ZONE:?}" --project "${PROJECT:?}" \
  --machine-type e2-standard-8 \
  --image-family windows-2022 --image-project windows-cloud \
  --boot-disk-size 200GB --boot-disk-type pd-ssd \
  --no-service-account --no-scopes \
  --metadata-from-file "windows-startup-script-ps1=$KEY_DIR/win-ssh.ps1"
```

- **Budget ~10-15 minutes** from `create` to first successful SSH; first boot plus sysprep is slow, and the startup script runs partway through it. Poll rather than waiting on one attempt.
- **The default SSH shell is `cmd.exe`, not PowerShell.** A `;`-separated PowerShell one-liner dies with `Invalid argument/option - ';'`. Wrap it: `ssh … 'powershell -NoProfile -Command "…"'`.
- **Disk: 200 GB.** The image is 50 GB and gcloud warns the root partition may need manual resizing; Server 2022 resized it automatically here (179 GB free on first login). A debug box that builds nub and installs npm trees fills a 50 GB disk.
- **Read the serial console to confirm the script ran** — `get-serial-port-output … | grep windows-startup-script-ps1` shows each line's output, including `processed file: C:\ProgramData\ssh\administrators_authorized_keys`.
- **Swapping the key on an existing Windows box is unverified.** The startup script writes `administrators_authorized_keys` on boot. The Linux metadata recipe does not update that file. Use a fresh box for a new key.

### Running a LONG job (a cargo build) on a Windows box — use a scheduled task, and scp the script

A cold `cargo build --release -p nub-cli` can outlast an SSH connection. The four approaches differ in what survives disconnect:

| approach | what happened |
| --- | --- |
| `Start-Process … -WindowStyle Hidden` | ran, then **died after the dependency downloads with NO error line**. The SSH session's job object closes and takes the child with it. A vanished process with an empty log is this, not a build error. |
| multi-line PowerShell piped to `powershell -Command -` over SSH stdin | the script silently **never materialised** (`if exist … NO_BAT`). Quoting dies somewhere between zsh, ssh and PowerShell. |
| scheduled task running as **SYSTEM**, cargo via `~/.cargo/bin/cargo.exe` | `error: rustup could not choose a version of cargo to run` → `EXIT=1`. **rustup's default toolchain is per-USER**, and SYSTEM has none. |
| **scp the `.bat`, then run it as a scheduled task, calling the toolchain binary directly** | works |

```sh
# Write the .bat LOCALLY with CRLF and scp it — do NOT try to author it over SSH stdin.
printf '@echo off\r\ncd /d C:\\nub\r\nset RUSTUP_HOME=C:\\Users\\nub\\.rustup\r\nset CARGO_HOME=C:\\Users\\nub\\.cargo\r\n"C:\\Users\\nub\\.rustup\\toolchains\\stable-x86_64-pc-windows-msvc\\bin\\cargo.exe" build --release -p nub-cli > C:\\nub\\build.log 2>&1\r\necho EXIT=%%ERRORLEVEL%% >> C:\\nub\\build.log\r\n' > /tmp/dobuild.bat
scp "${SSH_OPTS[@]}" /tmp/dobuild.bat nub@"$IP":C:/nub/dobuild.bat   # SSH_OPTS from the SSH section, with NAME set to this box
# /RU SYSTEM is fine HERE because a build only needs a toolchain — never reuse this line for a measurement.
ssh "${SSH_OPTS[@]}" nub@"$IP" 'cmd /c "schtasks /Create /TN nubbuild /TR C:\nub\dobuild.bat /SC ONCE /ST 00:00 /RL HIGHEST /RU SYSTEM /F & schtasks /Run /TN nubbuild"'
# then POLL: (Get-Process cargo,rustc).Count, plus the tail of build.log
```

⛔⛔ **USE THIS FOR BUILDS ONLY — NEVER FOR A MEASUREMENT. A scheduled task runs as `SYSTEM`, and `SYSTEM` IS NOT A NORMAL USER.** For a build that costs a `PATH` fix (the rustup row above). For anything that MEASURES OS-enforced behaviour it silently changes the answer, because `SYSTEM` holds privileges an ordinary account does not — `SeCreateSymbolicLinkPrivilege` above all — and `os.homedir()` becomes `C:\Windows\system32\config\systemprofile`.

Measured 2026-08-04, and the verdict did not give it away: a build-jail package whose real failure is a refused symlink was re-measured under a SYSTEM task, produced **exactly the expected grant** with a clean control, and was reported as a validated reproduction. The artifact refuted it — the per-cell log was 1,476 bytes containing only a catalog warning naming the `systemprofile` path, and the symlink error appeared in **3 of 54** logs where the real-user CI run shows **51 of 54**. Running as `SYSTEM` had bypassed the very mechanism under test while landing on the same answer by another route.

- **`whoami` is the cheap guard.** Print it as the first line of any script whose result you will believe, and assert on it: `<host>\nub` good, `nt authority\system` void.
- **Get the right context by running through SSH itself, not a task** — an SSH session already runs as `nub`. Wrap the call in a harness-tracked background command (`run_in_background`) rather than a scheduled task: the session stays alive for hours, so the ~10-minute foreground cap that pushed you toward `schtasks` never applies. Detaching *within* the session (`Start-Process`, `nohup`-alikes) still dies to the job object — the point is that the SSH call itself is the long-lived process.
- **`schtasks /RU <user> /RP <password>` also works but needs a password you probably do not have** — the `nub` account is created with a throwaway GUID password, and `net user nub <new>` fails `The user name or password is incorrect` from a non-elevated SSH token. Prefer the SSH route.
- **Call the TOOLCHAIN binary, not the rustup shim** (`.rustup\toolchains\stable-x86_64-pc-windows-msvc\bin\cargo.exe`) so it does not matter which user rustup was configured for.
- **The scheduled task is what makes failure VISIBLE** — it redirects to a log and records `EXIT=<n>`, where the detached-process approach just disappears.
- **Toolchain prerequisites, ~15 min before any build:** VS Build Tools (`--add Microsoft.VisualStudio.Workload.VCTools --add Microsoft.VisualStudio.Component.Windows11SDK.22621 --includeRecommended`) then `rustup-init.exe -y --default-toolchain stable --profile minimal`. Verify by running `cargo --version` from its absolute path, not by trusting the installer's exit.
- **Node/git come from vendor installers**, silently: node `.msi` via `msiexec /qn`, Git-for-Windows `.exe` via `/VERYSILENT /NORESTART`. Neither is on `PATH` for an existing SSH session — read `[Environment]::GetEnvironmentVariable("Path","Machine")` or use absolute paths (`C:\Program Files\Git\cmd\git.exe`).

## Cleanup and access

Delete only the disposable VM created for this job. Remove its key after deletion succeeds:

```sh
KEY_DIR="$HOME/.cache/nub/vm-keys/${PROJECT:?}/${ZONE:?}/${NAME:?}"
keyward --reason "nub: delete $NAME" -- \
  gcloud compute instances delete "${NAME:?}" --zone "${ZONE:?}" --project "${PROJECT:?}" --quiet &&
  rm -f -- "$KEY_DIR/id_ed25519" "$KEY_DIR/id_ed25519.pub" "$KEY_DIR/win-ssh.ps1"
```

Run each `gcloud` command directly through `keyward`. Use explicit project and zone flags, not saved defaults. If access is unavailable, follow the local operator instructions rather than signing in or widening permissions.

Keep `--no-service-account --no-scopes` on both creation commands. These VMs need no Google API access.

## Gotchas

- **A RUNNING instance can be a DEAD instance — read the serial console FIRST:**
  ```sh
  keyward --reason "nub: read the serial console for $NAME" -- \
    gcloud compute instances get-serial-port-output "${NAME:?}" --zone "${ZONE:?}" --project "${PROJECT:?}" | tail -40
  ```
  A wedged box typically shows `Out of memory: Killed process (rustc)`. Serial output beats guessing "network problem."
- **Size ≥16 GB for anything that compiles the nub Rust workspace.** An e2-small (2 GB) cannot build it and will OOM-wedge. e2-standard-4 (16 GB) is the proven size.
- **Write every script you send to Windows as ASCII + CRLF.** PowerShell 5.1 reads a BOM-less script in the ANSI codepage, so a UTF-8 character anywhere in the file — an em-dash in a *comment* is the usual culprit — fails with `The string is missing the terminator`, and the error points at the **last line of the file**, not the offending one. Keep remote PowerShell ASCII-only, or emit a UTF-8 BOM.
- **`IsOutputRedirected` is always True over SSH, so the first-run TTY path is unreachable there.** Any `is_terminal()` branch silently takes the non-TTY path. Testing real console behavior on Windows needs a ConPTY harness or an interactive RDP session. (On Linux, wrap the run in `script(1)` and the TTY branch runs.)
- For automated Rust builds, use [remote-build](../remote-build/SKILL.md) for Linux and `scripts/mac-build.ts` for macOS.
- **Build on a Linux builder and scp the artifact in, rather than building on a small or Windows VM.** Running a binary needs almost no RAM. For Windows, the VM's MSVC BuildTools is often a broken shell with no `cl.exe` — cross-compile for `x86_64-pc-windows-gnu` on a Linux VM (`rustup target add …`; `apt-get install mingw-w64` if the linker is missing), strip, `scp` the `.exe`, run it. `harness = false` test binaries are self-contained and ideal for this. The Windows home dir may be `C:/Users/nub.<HOST>/`, not `C:/Users/nub`.
- **Judge results by behavioral/differential evidence** (EPERM vs success, byte counts, a before/after delta), not wall-clock — a shared VM may be contended.

## Related

- `ci-adhoc-test` — the branch-scoped CI route for macOS/Windows probes (no PR needed). Use a VM when you need an interactive box or a create-from-scratch env; use `ci-adhoc-test` when a committed probe on a real runner is enough.
- AGENTS.md's Docker section — for Linux-only checks that don't need a real cloud kernel.
