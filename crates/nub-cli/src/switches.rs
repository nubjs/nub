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
//! `every_switch_takes_pnpms_value_grammar` enforces. A switch declared only as
//! `--no-x` takes `--x[=BOOL]` the same way, with absence as its true. As in
//! nopt the last spelling of a switch decides, so each one drops the earlier
//! spellings of the same switch and of its negative. The switch of a group and that
//! of its subcommand are the same one, as in `config --json get key --json=false`.
//!
//! Each word is classified in the scope the parser itself would use for it: the
//! words kept so far are replayed through the real parser, so a value, a
//! subcommand, a global flag or a stopped flag list means here exactly what it
//! means to the parse. An attached value other than `true`, `false` or empty is
//! refused: nopt would set the switch and read the value as a stray positional,
//! which for `install` or `add` names a package to install.
//!
//! pnpm also takes every option as `--config.<name>[=<value>]`, and every setting
//! that way too. [`normalize`] spells the ones that are options of the command as
//! those, and [`take_settings`] takes the rest off the line, together with the
//! options that only spell a setting ([`setting_options`]).

use std::ffi::OsStr;

use crate::setting_options;
use aube_settings::values::to_kebab_case;
use nub_core::node::argv::{Arg, text};
use usage_rs::argv::{Command, Error, Event, Flag, Parser};

type Table = &'static Command<'static>;
type Switch = &'static Flag<'static>;

/// Rewrite the switch spellings in `words` (the command line after the program
/// name) into ones `root` declares. Words after the first positional of a
/// command named in `forwarding` belong to whatever that command runs and are
/// left alone, as is everything after a `--`.
pub(crate) fn normalize<A: Arg>(
    root: Table,
    words: &[A],
    forwarding: &[&str],
) -> Result<Vec<A>, String> {
    let mut words = words.to_vec();
    let mut read = text(&words);
    let mut out: Vec<Word<A>> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let scope = replay(root, &replayed(&out), forwarding);
        if scope.stopped {
            out.extend(words[i..].iter().map(|w| Word::plain(w.clone())));
            break;
        }
        if !scope.awaiting_value
            && let Some(option) = generic_option(&scope.flags, &read[i])
        {
            words[i] = option.clone().into();
            read[i] = option;
        }
        // nopt reads `-Pg` as `-P -g`, and so does the parser for a cluster of
        // switches. Spelled out, each letter takes part in the rewrites below,
        // and `install -Pg` reaches the routing that looks for a whole `-g`.
        if !scope.awaiting_value
            && let Some(letters) = switch_cluster(&scope.flags, &read[i])
        {
            words.splice(i..=i, letters.iter().cloned().map(A::from));
            read.splice(i..=i, letters);
            continue;
        }
        let (word, typed_word) = (&read[i], &words[i]);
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
            keep(root, &mut out, Word::plain(typed_word.clone()), forwarding);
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
                return Err(refused_value(other, &shown));
            }
        };
        if attached.is_none()
            && let Some(next) = read
                .get(i)
                .filter(|w| matches!(w.as_str(), "true" | "false"))
        {
            on = next == "true";
            i += 1;
        }
        if negated {
            on = !on;
        }
        let family = [Some(flag), partner(&scope.flags, flag)];
        out.retain(|w| {
            !w.flag
                .is_some_and(|f| family.iter().flatten().any(|&g| same_option(f, g)))
        });
        if let Some(spelling) = render(&scope.flags, flag, &typed, on) {
            keep(
                root,
                &mut out,
                Word {
                    typed: spelling.into(),
                    flag: Some(flag),
                    replayed: false,
                },
                forwarding,
            );
        }
    }
    Ok(out.into_iter().map(|w| w.typed).collect())
}

/// `words` without the settings that they name, which count for this process from here on.
pub(crate) fn take_settings<A: Arg>(
    root: Table,
    mut words: Vec<A>,
    forwarding: &[&str],
) -> Result<Vec<A>, String> {
    let settings = named_settings(root, &mut words, forwarding)?;
    let named = |(name, _): &&(String, String)| name == setting_options::IGNORE_WORKSPACE;
    if settings
        .iter()
        .rfind(named)
        .is_some_and(|(_, on)| on == "true")
    {
        crate::pm_engine::ignore_workspace();
    }
    let named = |(name, _): &&(String, String)| name == "node-options";
    if let Some((_, options)) = settings.iter().rfind(named) {
        crate::cli::hand_on_node_options(options);
    }
    aube_settings::add_global_cli_overrides(settings);
    Ok(words)
}

