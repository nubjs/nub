//! The value grammar pnpm gives every boolean switch, applied to a command
//! line before nub's parser binds it.
//!
//! pnpm reads switches through nopt, which accepts `--x=true|false`, `-x=false`,
//! a detached `true`/`false` right after the switch, and `--no-x` for any `x`.
//! The parser accepts none of these, and it silently discards an attached value,
//! so `--prod=false` used to mean `--prod`. [`normalize`] rewrites each spelling
//! into one the command's own table declares. A false switch becomes its declared
//! negative (`negate`, or a `--no-x` sibling), or disappears when it has none,
//! because absence is then what false means. A switch whose absence would leave
//! a setting in charge needs a declared negative, which
//! `every_switch_takes_pnpms_value_grammar` enforces.
//!
//! Each word is classified in the scope the parser itself would use for it: the
//! words kept so far are replayed through the real parser, so a value, a
//! subcommand, a global flag or a stopped flag list means here exactly what it
//! means to the parse. An attached value other than `true`, `false` or empty is
//! refused: nopt would set the switch and read the value as a stray positional,
//! which for `install` or `add` names a package to install.

use usage_rs::argv::{Command, Error, Event, Flag, Parser};

type Table = &'static Command<'static>;
type Switch = &'static Flag<'static>;

/// Rewrite the switch spellings in `words` (the command line after the program
/// name) into ones `root` declares. Words after the first positional of a
/// command named in `forwarding` belong to whatever that command runs and are
/// left alone, as is everything after a `--`.
pub(crate) fn normalize(
    root: Table,
    words: &[String],
    forwarding: &[&str],
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(words.len());
    // The words the parser accepted, replayed to find each next word's scope.
    // A word it refuses (an unknown flag) is kept in `out` for the real parse to
    // report, but left out of the replay so it cannot hide the words after it.
    let mut kept: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let scope = replay(root, &kept, forwarding);
        if scope.stopped {
            out.extend_from_slice(&words[i..]);
            break;
        }
        let word = &words[i];
        i += 1;
        let spelled = if scope.awaiting_value {
            None
        } else {
            spelling(&scope.flags, word)
        };
        let Some(Spelled {
            flag,
            typed,
            attached,
            negated,
        }) = spelled
        else {
            keep(root, &mut out, &mut kept, word.clone(), forwarding);
            continue;
        };
        let mut on = match attached {
            // nopt reads an empty value as the bare switch.
            None | Some("true" | "") => true,
            Some("false") => false,
            Some(other) => {
                let shown = if typed.starts_with("--") {
                    typed.clone()
                } else {
                    format!("--{}", flag.longs.first().copied().unwrap_or(flag.name))
                };
                return Err(format!(
                    "invalid value '{other}' for '{shown}'\n  [possible values: true, false]"
                ));
            }
        };
        if attached.is_none()
            && let Some(next) = words
                .get(i)
                .filter(|w| matches!(w.as_str(), "true" | "false"))
        {
            on = next == "true";
            i += 1;
        }
        if negated {
            on = !on;
        }
        if let Some(word) = render(&scope.flags, flag, &typed, on) {
            keep(root, &mut out, &mut kept, word, forwarding);
        }
    }
    Ok(out)
}

/// A word naming a switch in scope: the flag, the spelling typed without any
/// `=value`, the attached value, and whether the spelling was a negation.
struct Spelled<'w> {
    flag: Switch,
    typed: String,
    attached: Option<&'w str>,
    negated: bool,
}

fn spelling<'w>(flags: &[Switch], word: &'w str) -> Option<Spelled<'w>> {
    if let Some(body) = word.strip_prefix("--") {
        let (name, attached) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (body, None),
        };
        if name.is_empty() {
            return None;
        }
        let typed = format!("--{name}");
        if let Some(&flag) = flags.iter().find(|f| f.longs.contains(&name)) {
            // A value-taking flag keeps the parser's own reading, unless its value
            // is a boolean, which nopt also lets follow detached.
            return (is_switch(flag) || is_boolean_value(flag)).then_some(Spelled {
                flag,
                typed,
                attached,
                negated: false,
            });
        }
        if let Some(&flag) = flags.iter().find(|f| f.negate == Some(name)) {
            return Some(Spelled {
                flag,
                typed,
                attached,
                negated: true,
            });
        }
        let positive = name.strip_prefix("no-")?;
        let &flag = flags.iter().find(|f| f.longs.contains(&positive))?;
        return (is_switch(flag) || is_boolean_value(flag)).then_some(Spelled {
            flag,
            typed,
            attached,
            negated: true,
        });
    }
    // A single short switch, alone or with `=value`. A cluster is the parser's.
    let rest = word.strip_prefix('-')?;
    let (&letter, tail) = rest.as_bytes().split_first()?;
    let attached = match tail {
        [] => None,
        [b'=', ..] => Some(&rest[2..]),
        _ => return None,
    };
    let &flag = flags.iter().find(|f| f.shorts.contains(&letter))?;
    is_switch(flag).then(|| Spelled {
        flag,
        typed: word[..2].to_string(),
        attached,
        negated: false,
    })
}

