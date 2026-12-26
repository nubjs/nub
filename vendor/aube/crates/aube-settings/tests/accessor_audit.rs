//! Workspace-level audit: every declared setting has a reader.
//!
//! `values::resolved` in this crate lives in a `pub mod` of a library crate,
//! so rustc's `dead_code` lint never fires on an unused accessor, and a setting
//! can be declared, documented, listed by `config list` and read by nothing.
//! This test recovers that lint at `cargo test` time, for the whole table:
//!
//! - a setting is read through its generated `resolved::<name>` accessor, or
//!   through `resolved::<name>_explicit`, which returns `None` for an unset one, or
//! - `settings.toml` says who reads it instead, one `readBy` entry per declared
//!   source, and the code each entry names is really there.
//!
//! The second half is per source and checked against the code because prose was
//! not enough: `ignoreScripts` carried an opt-out flag and a comment naming
//! two readers, neither of which existed, so a project that turned scripts off
//! in `.npmrc` still ran them.

// `all_unfiltered`, not `all`: this audit is about the TABLE, so it must see
// every entry regardless of which ones a given embedder declares inert.
use aube_settings::meta::{ReadBy, SettingMeta, all_unfiltered};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Locate the workspace root by walking up from this crate's manifest.
/// `CARGO_MANIFEST_DIR` points at `crates/aube-settings`, so two
/// parents gets us to the workspace root without needing
/// `cargo_metadata` as a dev-dep.
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("aube-settings must live two levels below the workspace root")
        .to_path_buf()
}

/// Collect every `.rs` file under `crates/` except the ones in
/// `aube-settings/src/` and this audit file itself. `aube-settings/src/`
/// is where the accessors are *defined*, and this file is where the
/// auditor lives — neither counts as "a caller exists". We still walk
/// other files under `aube-settings/tests/` since test-only callers
/// are valid proof of wiring.
///
/// Skipping this file also prevents docstring comments that reference
/// accessor names (e.g. explaining the word-boundary probe with a
/// literal `resolved::<name>` example) from registering as false
/// matches in either direction of the audit.
///
/// `target/` is skipped via name match so we don't pull in generated
/// files that would hide real gaps behind matches in
/// `settings_resolved.rs` itself.
fn collect_rs_files(dir: &Path, skip_src: &Path, skip_file: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "target" || path == skip_src {
                continue;
            }
            collect_rs_files(&path, skip_src, skip_file, out);
        } else if path.extension().is_some_and(|e| e == "rs") && path != skip_file {
            out.push(path);
        }
    }
}

/// A source file with its comment lines dropped: a reader that only a comment
/// mentions is the failure this audit exists to catch.
fn code_without_comments(path: &Path) -> String {
    let Ok(source) = fs::read_to_string(path) else {
        return String::new();
    };
    let mut code = String::with_capacity(source.len());
    for line in source.lines() {
        if !line.trim_start().starts_with("//") {
            code.push_str(line);
            code.push('\n');
        }
    }
    code
}

/// Every `.rs` file outside the accessors' own crate sources, as one string.
fn workspace_code() -> String {
    let root = workspace_root();
    let crates_dir = root.join("crates");
    let self_src = crates_dir.join("aube-settings").join("src");
    let self_file = root.join(file!());
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &self_src, &self_file, &mut files);
    assert!(
        !files.is_empty(),
        "walked {} and found no .rs files — workspace layout assumption is wrong",
        crates_dir.display()
    );
    files.iter().map(|f| code_without_comments(f)).collect()
}

/// Mirror `build.rs::snake_case` exactly. Keeping this duplicated
/// (rather than re-exported from the build script) is deliberate: if
/// someone changes the generator's conversion rule, this test should
/// keep the *old* rule and fail loudly, forcing the author to think
/// about the mapping before silently renaming every accessor.
fn snake_case(name: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '-' || c == '_' || c == '.' {
            if !out.ends_with('_') {
                out.push('_');
            }
            prev_lower = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c);
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out
}