/// pnpm ignores a name that it doesn't know, and nothing looks one up here either. A
/// registry or a login that went ignored would send requests elsewhere, so that's an error.
fn named_settings<A: Arg>(
    root: Table,
    words: &mut Vec<A>,
    forwarding: &[&str],
) -> Result<Vec<(String, String)>, String> {
    let mut settings = Vec::new();
    let names_one = |word: &String| {
        generic(word).is_some() || setting_options::span(std::slice::from_ref(word)).is_some()
    };
    let read = text(words);
    if !read.iter().any(names_one) {
        return Ok(settings);
    }
    let mut out: Vec<Word<A>> = Vec::with_capacity(words.len());
    let mut i = 0;
    while let Some(word) = read.get(i) {
        let scope = replay(root, &replayed(&out), forwarding);
        i += 1;
        if scope.awaiting_value || scope.stopped {
            keep(
                root,
                &mut out,
                Word::plain(words[i - 1].clone()),
                forwarding,
            );
        } else if let Some((name, value)) = generic(word) {
            if name == "registry" || name.contains(':') {
                let word = word.split('=').next().unwrap_or(word);
                return Err(format!("'{word}' isn't supported here. Set it in `.npmrc`"));
            }
            if name != setting_options::IGNORE_WORKSPACE {
                settings.push((name, value.to_string()));
            }
        } else if option_width(&scope.flags, word).is_none()
            && let Some(option) = setting_options::read(&read[i - 1..])?
        {
            i += option.width - 1;
            settings.push((option.name, option.value));
        } else {
            keep(
                root,
                &mut out,
                Word::plain(words[i - 1].clone()),
                forwarding,
            );
        }
    }
    *words = out.into_iter().map(|w| w.typed).collect();
    Ok(settings)
}

/// The name in `--config.<name>[=<value>]`, in kebab case, and the value. A value stands
/// behind a `=`: after a space, two of three pnpm versions take it for a package.
fn generic(word: &str) -> Option<(String, &str)> {
    let body = word.strip_prefix("--config.")?;
    let (name, value) = body.split_once('=').unwrap_or((body, "true"));
    (!name.is_empty()).then(|| (to_kebab_case(name), value))
}

/// `word` as the option `--<name>=<value>`, if `flags` has it.
fn generic_option(flags: &[Switch], word: &str) -> Option<String> {
    let (name, value) = generic(word)?;
    let option = format!("--{name}");
    option_width(flags, &option)?;
    Some(format!("{option}={value}"))
}

/// An output word, the switch it was written for, and whether the parser
/// accepted it. A word it refuses (an unknown flag) is kept for the real parse
/// to report, but left out of the replay so it cannot hide the words after it.
struct Word<A> {
    typed: A,
    flag: Option<Switch>,
    replayed: bool,
}

impl<A> Word<A> {
    fn plain(typed: A) -> Self {
        Word {
            typed,
            flag: None,
            replayed: false,
        }
    }
}