/// The word that gives `flag` the value `on`, or `None` when leaving it out does.
fn render(flags: &[Switch], flag: Switch, typed: &str, on: bool) -> Option<String> {
    let long = flag.longs.first().copied().unwrap_or(flag.name);
    if is_boolean_value(flag) {
        return Some(format!("--{long}={on}"));
    }
    if on {
        // The spelling the user typed, unless it was a negation of this flag.
        let positive = flag.shorts.iter().any(|&s| typed.as_bytes() == [b'-', s])
            || typed
                .strip_prefix("--")
                .is_some_and(|n| flag.longs.contains(&n));
        return Some(if positive {
            typed.to_string()
        } else {
            format!("--{long}")
        });
    }
    negative(flags, flag)
}

/// The declared spelling that sets `flag` false: its `negate`, the `--no-x`
/// switch beside `--x` (or `--x` beside `--no-x`), or the `--disable-x` beside
/// `--enable-x` (and back).
pub(crate) fn negative(flags: &[Switch], flag: Switch) -> Option<String> {
    if let Some(negate) = flag.negate {
        return Some(format!("--{negate}"));
    }
    let named = |name: &str| {
        flags
            .iter()
            .any(|f| is_switch(f) && f.longs.contains(&name))
    };
    flag.longs.iter().find_map(|long| {
        let opposite = if let Some(positive) = long.strip_prefix("no-") {
            positive.to_string()
        } else if let Some(feature) = long.strip_prefix("enable-") {
            format!("disable-{feature}")
        } else if let Some(feature) = long.strip_prefix("disable-") {
            format!("enable-{feature}")
        } else {
            format!("no-{long}")
        };
        named(&opposite).then(|| format!("--{opposite}"))
    })
}

/// A flag given without a value that binds a field.
pub(crate) fn is_switch(flag: &Flag<'_>) -> bool {
    !flag.takes_value && flag.action == usage_rs::argv::ArgAction::Set
}

/// A flag whose value is a `bool`, like `--ignore-scripts[=BOOL]`.
pub(crate) fn is_boolean_value(flag: &Flag<'_>) -> bool {
    flag.takes_value && flag.binding_type.is_some_and(|t| t.name() == "bool")
}

fn keep(
    root: Table,
    out: &mut Vec<String>,
    kept: &mut Vec<String>,
    word: String,
    forwarding: &[&str],
) {
    kept.push(word.clone());
    if replay(root, kept, forwarding).refused {
        kept.pop();
    }
    out.push(word);
}

/// Where the parser stands after binding `words`.
pub(crate) struct Scope {
    /// The flags it would look a next word up in.
    pub(crate) flags: Vec<Switch>,
    /// The last word was a flag still waiting for its value.
    awaiting_value: bool,
    /// Flags are over: a `--`, an argument that forwards the rest, or the first
    /// positional of a forwarding command.
    stopped: bool,
    /// The parse failed on the last word.
    refused: bool,
}

pub(crate) fn replay(root: Table, words: &[String], forwarding: &[&str]) -> Scope {
    let argv: Vec<&std::ffi::OsStr> = words.iter().map(std::ffi::OsStr::new).collect();
    let mut parser = Parser::new(root, &argv);
    let (mut awaiting_value, mut refused, mut positional) = (false, false, false);
    while let Some(event) = parser.next_event() {
        match event {
            Ok(Event::Command(_)) => positional = false,
            Ok(Event::Arg { .. }) => positional = true,
            Ok(_) => {}
            Err(Error::MissingFlagValue { .. }) => awaiting_value = true,
            Err(_) => refused = true,
        }
    }
    let stopped =
        parser.flags_stopped() || (positional && forwarding.contains(&parser.command().name));
    Scope {
        flags: parser.flags_in_scope().collect(),
        awaiting_value,
        stopped,
        refused,
    }
}

