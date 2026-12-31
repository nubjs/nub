//! Differential CLI-grammar acceptance test for the install-family surface.
//!
//! SCOPE: pnpm compatibility ONLY. nub's CLI frontend targets the pnpm CLI
//! surface, not npm's — so this table asserts exactly the flag/alias/positional
//! forms that REAL pnpm accepts for these verbs, and nothing npm-specific
//! (`--omit`, `--no-save`, `-S`/`--save`, the npm `-w <name>` member selector).
//! The contract: nub accepts a form on these verbs IFF pnpm accepts it.
//!
//! WHY THIS EXISTS (the #29 / P0 blind spot). nub routes a verb through one of
//! two parsers: nub's own hand-written clap structs (`install`/`i`/`ci`/
//! `upgrade`) and the engine verbs (`add`/`remove`/`update`/… — parsed with
//! aube's `Args` types). Every historical flag/positional compat bug has lived
//! at the seam between those two parsers, and nothing crossed it: the native
//! install/ci structs had ZERO parse coverage, and the engine-verb parse test
//! only asserted what aube HAS, never what pnpm documents. `nub install -g
//! <pkg>` (#29) and `nub install <pkg>` (its strictly-more-common twin) both
//! shipped rejecting at clap because of exactly that gap.
//!
//! WHAT THIS GUARDS. A hand-curated, deliberately-WIDE table of the
//! pnpm-DOCUMENTED flag / alias / positional forms users actually type for each
//! install-family verb. Every form is grounded in pnpm's own `--help` output
//! (NOT "pnpm didn't error" — pnpm is lenient and silently accepts unknown
//! flags, a false-negative trap), so a row asserts a form pnpm documents as
//! supported. For each row we assert nub's parser ACCEPTS the grammar: spawn
//! `nub <form> --help` and FAIL iff clap emitted `unexpected argument` /
//! `unrecognized …` (its parse-reject markers). The table spans BOTH parsers in
//! one place, so the routing seam is always crossed.
//!
//! Appending `--help` makes each spawn a pure parse-then-print — clap intercepts
//! `--help` once the argv parses, so no install runs and no network is touched.
//! A runtime failure (no lockfile, bin-not-found → exit 127) is NOT a parse
//! reject and does not fail a row; only the clap reject markers do.
//!
//! A form pnpm documents but nub rejects goes in an `#[ignore]`d test that names
//! its follow-up, so the gap is documented-not-silently-missing.

mod scratch;

/// Spawn `nub <args> --help` in an isolated, network-free-ish env and return
/// whether clap REJECTED the grammar (its `unexpected argument` /
/// `unrecognized` markers). A non-reject (parse OK → help printed, or a runtime
/// error past the parser) returns `false`.
fn clap_rejected(args: &[&str]) -> (bool, String) {
    let tmp = scratch::dir().join(format!(
        "nub-grammar-{}-{}",
        std::process::id(),
        args.join("_").replace(['/', ' ', '='], "-")
    ));
    let _ = std::fs::create_dir_all(&tmp);
    // A bare manifest so the verbs that peek at package.json don't bail before
    // the parser is even exercised.
    let _ = std::fs::write(
        tmp.join("package.json"),
        r#"{"name":"t","version":"1.0.0"}"#,
    );

    let out = scratch::nub()
        .args(args)
        .arg("--help")
        .current_dir(&tmp)
        .output()
        .expect("spawn nub");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&tmp);
    let rejected = combined.contains("unexpected argument") || combined.contains("unrecognized");
    (rejected, combined)
}