fn replayed<A: Arg>(out: &[Word<A>]) -> Vec<A> {
    out.iter()
        .filter(|w| w.replayed)
        .map(|w| w.typed.clone())
        .collect()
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
        if let Some(positive) = name.strip_prefix("no-")
            && let Some(&flag) = flags.iter().find(|f| f.longs.contains(&positive))
        {
            return (is_switch(flag) || is_boolean_value(flag)).then_some(Spelled {
                flag,
                typed,
                attached,
                negated: true,
            });
        }
        // `--x` for a switch declared only as `--no-x`.
        let negative = format!("no-{name}");
        let &flag = flags
            .iter()
            .find(|f| is_switch(f) && f.longs.contains(&negative.as_str()))?;
        return Some(Spelled {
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

/// How many words the option `word` spans: two when the next one is its value.
/// `None` when `flags` has no such option.
pub(crate) fn option_width(flags: &[Switch], word: &str) -> Option<usize> {
    let width = |flag: Switch, attached: bool| {
        1 + usize::from(flag.takes_value && !flag.require_equals && !attached)
    };
    if let Some(body) = word.strip_prefix("--") {
        let name = body.split('=').next()?;
        return match flags.iter().find(|f| f.longs.contains(&name)) {
            Some(flag) => Some(width(flag, body.contains('='))),
            None => spelling(flags, word).map(|_| 1),
        };
    }
    // Short options share a word up to the first that takes a value, which the
    // rest of the word is.
    let letters = word.strip_prefix('-')?.as_bytes();
    for (i, letter) in letters.iter().enumerate() {
        let flag = flags.iter().find(|f| f.shorts.contains(letter))?;
        let rest = &letters[i + 1..];
        if flag.takes_value || rest.is_empty() || rest[0] == b'=' {
            return Some(width(flag, !rest.is_empty()));
        }
    }
    None
}

/// `-xyz` spelled `-x -y -z`, when every letter is a switch in scope.
fn switch_cluster(flags: &[Switch], word: &str) -> Option<Vec<String>> {
    let letters = word.strip_prefix('-')?.as_bytes();
    let switch = |b: &u8| {
        b.is_ascii_alphabetic() && flags.iter().any(|f| is_switch(f) && f.shorts.contains(b))
    };
    (letters.len() > 1 && letters.iter().all(switch))
        .then(|| letters.iter().map(|&b| format!("-{}", b as char)).collect())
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

/// Whether two flags are one option: the same flag, or a group's and that of its
/// subcommand.
fn same_option(a: Switch, b: Switch) -> bool {
    std::ptr::eq(a, b) || a.longs.iter().any(|long| b.longs.contains(long))
}

/// The other switch of a `--x`/`--no-x` (or enable/disable) pair.
fn partner(flags: &[Switch], flag: Switch) -> Option<Switch> {
    if flag.negate.is_some() {
        return None;
    }
    let negative = negative(flags, flag)?;
    let long = negative.strip_prefix("--")?;
    flags
        .iter()
        .copied()
        .find(|f| is_switch(f) && f.longs.contains(&long))
}

/// A flag given without a value that binds a field.
pub(crate) fn is_switch(flag: &Flag<'_>) -> bool {
    !flag.takes_value && flag.action == usage_rs::argv::ArgAction::Set
}

/// A flag whose value is a `bool`, like `--ignore-scripts[=BOOL]`.
pub(crate) fn is_boolean_value(flag: &Flag<'_>) -> bool {
    flag.takes_value && flag.binding_type.is_some_and(|t| t.name() == "bool")
}

fn keep<A: Arg>(root: Table, out: &mut Vec<Word<A>>, mut word: Word<A>, forwarding: &[&str]) {
    let mut words = replayed(out);
    words.push(word.typed.clone());
    word.replayed = !replay(root, &words, forwarding).refused;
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

pub(crate) fn replay(root: Table, words: &[impl AsRef<OsStr>], forwarding: &[&str]) -> Scope {
    let argv: Vec<&OsStr> = words.iter().map(AsRef::as_ref).collect();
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

pub(crate) fn refused_value(value: &str, option: &str) -> String {
    format!("invalid value '{value}' for '{option}'\n  [possible values: true, false]")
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
            let mut path = vec![sub.name.to_string()];
            out.push((cli, path.clone()));
            walk(cli, sub, &mut path, &mut out);
        }
        let roots = crate::cli_reference::engine_roots();
        let roots = roots.into_iter().filter_map(|(_, spec)| spec);
        let mut roots: Vec<Table> = roots.map(|spec| spec.root.cmd).collect();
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

    /// pnpm reads an option of a command group on either side of the
    /// subcommand. The parser does only when the option is `global`, or when
    /// the subcommands that take it declare it too, as those of `config` do.
    #[test]
    fn a_command_groups_options_parse_after_its_subcommand() {
        let mut groups = 0;
        for (root, path) in commands() {
            // The top-level tree is dispatched by hand, not as a group.
            if root.subcommands.is_empty() || !path.is_empty() {
                continue;
            }
            groups += 1;
            for flag in root.flags {
                let redeclared = root
                    .subcommands
                    .iter()
                    .any(|sub| sub.flags.iter().any(|f| f.longs == flag.longs));
                assert!(
                    flag.global || redeclared,
                    "nub {} <subcommand> --{} is refused",
                    root.name,
                    flag.longs[0]
                );
            }
        }
        assert!(groups >= 4, "saw {groups} command groups");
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
                if norm(&[&on, &format!("{on}=false")]).as_ref() != Ok(&off)
                    || norm(&[&format!("{on}=false"), &on]).as_ref() != Ok(&plain)
                {
                    fail("the last spelling does not decide".into());
                }
                if let Some(positive) = long.strip_prefix("no-")
                    && is_switch(flag)
                    && !scope.flags.iter().any(|f| f.longs.contains(&positive))
                {
                    let positive = format!("--{positive}");
                    for spelled in [
                        vec![format!("{positive}=false")],
                        vec![positive.clone(), "false".into()],
                    ] {
                        let spelled: Vec<&str> = spelled.iter().map(String::as_str).collect();
                        if norm(&spelled).as_ref() != Ok(&plain) {
                            fail(format!("{spelled:?} differs from {on}"));
                        }
                    }
                    for spelled in [
                        vec![positive.clone()],
                        vec![format!("{positive}=true")],
                        vec![positive.clone(), "true".into()],
                        vec![on.clone(), positive.clone()],
                    ] {
                        let spelled: Vec<&str> = spelled.iter().map(String::as_str).collect();
                        if norm(&spelled).as_ref() != Ok(&path) {
                            fail(format!("{spelled:?} is not the default"));
                        }
                    }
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
                for &other in scope.flags.iter().filter(|f| is_switch(f)) {
                    let (Some(&a), Some(&b)) = (flag.shorts.first(), other.shorts.first()) else {
                        continue;
                    };
                    let (a, b) = (a as char, b as char);
                    if is_switch(flag)
                        && norm(&[&format!("-{a}{b}")])
                            != norm(&[&format!("-{a}"), &format!("-{b}")])
                    {
                        fail(format!("-{a}{b} differs from -{a} -{b}"));
                    }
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

    /// pnpm takes any option and any setting as `--config.<name>`.
    #[test]
    fn a_generic_option_is_the_commands_own_or_a_setting() {
        let cli = crate::cli::Cli::command();
        let read = |list: &[&str]| {
            let mut words = normalize(cli, &words(list), &["run"])?;
            let settings = named_settings(cli, &mut words, &["run"])?;
            Ok::<_, String>((words, settings))
        };
        let settings = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let line = [
            "install",
            "--config.frozenLockfile",
            "--config.node-linker=hoisted",
            "--config.prod=false",
            "--config.strictDepBuilds=false",
            "--config.unknown",
        ];
        let known = words(&["install", "--frozen-lockfile", "--node-linker=hoisted"]);
        let rest = settings(&[("strict-dep-builds", "false"), ("unknown", "true")]);
        assert_eq!(read(&line).unwrap(), (known, rest));

        let line = [
            "run",
            "--config.store-dir=x",
            "build",
            "--config.store-dir=y",
        ];
        let known = words(&["run", "build", "--config.store-dir=y"]);
        assert_eq!(
            read(&line).unwrap(),
            (known, settings(&[("store-dir", "x")]))
        );

        // A few options are taken without a parser's knowledge, on every command.
        let line = [
            "install",
            "--store-dir",
            "../st",
            "--unsafe-perm",
            "false",
            "--network-concurrency=1",
            "--no-lockfile",
            "--strict-peer-dependencies",
        ];
        let named = settings(&[
            ("store-dir", "../st"),
            ("unsafe-perm", "false"),
            ("network-concurrency", "1"),
            ("lockfile", "false"),
            ("strict-peer-dependencies", "true"),
        ]);
        assert_eq!(read(&line).unwrap(), (words(&["install"]), named));
        // These are the value of another option, an option of the command, and a script's.
        for line in [
            ["install", "--filter", "--no-lockfile"],
            ["install", "--filter", "--config.prod=true"],
            ["run", "--aggregate-output", "build"],
            ["run", "build", "--no-lockfile"],
        ] {
            assert_eq!(read(&line).unwrap(), (words(&line), vec![]));
        }
        assert!(read(&["install", "--store-dir"]).is_err());
        assert!(read(&["install", "--lockfile=maybe"]).is_err());

        let refused = read(&[
            "run",
            "--config.@acme:registry=https://me:secret@npm.example.com",
        ]);
        let refused = refused.unwrap_err();
        assert!(read(&["run", "--config.registry=https://npm.example.com"]).is_err());
        assert!(refused.contains("'--config.@acme:registry'"), "{refused}");
        assert!(!refused.contains("secret"), "{refused}");
    }
}