/// Search `corpus` for a `resolved::<accessor>` call, treating the
/// accessor name as a whole identifier rather than a substring. A
/// plain `corpus.contains("resolved::ci")` would match
/// `resolved::ci_timeout` and hide a real missing-caller regression. We require the character immediately following the
/// accessor name to be something that can't continue a Rust
/// identifier — end-of-input, whitespace, `(`, `,`, `;`, `)`, `:`
/// (for path separators in rarer forms like `resolved::foo::bar`),
/// etc. Everything non-alphanumeric-and-not-`_` counts as a boundary.
fn corpus_has_accessor_call(corpus: &str, accessor: &str) -> bool {
    let probe = format!("resolved::{accessor}");
    corpus.match_indices(&probe).any(
        |(idx, _)| match corpus[idx + probe.len()..].chars().next() {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && c != '_',
        },
    )
}

/// The source kinds `settings.toml` declares for a setting, by their TOML name.
fn declared_sources(s: &SettingMeta) -> BTreeSet<&'static str> {
    [
        ("cli", s.cli_flags),
        ("env", s.env_vars),
        ("npmrc", s.npmrc_keys),
        ("workspaceYaml", s.workspace_yaml_keys),
    ]
    .into_iter()
    .filter(|(_, spellings)| !spellings.is_empty())
    .map(|(source, _)| source)
    .collect()
}

/// What is wrong with how `s` says it is read, given the workspace's code and
/// a lookup for one file's code.
fn reader_problems(s: &SettingMeta, corpus: &str, code_of: impl Fn(&str) -> String) -> Vec<String> {
    let accessor = snake_case(s.name);
    let name = s.name;
    let has_caller = corpus_has_accessor_call(corpus, &accessor)
        || corpus_has_accessor_call(corpus, &format!("{accessor}_explicit"));
    if s.read_by.is_empty() {
        return if has_caller {
            Vec::new()
        } else {
            vec![format!(
                "{name}: nothing calls resolved::{accessor}() and no `readBy` names another reader"
            )]
        };
    }
    let mut problems = Vec::new();
    if has_caller {
        problems.push(format!(
            "{name}: resolved::{accessor}() has a caller, so `readBy` is out of date; drop it"
        ));
    }
    let declared = declared_sources(s);
    let named: BTreeSet<&str> = s.read_by.iter().map(|(source, _)| *source).collect();
    if declared != named {
        problems.push(format!(
            "{name}: declares sources {declared:?} but `readBy` covers {named:?}"
        ));
    }
    for (source, reader) in s.read_by {
        if let ReadBy::Code { file, code } = reader
            && !code_of(file).contains(code)
        {
            problems.push(format!(
                "{name}: `readBy.{source}` names `{code}`, which is not in crates/{file}"
            ));
        }
    }
    problems
}

#[test]
fn every_setting_has_a_reader() {
    let corpus = workspace_code();
    let crates_dir = workspace_root().join("crates");
    let code_of = |file: &str| code_without_comments(&crates_dir.join(file));
    let problems: Vec<String> = all_unfiltered()
        .iter()
        .flat_map(|s| reader_problems(s, &corpus, code_of))
        .collect();
    assert!(
        problems.is_empty(),
        "\n{}\n\nRead the setting through `aube_settings::resolved::<name>(ctx)`, or say in \
         settings.toml who reads each source instead: `readBy.<source> = {{ file, code }}`, or \
         `{{ nothing = \"why\" }}` for one that is accepted and inert.\n",
        problems.join("\n")
    );
}

/// The audit reports each way a setting can lose its reader. `ignoreScripts`
/// shipped as the second case, with a comment standing in for the code.
#[test]
fn the_audit_catches_a_setting_without_a_reader() {
    let setting = |read_by| SettingMeta {
        read_by,
        ..*all_unfiltered()
            .iter()
            .find(|s| s.name == "ignoreScripts")
            .expect("ignoreScripts is declared")
    };
    const READER: ReadBy = ReadBy::Code {
        file: "reader.rs",
        code: "read_it()",
    };
    const ALL: &[(&str, ReadBy)] = &[
        ("cli", READER),
        ("env", READER),
        ("npmrc", READER),
        ("workspaceYaml", READER),
    ];
    let problems = |read_by, corpus: &str, file: &str| {
        reader_problems(&setting(read_by), corpus, |_| file.to_string())
    };

    assert_eq!(problems(&[], "", "").len(), 1, "no accessor, no readBy");
    assert_eq!(problems(ALL, "", "").len(), 4, "the named code is gone");
    assert_eq!(
        problems(&ALL[..1], "", "read_it()").len(),
        1,
        "a source left out"
    );
    assert_eq!(
        problems(ALL, "resolved::ignore_scripts(ctx)", "read_it()").len(),
        1,
        "an accessor caller makes readBy stale"
    );
    assert!(problems(ALL, "", "read_it()").is_empty());
    assert!(problems(&[], "resolved::ignore_scripts(ctx)", "").is_empty());
    assert!(problems(&[], "resolved::ignore_scripts_explicit(ctx)", "").is_empty());
}