/// Assert nub accepts every form in the table; on failure, name the form and
/// dump nub's output so the cause is obvious without rerunning.
fn assert_all_accepted(label: &str, rows: &[(&[&str], &str)]) {
    let mut failures = Vec::new();
    for (form, note) in rows {
        let (rejected, output) = clap_rejected(form);
        if rejected {
            failures.push(format!(
                "  nub {} → REJECTED (pnpm documents this: {note})\n    output: {}",
                form.join(" "),
                output.lines().next().unwrap_or("").trim()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{label}: {} of {} documented incumbent forms rejected by nub's parser:\n{}",
        failures.len(),
        rows.len(),
        failures.join("\n")
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// install / i — native clap struct + the install→add routing seam (A/B/C/D).
// Grounded in `pnpm install --help` and `pnpm add --help` (pnpm-only — nub's
// frontend targets the pnpm CLI surface, not npm).
// ─────────────────────────────────────────────────────────────────────────────
#[test]
fn install_family_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "install/i",
        &[
            // Bare install + the native lockfile/dep/workspace knobs (pnpm).
            (&["install"], "pnpm install"),
            (&["i"], "pnpm i (alias)"),
            (&["install", "--frozen-lockfile"], "pnpm --frozen-lockfile"),
            (
                &["install", "--no-frozen-lockfile"],
                "pnpm --no-frozen-lockfile",
            ),
            (&["install", "--fix-lockfile"], "pnpm --fix-lockfile"),
            (
                &["install", "--fix-lockfile", "--frozen-lockfile"],
                "pnpm accepts --fix-lockfile beside a frozen flag",
            ),
            (
                &["install", "--prefer-frozen-lockfile"],
                "pnpm --prefer-frozen-lockfile",
            ),
            (&["install", "-P"], "pnpm -P / --prod"),
            (&["install", "--prod"], "pnpm --prod"),
            (&["install", "-D"], "pnpm -D / --dev (dev only)"),
            (&["install", "--ignore-scripts"], "pnpm --ignore-scripts"),
            (
                &["install", "--shamefully-hoist"],
                "pnpm --shamefully-hoist",
            ),
            // The pnpmfile trio (`pnpm install --help`, `installing/commands/src/install.ts`).
            // Naming a path is also the remedy nub's own "pnpmfile ignored"
            // warning offers a non-pnpm-incumbent project, so a missing flag
            // here makes nub advertise something it rejects.
            (
                &["install", "--pnpmfile", "h.cjs"],
                "pnpm --pnpmfile <path>",
            ),
            (
                &["install", "--global-pnpmfile", "h.cjs"],
                "pnpm --global-pnpmfile <path>",
            ),
            (&["install", "--ignore-pnpmfile"], "pnpm --ignore-pnpmfile"),
            (
                &["install", "--pnpmfile", "h.cjs", "express"],
                "pnpm install --pnpmfile <path> <pkg> (routes through add)",
            ),
            (&["install", "--no-optional"], "pnpm --no-optional"),
            (&["install", "--offline"], "pnpm --offline"),
            (&["install", "--prefer-offline"], "pnpm --prefer-offline"),
            (&["install", "--lockfile-only"], "pnpm --lockfile-only"),
            (&["install", "-r"], "pnpm -r / --recursive"),
            (&["install", "-F", "foo"], "pnpm -F <pattern>"),
            (&["install", "--filter", "foo"], "pnpm --filter <pattern>"),
            (&["install", "-C", "/tmp"], "pnpm -C / --dir <dir>"),
            // Output-verbosity flags (#179) — pnpm's reporter/silent/loglevel.
            (&["install", "--silent"], "pnpm --silent"),
            (&["install", "-s"], "pnpm -s (silent short)"),
            (
                &["install", "--reporter", "silent"],
                "pnpm --reporter silent",
            ),
            (
                &["install", "--reporter=append-only"],
                "pnpm --reporter append-only",
            ),
            (
                &["install", "--reporter=default"],
                "pnpm --reporter default",
            ),
            (
                &["install", "--loglevel", "error"],
                "pnpm --loglevel <level>",
            ),
            (&["install", "--loglevel=debug"], "pnpm --loglevel=debug"),
            // A/B/C — pnpm install <pkg> routes through `add` (the P0 + save flags).
            (
                &["install", "express"],
                "pnpm install <pkg> adds to deps (P0)",
            ),
            (&["i", "lodash"], "pnpm i <pkg> (P0)"),
            (&["install", "express", "lodash"], "multiple package specs"),
            // pnpm add save flags — both the lowercase pnpm shorts and the long
            // forms (aube's uppercase shorts are translated/forwarded).
            (
                &["install", "express", "-D"],
                "aube -D (save-dev short) forwards",
            ),
            (&["install", "express", "-d"], "pnpm -d / --save-dev"),
            (&["install", "express", "--save-dev"], "pnpm --save-dev"),
            (&["install", "express", "-e"], "pnpm -e / --save-exact"),
            (&["install", "express", "--save-exact"], "pnpm --save-exact"),
            (
                &["install", "express", "--save-prefix", "~"],
                "pnpm --save-prefix",
            ),
            (&["install", "express", "-o"], "pnpm -o / --save-optional"),
            (
                &["install", "express", "--save-optional"],
                "pnpm --save-optional",
            ),
            (&["install", "express", "--save-peer"], "pnpm --save-peer"),
            (&["install", "express", "--save-types"], "pnpm --save-types"),
            (
                &["install", "express", "--no-save-types"],
                "pnpm --no-save-types",
            ),
            (&["install", "express", "-p"], "pnpm -p / --save-prod"),
            (&["install", "express", "--save-prod"], "pnpm --save-prod"),
            (
                &["install", "express", "-P"],
                "pnpm -P on an add (save to deps, default)",
            ),
            (&["install", "express", "-g"], "pnpm install -g <pkg> (#29)"),
            (&["install", "express", "--global"], "pnpm --global"),
            (
                &["install", "express", "-w"],
                "pnpm -w / --workspace-root (boolean)",
            ),
        ],
    );
}

// D — leading global flags before an install-family verb (pnpm `-r install`).
#[test]
fn leading_global_flags_before_install_family() {
    assert_all_accepted(
        "leading-flag order",
        &[
            (&["-r", "install"], "pnpm -r install"),
            (&["-r", "i"], "pnpm -r i"),
            (&["-F", "foo", "install"], "pnpm -F <pattern> install"),
            (
                &["--filter", "foo", "install"],
                "pnpm --filter <pattern> install",
            ),
            (&["-r", "ci"], "pnpm -r ci"),
            (&["-r", "update"], "pnpm -r update"),
            (&["-r", "dedupe"], "pnpm -r dedupe"),
            (&["-r", "add", "foo"], "pnpm -r add <pkg>"),
            (&["-r", "remove", "foo"], "pnpm -r remove <pkg>"),
            // Sanity: the original run/exec normalization still holds.
            (&["-r", "run", "build"], "pnpm -r run <script> (unchanged)"),
        ],
    );
}

// Leading global flags before a READ-ONLY/info verb (`-r list`, `--filter x
// why`). pnpm runs `pnpm -r <info-verb>` / `pnpm --filter <x> <info-verb>` as
// the canonical recursive/filtered query; nub must reorder the leading flags so
// the verb dispatches to the PM engine. The grammar table above can't guard
// this: appending `--help` short-circuits to the help page BEFORE dispatch, so
// it never exercises the routing. Here we dispatch for real (no `--help`) and
// assert the verb reached the engine — i.e. the file-runner crash markers
// (`Cannot find module 'list'`, `node: bad option: --filter`) are ABSENT. (Bug:
// the info family was omitted from the leading-flag reorder set, so these fell
// through to the Node file-runner.)
#[test]
fn leading_global_flags_before_info_verb_reach_engine() {
    // Run `nub <args>` in an isolated, manifest-bearing workspace (no `--help`)
    // and return whether the verb fell through to the Node file-runner — keyed
    // on the crash markers that path emits. Engine dispatch (even when it then
    // bails on a missing lockfile) never emits these.
    fn fell_through_to_file_runner(args: &[&str]) -> (bool, String) {
        let tmp = scratch::dir().join(format!(
            "nub-route-{}-{}",
            std::process::id(),
            args.join("_").replace(['/', ' ', '='], "-")
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let _ = std::fs::write(
            tmp.join("package.json"),
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        );
        let _ = std::fs::create_dir_all(tmp.join("packages/a"));
        let _ = std::fs::write(
            tmp.join("packages/a/package.json"),
            r#"{"name":"a","version":"1.0.0"}"#,
        );

        let out = scratch::nub()
            .args(args)
            .current_dir(&tmp)
            .output()
            .expect("spawn nub");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(&tmp);
        // The file-runner is Node: a verb misrouted to it as a module/flag dies
        // in the CJS loader or with a Node bad-option error.
        let crashed = combined.contains("Cannot find module")
            || combined.contains("node: bad option")
            || combined.contains("internal/modules/cjs/loader");
        (crashed, combined)
    }

    let rows: &[(&[&str], &str)] = &[
        (&["-r", "list"], "pnpm -r list"),
        (&["--recursive", "list"], "pnpm --recursive list"),
        (&["-r", "ls"], "pnpm -r ls (alias)"),
        (&["--filter", "a", "list"], "pnpm --filter <x> list"),
        (&["-F", "a", "why", "a"], "pnpm -F <x> why <pkg>"),
        (
            &["--silent", "--filter", "a", "--color=never", "list"],
            "pnpm --silent --filter <x> --color=never list",
        ),
        (&["-r", "why", "a"], "pnpm -r why <pkg>"),
        (&["-r", "outdated"], "pnpm -r outdated"),
        (&["-r", "licenses"], "pnpm -r licenses"),
        (&["-r", "audit"], "pnpm -r audit"),
        (&["--json", "list"], "pnpm --json list"),
        (&["--depth", "1", "list"], "pnpm --depth 1 list"),
        (
            &["--frozen-lockfile", "install"],
            "pnpm --frozen-lockfile install",
        ),
    ];

    let mut failures = Vec::new();
    for (form, note) in rows {
        let (crashed, output) = fell_through_to_file_runner(form);
        if crashed {
            failures.push(format!(
                "  nub {} → fell through to the file-runner (pnpm: {note})\n    output: {}",
                form.join(" "),
                output.lines().next().unwrap_or("").trim()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "leading-flag-before-info-verb: {} of {} forms misrouted to the Node file-runner:\n{}",
        failures.len(),
        rows.len(),
        failures.join("\n")
    );
}

/// An option the command doesn't have is refused by Nub, by name, wherever it is
/// written. Node, which reads the options ahead of a file, never sees it.
#[test]
fn an_option_the_command_lacks_is_refused_by_name() {
    for command in [
        &["install"][..],
        &["run", "hi"],
        &["dlx", "tool"],
        &["create", "app"],
        &["config", "get", "registry"],
        &["watch", "app.ts"],
        &["help", "install"],
        &["node", "ls"],
        &["pm", "which"],
        &["agent", "docs"],
        &["global", "config", "list"],
    ] {
        let out = scratch::nub()
            .arg("--bogus")
            .args(command)
            .current_dir(scratch::dir())
            .output()
            .expect("spawn nub");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unexpected argument '--bogus' found"),
            "nub --bogus {}: {stderr}",
            command.join(" ")
        );
        assert_eq!(out.status.code(), Some(2), "nub --bogus {command:?}");
    }
}

// `nub ci` — pnpm `ci` (clean-install). pnpm 11 implements `ci` as `clean` +
// `install --frozen-lockfile` and re-exports install's whole option table
// (`cliOptionsTypes`/`shorthands` in `pnpm/src/cmd/cleanInstall.ts`), so the
// dep-axis flags come with it: `pnpm ci -P` skips devDependencies, `-D` keeps
// only them. pnpm 10's `ci` is a stub that throws `ERR_PNPM_CI_NOT_IMPLEMENTED`
// and takes no options at all, so its rejections carry no grammar signal — nub
// tracks the pnpm 11 surface here.
#[test]
fn ci_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "ci",
        &[
            (&["ci"], "pnpm ci (clean-install)"),
            (&["ci", "--prod"], "pnpm ci --prod"),
            (&["ci", "-P"], "pnpm ci -P"),
            (&["ci", "--production"], "pnpm ci --production"),
            (&["ci", "--dev"], "pnpm ci --dev"),
            (&["ci", "-D"], "pnpm ci -D"),
            (&["ci", "--ignore-scripts"], "pnpm --ignore-scripts"),
            (&["ci", "--no-optional"], "pnpm --no-optional"),
            (&["ci", "-r"], "pnpm -r ci"),
            (&["ci", "-F", "foo"], "pnpm -F <pattern>"),
            // Output-verbosity flags (#179).
            (&["ci", "--silent"], "pnpm --silent"),
            (&["ci", "--reporter=silent"], "pnpm --reporter silent"),
            (&["ci", "--loglevel=error"], "pnpm --loglevel <level>"),
        ],
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Engine verbs — the other side of the routing seam. Each parses with aube's
// own `Args` + nub's `EngineGlobals`. Grounded in `pnpm <verb> --help` (the CLI
// surface nub targets).
// ─────────────────────────────────────────────────────────────────────────────
#[test]
fn engine_add_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "add",
        &[
            (&["add", "foo"], "pnpm add <pkg>"),
            (&["a", "foo"], "pnpm a (alias)"),
            (&["add", "foo", "bar"], "multiple specs"),
            (&["add", "foo", "-D"], "pnpm -D / --save-dev"),
            (&["add", "foo", "--save-dev"], "pnpm --save-dev"),
            (&["add", "foo", "-E"], "pnpm -E / --save-exact"),
            (&["add", "foo", "--save-exact"], "pnpm --save-exact"),
            (&["add", "--save-prefix", "~", "foo"], "pnpm --save-prefix"),
            (&["add", "foo", "--save-prefix="], "pnpm --save-prefix"),
            (&["add", "foo", "--tilde"], "pnpm --tilde"),
            (&["add", "foo", "-O"], "pnpm -O / --save-optional"),
            (&["add", "foo", "--save-optional"], "pnpm --save-optional"),
            (&["add", "foo", "--save-peer"], "pnpm --save-peer"),
            (&["add", "foo", "-P"], "pnpm -P / --save-prod"),
            (&["add", "foo", "--save-prod"], "pnpm --save-prod"),
            (&["add", "foo", "--save-types"], "pnpm --save-types"),
            (&["add", "foo", "--no-save-types"], "pnpm --no-save-types"),
            (&["add", "foo", "--no-save"], "pnpm --no-save"),
            (&["add", "foo", "-g"], "pnpm -g / --global"),
            (&["add", "foo", "--global"], "pnpm --global"),
            (&["add", "foo", "-w"], "pnpm -w (add to workspace root)"),
            (&["add", "foo", "--workspace-root"], "pnpm --workspace-root"),
            (&["add", "foo", "--workspace"], "pnpm --workspace"),
            (&["add", "foo", "-r"], "pnpm -r"),
            (&["add", "foo", "-F", "bar"], "pnpm -F <pattern>"),
            (&["add", "foo", "--ignore-scripts"], "pnpm --ignore-scripts"),
            // The pnpmfile trio again (`installing/commands/src/add.ts:48,65`).
            // Reachable from `install` too, since `nub install <pkg>` routes
            // here — so a gap on `add` makes `install --pnpmfile <p> <pkg>`
            // fail while the same flag without a package works.
            (
                &["add", "foo", "--pnpmfile", "h.cjs"],
                "pnpm add --pnpmfile <path>",
            ),
            (
                &["add", "foo", "--global-pnpmfile", "h.cjs"],
                "pnpm add --global-pnpmfile <path>",
            ),
            (
                &["add", "foo", "--ignore-pnpmfile"],
                "pnpm add --ignore-pnpmfile",
            ),
            (&["add", "foo", "--offline"], "pnpm add --offline"),
            (
                &["add", "foo", "--prefer-offline"],
                "pnpm add --prefer-offline",
            ),
            // Output-verbosity flags (#179), forwarded via EngineGlobals.
            (&["add", "foo", "--silent"], "pnpm --silent"),
            (&["add", "foo", "-s"], "pnpm -s (silent short)"),
            (
                &["add", "foo", "--reporter=silent"],
                "pnpm --reporter silent",
            ),
            (
                &["add", "foo", "--loglevel=warn"],
                "pnpm --loglevel <level>",
            ),
        ],
    );
}

#[test]
fn engine_remove_update_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "remove/update",
        &[
            // remove + its aliases (pnpm: rm, uninstall, un).
            (&["remove", "foo"], "pnpm remove <pkg>"),
            (&["rm", "foo"], "pnpm rm (alias)"),
            (&["uninstall", "foo"], "pnpm uninstall (alias)"),
            (&["un", "foo"], "pnpm un (alias)"),
            (&["remove", "foo", "-g"], "pnpm remove -g"),
            (&["remove", "foo", "-D"], "remove from devDependencies"),
            (&["remove", "foo", "-w"], "pnpm -w"),
            (
                &["remove", "foo", "--workspace-root"],
                "pnpm --workspace-root",
            ),
            (
                &["remove", "foo", "--workspace"],
                "Nub's earlier name for -w",
            ),
            (&["remove", "foo", "-r"], "pnpm -r remove"),
            (
                &["remove", "foo", "--lockfile-only"],
                "pnpm remove --lockfile-only",
            ),
            (&["remove", "foo", "--offline"], "pnpm 12 remove --offline"),
            (
                &["remove", "foo", "--prefer-offline"],
                "pnpm 12 remove --prefer-offline",
            ),
            // update + its aliases / flags.
            (&["update", "foo"], "pnpm update <pkg>"),
            (&["up", "foo"], "pnpm up (alias)"),
            (&["update"], "pnpm update (all)"),
            (&["update", "-g"], "pnpm update -g"),
            (&["update", "--latest"], "pnpm --latest"),
            (&["update", "-L"], "pnpm -L / --latest"),
            (&["update", "-i"], "pnpm -i (interactive)"),
            (&["update", "-r"], "pnpm -r update"),
            (&["update", "-w"], "pnpm -w"),
            (&["update", "--workspace-root"], "pnpm --workspace-root"),
            (&["update", "foo", "--workspace"], "pnpm --workspace"),
            (&["update", "--offline"], "pnpm update --offline"),
            (
                &["update", "--prefer-offline"],
                "pnpm update --prefer-offline",
            ),
        ],
    );
}

#[test]
fn engine_misc_verbs_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "dedupe/link/why/ls/audit/outdated/import",
        &[
            (&["dedupe"], "pnpm dedupe"),
            (&["dedupe", "-r"], "pnpm -r dedupe"),
            (&["dedupe", "--offline"], "pnpm dedupe --offline"),
            (
                &["dedupe", "--prefer-offline"],
                "pnpm dedupe --prefer-offline",
            ),
            (
                &["dedupe", "--ignore-scripts"],
                "pnpm dedupe --ignore-scripts",
            ),
            (&["link", "foo"], "pnpm link <dir>"),
            (&["unlink", "foo"], "pnpm unlink"),
            (&["why", "foo"], "pnpm why <pkg>"),
            (&["outdated"], "pnpm outdated"),
            (&["outdated", "-r"], "pnpm -r outdated"),
            (&["ls"], "pnpm ls"),
            (&["list"], "pnpm list (alias)"),
            (&["ls", "-g"], "pnpm ls -g"),
            (&["ls", "--depth", "0"], "pnpm ls --depth <n>"),
            (&["ls", "--depth=0"], "pnpm ls --depth=<n>"),
            (&["ls", "-r"], "pnpm -r ls"),
            (&["audit"], "pnpm audit"),
            (&["audit", "--fix"], "pnpm audit --fix"),
            (&["import"], "pnpm import (lockfile migration)"),
        ],
    );
}

#[test]
fn exec_dlx_grammar_accepts_documented_forms() {
    assert_all_accepted(
        "exec/dlx",
        &[
            (&["exec", "eslint"], "pnpm exec <bin> (local)"),
            (&["dlx", "cowsay"], "pnpm dlx <pkg>"),
            (
                &["dlx", "--package", "cowsay", "cowsay"],
                "pnpm dlx --package <pkg>",
            ),
            (
                &["dlx", "-p", "cowsay", "cowsay"],
                "pnpm dlx -p (aube's --package short)",
            ),
            // `x` is the short alias of `dlx` (bun's `bun x`): it must accept the
            // exact same fetch-and-run grammar, including the `-p`/`--package`
            // value-flag binding.
            (&["x", "cowsay"], "nub x <pkg> (dlx alias)"),
            (
                &["x", "-p", "cowsay", "cowsay"],
                "nub x -p (dlx alias, --package short)",
            ),
        ],
    );
}