/// A refused value, worded as the parser words its own usage errors.
pub(crate) fn usage_error(message: &str) -> String {
    format!("error: {message}\n\nFor more information, try '--help'.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    /// Every table a verb is parsed against, with the words that select the
    /// command under test: each subcommand of the top-level tree that dispatch
    /// parses, and the root each engine verb's own dispatch parses with.
    fn commands() -> Vec<(Table, Vec<String>)> {
        fn walk(
            root: Table,
            cmd: Table,
            path: &mut Vec<String>,
            out: &mut Vec<(Table, Vec<String>)>,
        ) {
            for sub in cmd.subcommands {
                path.push(sub.name.to_string());
                out.push((root, path.clone()));
                walk(root, sub, path, out);
                path.pop();
            }
        }
        let cli = crate::cli::Cli::command();
        let mut out = Vec::new();
        for sub in cli.subcommands {
            // `nub node` is its own hand-parsed group, never this parser's.
            if sub.name != "node" {
                let mut path = vec![sub.name.to_string()];
                out.push((cli, path.clone()));
                walk(cli, sub, &mut path, &mut out);
            }
        }
        use crate::pm_engine::publish_family::ROOT_PROBE;
        ROOT_PROBE.set(Some(Vec::new()));
        for spec in crate::pm_engine::ENGINE_VERBS {
            let _ = crate::pm_engine::dispatch_verb(spec, spec.canonical, &[], "pnpm");
        }
        let mut roots = ROOT_PROBE.take().expect("the probe was set");
        roots.sort_by_key(|root| std::ptr::from_ref(*root) as usize);
        roots.dedup_by_key(|root| std::ptr::from_ref(*root) as usize);
        assert!(
            roots.len() > 20,
            "the probe saw {} engine roots",
            roots.len()
        );
        out.extend(roots.into_iter().map(|root| (root, Vec::new())));
        out
    }

    /// A bool setting the switch also sets, so leaving the switch out leaves
    /// that setting in charge rather than meaning false.
    fn setting_behind(long: &str) -> Option<&'static str> {
        aube_settings::meta::all()
            .find(|s| {
                s.type_ == "bool"
                    && s.cli_flags
                        .iter()
                        .chain(s.npmrc_keys)
                        .any(|k| k.trim_start_matches('-') == long)
            })
            .map(|s| s.name)
    }

    #[test]
    fn every_switch_takes_pnpms_value_grammar() {
        // The settings Nub reads, not every one the engine declares.
        crate::pm_engine::identity::register();
        let mut problems = Vec::new();
        let mut checked = 0;
        for (root, path) in commands() {
            let scope = replay(root, &path, &[]);
            let here = |extra: &[&str]| -> Vec<String> {
                path.iter().cloned().chain(words(extra)).collect()
            };
            let norm = |extra: &[&str]| normalize(root, &here(extra), &[]);
            let shown = if path.is_empty() {
                root.name.to_string()
            } else {
                path.join(" ")
            };
            for &flag in &scope.flags {
                if !(is_switch(flag) || is_boolean_value(flag)) {
                    continue;
                }
                let Some(&long) = flag.longs.first() else {
                    continue;
                };
                let on = format!("--{long}");
                let mut fail = |what: String| problems.push(format!("{shown} {on}: {what}"));
                checked += 1;
                let Ok(off) = norm(&[&format!("{on}=false")]) else {
                    fail("`=false` refused".into());
                    continue;
                };
                if replay(root, &off, &[]).refused {
                    fail(format!("`=false` became {off:?}, which the parser refuses"));
                }
                let plain = norm(&[&on]).unwrap();
                if norm(&[&format!("{on}=true")]).as_ref() != Ok(&plain) {
                    fail("`=true` differs from the bare switch".into());
                }
                for spelled in [
                    vec![on.clone(), "false".into()],
                    vec![format!("--no-{long}")],
                ] {
                    let spelled: Vec<&str> = spelled.iter().map(String::as_str).collect();
                    if long.starts_with("no-") && spelled.len() == 1 {
                        continue;
                    }
                    if norm(&spelled).as_ref() != Ok(&off) {
                        fail(format!("{spelled:?} differs from `=false`"));
                    }
                }
                if norm(&[&on, "true"]).as_ref() != Ok(&plain) {
                    fail("a detached `true` differs from the bare switch".into());
                }
                if norm(&[&format!("{on}=yes")]).is_ok() {
                    fail("`=yes` accepted".into());
                }
                if norm(&[&format!("{on}=")]).as_ref() != Ok(&plain) {
                    fail("an empty value differs from the bare switch".into());
                }
                if is_switch(flag) && norm(&[&on, "pkg"]).as_ref() != Ok(&here(&[&on, "pkg"])) {
                    fail("swallowed the word after it".into());
                }
                for &short in flag.shorts {
                    let short = format!("-{}", short as char);
                    if norm(&[&format!("{short}=false")]).as_ref() != Ok(&off)
                        || norm(&[&format!("{short}=true")]) != norm(&[&short])
                    {
                        fail(format!("{short}=true|false differs from the long form"));
                    }
                }
                if let Some(setting) = setting_behind(long)
                    && off == path
                {
                    fail(format!(
                        "`=false` drops the switch, leaving `{setting}` in charge"
                    ));
                }
            }
        }
        assert!(checked > 200, "only {checked} switches were checked");
        assert!(
            problems.is_empty(),
            "{} problems:\n{}",
            problems.len(),
            problems.join("\n")
        );
    }

    #[test]
    fn words_after_a_forwarded_positional_are_left_alone() {
        let cli = crate::cli::Cli::command();
        let argv = words(&[
            "run",
            "--if-present=true",
            "build",
            "--if-present=false",
            "-r",
            "false",
        ]);
        assert_eq!(
            normalize(cli, &argv, &["run"]).unwrap(),
            words(&[
                "run",
                "--if-present",
                "build",
                "--if-present=false",
                "-r",
                "false"
            ])
        );
        let argv = words(&["install", "--", "--prod=false"]);
        assert_eq!(normalize(cli, &argv, &[]).unwrap(), argv);
    }
}