/// Lock in the word-boundary behavior of `corpus_has_accessor_call`
/// with the specific prefix-collision pairs that exist in
/// `settings.toml` today. A plain `corpus.contains("resolved::hoist")`
/// would be satisfied by `resolved::hoist_pattern(…)` alone — if the
/// `hoist` setting lost its real caller, the audit would then
/// silently pass. These tests fail loudly if the probe ever regresses
/// back to unanchored substring matching.
///
/// Cases mirror the real accessor-name overlaps in the workspace as
/// of this commit:
///   - `hoist` vs `hoist_pattern` / `hoist_workspace_packages`
///   - `lockfile` vs `lockfile_include_tarball_url`
///   - `side_effects_cache` vs `side_effects_cache_readonly`
///   - `git_branch_lockfile` vs `merge_git_branch_lockfiles_branch_pattern`
///
/// The last pair is actually disjoint under `contains` too (the
/// prefix doesn't start at `resolved::`), but including it here keeps
/// the check aligned with the review comment that called them out.
#[cfg(test)]
mod probe_unit_tests {
    use super::corpus_has_accessor_call;

    #[test]
    fn shorter_accessor_not_satisfied_by_longer_prefix_caller() {
        for (shorter, longer) in [
            ("hoist", "resolved::hoist_pattern(ctx)"),
            ("hoist", "resolved::hoist_workspace_packages(ctx)"),
            ("lockfile", "resolved::lockfile_include_tarball_url(ctx)"),
            (
                "side_effects_cache",
                "resolved::side_effects_cache_readonly(ctx)",
            ),
            (
                "git_branch_lockfile",
                "resolved::merge_git_branch_lockfiles_branch_pattern(ctx)",
            ),
        ] {
            assert!(
                !corpus_has_accessor_call(longer, shorter),
                "probe `resolved::{shorter}` was falsely satisfied by `{longer}` — \
                 the word-boundary check in corpus_has_accessor_call regressed to \
                 a substring match."
            );
        }
    }

    #[test]
    fn real_bare_call_is_satisfied() {
        // Sanity: a real call site with each of the delimiters we
        // expect in the wild (`(`, `;`, `,`, whitespace, `:` for a
        // `resolved::foo::BAR` nested reference, end-of-input) all
        // qualify as a valid match. Any of these failing would mean
        // the audit misses legitimate callers.
        for caller in [
            "resolved::hoist(ctx)",
            "resolved::hoist (ctx)",
            "resolved::hoist;",
            "let f = resolved::hoist,",
            "use aube_settings::resolved::hoist\n",
            "resolved::hoist::MAX_FOO",
            "resolved::hoist",
        ] {
            assert!(
                corpus_has_accessor_call(caller, "hoist"),
                "probe `resolved::hoist` should have matched `{caller}` but \
                 corpus_has_accessor_call returned false"
            );
        }
    }

    #[test]
    fn underscore_suffix_blocks_match() {
        // `_` is specifically excluded from boundary chars because it
        // continues a Rust identifier. This test pins that down so a
        // "simpler" refactor to `!c.is_ascii_alphanumeric()` alone
        // (dropping the `c != '_'` clause) fails loudly.
        assert!(!corpus_has_accessor_call("resolved::ci_timeout", "ci"));
        assert!(!corpus_has_accessor_call(
            "resolved::lockfile_v2",
            "lockfile"
        ));
    }
}
