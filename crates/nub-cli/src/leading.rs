//! Options written ahead of a command, as in `nub --frozen-lockfile install`.
//!
//! pnpm takes an option of a command on either side of it, and Nub's own parsers
//! want the command first. [`command_first`] puts it there. Which words are
//! options, and which are the values of one, it reads off the tables those parsers
//! use, so an option added to a command is taken ahead of it too.
//!
//! The same place on the line belongs to Node, whose options come ahead of a file.
//! So a line changes only when a command follows its options, and a word that is
//! the value of a Node option (`--conditions import app.ts`) is not a command.

use std::path::Path;

use nub_core::node::argv::{Arg, text};
use usage_rs::argv::{Command, Flag};

use crate::cli::{Cli, GROUPS, SUBCOMMANDS};
use crate::pm_engine::{ENGINE_VERBS, lookup_verb};
use crate::setting_options;
use crate::switches::option_width;

type Table = &'static Command<'static>;

/// An option Nub reads itself, ahead of a command or a file (the scan in
/// `cli::run_nub`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnOption {
    Color,
    Cwd,
    EnvFile,
    EnvFileIfExists,
    /// Ends the options: what follows is code for Node.
    Eval,
    Help,
    LogLevel,
    LongHelp,
    NoCheck,
    NoColor,
    NoEnvFile,
    Node,
    Reporter,
    Silent,
    Verbose,
    Version,
    Watch,
}

impl OwnOption {
    /// The option `word` spells, with the value attached to it.
    pub(crate) fn read(word: &str) -> Option<(Self, Option<&str>)> {
        let (name, value) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word, None),
        };
        let option = match name {
            "--color" => Self::Color,
            "--cwd" => Self::Cwd,
            "--env-file" => Self::EnvFile,
            "--env-file-if-exists" => Self::EnvFileIfExists,
            "-e" | "--eval" | "-p" | "--print" | "-pe" => Self::Eval,
            "-h" => Self::Help,
            "--loglevel" => Self::LogLevel,
            "--help" => Self::LongHelp,
            "--no-check" | "--no-install" => Self::NoCheck,
            "--no-color" => Self::NoColor,
            "--no-env-file" => Self::NoEnvFile,
            "--node" => Self::Node,
            "--reporter" => Self::Reporter,
            "--silent" | "-s" => Self::Silent,
            // `--show-warnings` is the older spelling.
            "--verbose" | "--show-warnings" => Self::Verbose,
            "--version" | "-v" | "-V" => Self::Version,
            "--watch" => Self::Watch,
            _ => return None,
        };
        let fits = match option {
            Self::Color | Self::Cwd | Self::EnvFile | Self::EnvFileIfExists => true,
            Self::LogLevel | Self::Reporter => true,
            Self::Eval | Self::Help | Self::LongHelp | Self::NoColor => value.is_none(),
            // A switch takes `=true` and `=false`, as it does after the command.
            Self::NoCheck | Self::NoEnvFile | Self::Node | Self::Silent => is_boolean(value),
            Self::Verbose | Self::Version | Self::Watch => is_boolean(value),
        };
        fits.then_some((option, value))
    }

    /// Whether the next word is the value, when none is attached.
    pub(crate) fn takes_next_word(self) -> bool {
        matches!(
            self,
            Self::Cwd | Self::EnvFile | Self::EnvFileIfExists | Self::LogLevel | Self::Reporter
        )
    }
}

fn is_boolean(value: Option<&str>) -> bool {
    matches!(value, None | Some("true" | "false"))
}

/// Whether `word` names one of Nub's commands.
fn is_command(word: &str) -> bool {
    SUBCOMMANDS.contains(&word) || lookup_verb(word).is_some()
}

/// `words` with the command ahead of the options written before it, or `None` for
/// a line that stays as it is: it starts with its command, has none, or is Node's.
pub(crate) fn command_first<A: Arg>(words: &[A]) -> Option<Vec<A>> {
    let args = text(words);
    if !args.first()?.starts_with('-') {
        return None;
    }
    let mut readings = (1..args.len())
        .filter(|&at| is_command(&args[at]))
        .filter_map(|at| lead_with(words, &args, at));
    let first = readings.next()?;
    // `--workspace` takes a value for `run` and none for `add`, so in `--workspace
    // add run build` both words can be the command. `add` is the value there.
    let last = readings.rfind(|reading| !reading.unknown);
    last.unwrap_or(first).line
}

/// Where a line names a script in the place of a command, as in `-r test`. pnpm runs that script.
/// Nub reads the line as one for Node, so a name counts only behind options that `run` has, and
/// where Node finds nothing to load by it.
pub(crate) fn script_place(args: &[String]) -> Option<ScriptPlace> {
    let run = [String::from("run")];
    let (at, reading) = (1..args.len())
        .filter(|&at| !args[at].starts_with('-'))
        .find_map(|at| {
            let line = [&args[..at], &run, &args[at..]].concat();
            Some((at, lead_with(&line, &line, at)?))
        })?;
    let name = &args[at];
    let path = Path::new(name);
    // What `-r` names is a package, unless it is a path. That is no script, and the check of
    // the file saves a run with `-r ./setup.ts` from reading the whole workspace.
    let is_nodes = if args[at - 1] == "-r" && !name.starts_with('.') && !path.is_absolute() {
        let cwd = std::env::current_dir().ok()?;
        let paths = std::env::var_os("NODE_PATH").unwrap_or_default();
        let mut dirs = cwd
            .ancestors()
            .map(|dir| dir.join("node_modules"))
            .chain(std::env::split_paths(&paths));
        dirs.any(|dir| names_a_file(&dir.join(name)))
            || cwd.ancestors().any(|dir| dir.join(".pnp.cjs").is_file())
    } else {
        names_a_file(path)
    };
    let dir = reading.cwd.unwrap_or_default();
    (!reading.unknown && !is_nodes).then_some(ScriptPlace { at, dir })
}

pub(crate) struct ScriptPlace {
    pub(crate) at: usize,
    /// The folder that the options name, or the current one if empty.
    pub(crate) dir: String,
}

struct Reading<A> {
    /// The command first, or `None` when the line stays as it is.
    line: Option<Vec<A>>,
    cwd: Option<String>,
    /// Whether the command lacks one of the options.
    unknown: bool,
}

/// `words`, whose text is `args`, read with the word at `at` as the command. `None` when it
/// can't be: a word before it is no option, or it is the value of one.
fn lead_with<A: Arg>(words: &[A], args: &[String], at: usize) -> Option<Reading<A>> {
    let (flags, end) = scope(args, at);
    // The options the scan reads stay ahead, in between the ones that move.
    let (mut ahead, mut moved) = (Vec::new(), Vec::new());
    let mut cwd = None;
    let (mut has_dir, mut unknown) = (false, false);
    let mut i = 0;
    while i < at {
        let word = args[i].as_str();
        // `-i` is Node's, although `update` has it.
        if !word.starts_with('-') || matches!(word, "-" | "--" | "-i") {
            return None;
        }
        // `-C <dir>` and `--dir <dir>` become `--cwd <dir>`, which every command
        // honors. Behind the command they are an option not every one has.
        let (name, value) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word, None),
        };
        // Code for Node, as behind `-e`, in the spellings `OwnOption` leaves out.
        if matches!(name, "--eval" | "--print" | "--no-print") {
            return None;
        }
        if matches!(name, "-C" | "--dir") {
            let typed = match value {
                Some(dir) => dir.to_string().into(),
                None => words[i + 1].clone(),
            };
            ahead.extend(["--cwd".to_string().into(), typed]);
            (cwd, has_dir) = (value.or(Some(&args[i + 1])), true);
            i += if value.is_some() { 1 } else { 2 };
            continue;
        }
        let own = OwnOption::read(word);
        let known = option_width(&flags, word).or_else(|| setting_options::span(&args[i..at]));
        // `run` has a reporter that the other commands lack, so a command with the
        // option reads it itself.
        let moves = |option| match option {
            OwnOption::Node | OwnOption::Watch => true,
            OwnOption::Reporter => known.is_some(),
            _ => false,
        };
        if let Some((option, value)) = own
            && !moves(option)
        {
            if option == OwnOption::Eval {
                return None;
            }
            let end = i + 1 + usize::from(option.takes_next_word() && value.is_none());
            if option == OwnOption::Cwd {
                cwd = value.or(Some(&args[end - 1]));
            }
            ahead.extend_from_slice(&words[i..end]);
            i = end;
            continue;
        }
        // The commands that run something have `--node`, not all in their table.
        // `-r` right ahead of a command is never Node's.
        let ours = matches!(own, Some((OwnOption::Node, _))) || word == "-r";
        unknown |= known.is_none() && !ours;
        let mut width = known.unwrap_or_else(|| unknown_width(&args[i..]));
        // pnpm lets a switch's value follow it (see `switches`).
        if known == Some(1)
            && value.is_none()
            && i + 1 < at
            && matches!(args[i + 1].as_str(), "true" | "false")
        {
            width = 2;
        }
        moved.extend_from_slice(&words[i..i + width]);
        i += width;
    }
    if i > at {
        return None;
    }
    // With an option the command lacks, the line may be Node's, for a file named
    // like a command. Without that file it is a mistake for the command to report.
    // Node 18, 20 and 26 run the tests in a directory given to `--test`.
    let node_runs_it = || {
        let path = Path::new(cwd.unwrap_or("")).join(&args[at]);
        names_a_file(&path) || (path.is_dir() && args[..at].iter().any(|word| word == "--test"))
    };
    let stays = (moved.is_empty() && !has_dir) || (unknown && node_runs_it());
    let line = (!stays).then(|| [&ahead, &words[at..end], &moved, &words[end..]].concat());
    let cwd = cwd.map(str::to_string);
    Some(Reading { line, cwd, unknown })
}

/// The options of the command at `at`, and where its name ends: behind the name of
/// a subcommand, which takes the options of its group too.
fn scope(args: &[String], at: usize) -> (Vec<&'static Flag<'static>>, usize) {
    let mut flags = Vec::new();
    let mut end = at + 1;
    let mut table = command_table(&args[at]);
    while let Some(here) = table {
        flags.extend(here.flags);
        table = args.get(end).and_then(|word| subcommand(here, word));
        end += usize::from(table.is_some());
    }
    // `install <package>` is `add <package>`.
    if matches!(args[at].as_str(), "install" | "i") {
        flags.extend(command_table("add").map_or(&[][..], |add| add.flags));
    }
    (flags, end)
}

/// The table `command` is parsed against. `None` for one that reads its own words.
pub(crate) fn command_table(command: &str) -> Option<Table> {
    if GROUPS.contains(&command) {
        return None;
    }
    match lookup_verb(command) {
        Some(verb) => verb.table.map(|table| table()),
        None => subcommand(Cli::command(), command),
    }
}

pub(crate) fn subcommand(table: Table, name: &str) -> Option<Table> {
    let named = |command: &&Table| command.name == name || command.aliases.contains(&name);
    table.subcommands.iter().find(named).copied()
}

/// How many words an option that isn't the command's spans. Another command's
/// reading comes before Node's, so that the parser gets to refuse `--depth 1` for
/// a command without it.
fn unknown_width(words: &[String]) -> usize {
    let native = Cli::command().subcommands.iter().copied();
    let engine = ENGINE_VERBS.iter().filter_map(|verb| Some(verb.table?()));
    native
        .chain(engine)
        .find_map(|command| option_width(command.flags, &words[0]))
        .unwrap_or_else(|| nub_core::node::argv::option_width(words, 0))
}

/// Whether Node could run `path` as written: a file, one with its extension left
/// off, or a directory with an entry.
fn names_a_file(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "js", "json", "node", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx",
    ];
    let with_extension = |path: &Path| {
        EXTENSIONS
            .iter()
            .any(|extension| path.with_extension(extension).is_file())
    };
    path.is_file()
        || with_extension(path)
        || path.join("package.json").is_file()
        || with_extension(&path.join("index"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    fn moved(line: &str) -> Option<String> {
        command_first(&words(line)).map(|line| line.join(" "))
    }

    /// Every command with its table, under each name it answers to.
    fn commands() -> Vec<(&'static str, Table)> {
        let engine = ENGINE_VERBS
            .iter()
            .flat_map(|verb| std::iter::once(&verb.canonical).chain(verb.aliases));
        SUBCOMMANDS
            .iter()
            .chain(engine)
            .filter_map(|name| Some((*name, command_table(name)?)))
            .collect()
    }

    #[test]
    fn a_command_goes_ahead_of_its_options() {
        for (line, want) in [
            ("-r run build", "run -r build"),
            ("--filter foo run build", "run --filter foo build"),
            ("--filter=foo run build", "run --filter=foo build"),
            ("-r -F x exec tsc", "exec -r -F x tsc"),
            ("-rF x exec tsc", "exec -rF x tsc"),
            ("--node run build", "run --node build"),
            ("--node dlx cowsay", "dlx --node cowsay"),
            ("--frozen-lockfile install", "install --frozen-lockfile"),
            ("-P i", "i -P"),
            ("--prod false install", "install --prod false"),
            ("--no-optional install", "install --no-optional"),
            ("--save-dev install pkg", "install --save-dev pkg"),
            ("-Dw add pkg", "add -Dw pkg"),
            ("--depth 1 list", "list --depth 1"),
            ("--store-dir add install", "install --store-dir add"),
            ("--no-lockfile add pkg", "add --no-lockfile pkg"),
            ("--json view pkg version", "view --json pkg version"),
            (
                "--package a --package=b -c dlx a|b",
                "dlx --package a --package=b -c a|b",
            ),
            // A value spelled like a command is still a value.
            ("--filter install run build", "run --filter install build"),
            ("--workspace add run build", "run --workspace add build"),
            ("--workspace add config", "add --workspace config"),
            // An option of a group works behind its subcommand, and one of the
            // subcommand only there.
            (
                "--registry u dist-tag ls pkg",
                "dist-tag ls --registry u pkg",
            ),
            ("--json config get key", "config get --json key"),
            // What Nub reads ahead of any command stays there.
            (
                "-s --filter a --color=always run build",
                "-s --color=always run --filter a build",
            ),
            (
                "-C a --loglevel error run build",
                "--cwd a --loglevel error run build",
            ),
            (
                "--frozen-lockfile --help install",
                "--help install --frozen-lockfile",
            ),
            // `run` has a reporter that the other commands lack.
            ("--reporter=ndjson run build", "run --reporter=ndjson build"),
            ("--reporter silent add pkg", "add --reporter silent pkg"),
            // The command refuses an option it doesn't have.
            ("--bogus install", "install --bogus"),
            ("--depth 1 install", "install --depth 1"),
            ("--inspect run build", "run --inspect build"),
            ("--conditions dev run build", "run --conditions dev build"),
            ("--bogus node ls", "node --bogus ls"),
        ] {
            assert_eq!(moved(line).as_deref(), Some(want), "nub {line}");
        }
    }

    #[test]
    fn a_line_without_a_command_behind_its_options_stays() {
        for line in [
            "run -r build",
            "--silent run build",
            "app.ts --frozen-lockfile install",
            "--bogus app.ts install",
            "--inspect app.ts install",
            "--conditions import app.ts",
            "--import run app.ts",
            "--silent -r app.ts",
            // A switch of `remove`, so `web` is no value and no command.
            "--workspace web remove pkg",
            "-- install",
            "- install",
            "--frozen-lockfile",
        ] {
            assert_eq!(moved(line), None, "nub {line}");
        }
    }

    /// `-p`, `-i`, `-c`, `-C`, `-r` and `-e` are options of Node too.
    #[test]
    fn a_letter_node_has_keeps_its_meaning() {
        for letter in ["-p", "-i", "-c", "-C", "-r", "-e"] {
            for file in ["./install", "run.ts", "add.js", "install/index.js"] {
                for line in [
                    format!("{letter} {file}"),
                    format!("{letter} ./x.js {file}"),
                    format!("--silent {letter} {file}"),
                    format!("{letter} {file} install"),
                ] {
                    // `-C <dir>` ahead of a command is a directory, whatever its name.
                    if letter != "-C" || !line.ends_with("install") {
                        assert_eq!(moved(&line), None, "nub {line}");
                    }
                }
            }
        }
        for (line, want) in [
            ("-p install", None),
            ("-p 1 install", None),
            ("-i update", None),
            ("-e run", None),
            ("-e 1 install", None),
            ("--eval=1 install", None),
            ("--print=1 1 install", None),
            ("--no-print 1 install", None),
            ("-c dlx cowsay", Some("dlx -c cowsay")),
            ("-C run install", Some("--cwd run install")),
            ("-r install", Some("install -r")),
            // Behind the command each is the command's own.
            ("update -i", None),
            ("add -p pkg", None),
            ("dlx -c cowsay", None),
            ("list -C a", None),
            ("install -r", None),
            ("install -e pkg", None),
        ] {
            assert_eq!(moved(line).as_deref(), want, "nub {line}");
        }
    }

    #[test]
    fn a_file_named_like_a_command_stays_nodes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("check.js"), "").unwrap();
        std::fs::create_dir(dir.path().join("config")).unwrap();
        std::fs::write(dir.path().join("config/index.ts"), "").unwrap();
        std::fs::create_dir(dir.path().join("store")).unwrap();
        let ahead = |rest: &str| {
            let mut line = vec!["--cwd".to_string(), dir.path().display().to_string()];
            line.extend(words(rest));
            command_first(&line).map(|line| line[2..].join(" "))
        };
        assert_eq!(ahead("--inspect check"), None);
        assert_eq!(ahead("--trace-warnings config"), None);
        assert_eq!(ahead("-c check"), None);
        assert_eq!(ahead("--inspect pack").as_deref(), Some("pack --inspect"));
        // Only `--test` has a use for a directory without an entry.
        assert_eq!(ahead("--test store"), None);
        assert_eq!(ahead("--test --test-name-pattern=a store"), None);
        assert_eq!(ahead("--test cache").as_deref(), Some("cache --test"));
        assert_eq!(ahead("--inspect store").as_deref(), Some("store --inspect"));
        assert_eq!(ahead("-r check").as_deref(), Some("check -r"));
        // An option of the command's own is not Node's.
        assert_eq!(ahead("--json check").as_deref(), Some("check --json"));
    }

    #[test]
    fn every_option_of_every_command_goes_ahead_of_it() {
        let mut problems = Vec::new();
        let mut checked = 0;
        for (command, table) in commands() {
            for flag in table.flags {
                let longs = flag.longs.iter().map(|long| format!("--{long}"));
                let shorts = flag
                    .shorts
                    .iter()
                    .map(|&short| format!("-{}", short as char));
                for option in longs.chain(shorts) {
                    let own = OwnOption::read(&option).map(|(option, _)| option);
                    let stays = own
                        .is_some_and(|own| !matches!(own, OwnOption::Node | OwnOption::Reporter));
                    if stays || matches!(option.as_str(), "-C" | "--dir" | "-i") {
                        continue;
                    }
                    let mut line = vec![option];
                    if option_width(table.flags, &line[0]) == Some(2) {
                        line.push("install".to_string());
                    }
                    line.push(command.to_string());
                    checked += 1;
                    if command_first(&line).is_none_or(|moved| moved[0] != command) {
                        problems.push(format!("nub {}", line.join(" ")));
                    }
                }
            }
        }
        assert!(checked > 500, "only {checked} options were checked");
        assert!(
            problems.is_empty(),
            "stayed ahead:\n{}",
            problems.join("\n")
        );
    }

    /// Commands that each had a list of their own drifted apart, and a value that
    /// worked ahead of `run` was refused by it.
    #[test]
    fn every_reporter_option_reads_the_same_list() {
        let list = std::any::type_name::<crate::pm_engine::output::Reporter>();
        let mut checked = 0;
        for (command, table) in commands() {
            for flag in table.flags {
                if flag.longs.contains(&"reporter") {
                    let read = flag.binding_type.map(|ty| ty.name());
                    assert_eq!(read, Some(list), "nub {command} --reporter");
                    checked += 1;
                }
            }
        }
        assert!(checked > 10, "only {checked} commands have a reporter");
    }

    /// A long option Node shares with a command takes a value in both or neither,
    /// so a line for one is never misread as a line for the other.
    #[test]
    fn a_command_and_node_agree_on_which_options_take_a_value() {
        for (command, table) in commands() {
            for long in table.flags.iter().flat_map(|flag| flag.longs) {
                let option = format!("--{long}");
                let node = nub_core::node::argv::option_width(&[option.clone(), "x".into()], 0);
                let ours = option_width(table.flags, &option);
                assert!(node == 1 || ours == Some(2), "nub {command} {option}");
            }
        }
    }

    /// The registry names the table each verb's own dispatch parses against.
    #[test]
    fn every_verb_parses_against_the_table_it_names() {
        use crate::pm_engine::publish_family::ROOT_PROBE;
        for verb in ENGINE_VERBS {
            ROOT_PROBE.set(Some(Vec::new()));
            let _ = crate::pm_engine::dispatch_verb(verb, verb.canonical, &[], "pnpm");
            let parsed = ROOT_PROBE.take().expect("the probe was set");
            let named = verb.table.map(|table| table());
            let same = match (parsed.first().map(|spec| spec.root.cmd), named) {
                (None, None) => true,
                (Some(root), Some(named)) => {
                    std::ptr::eq(root, named)
                        || root.subcommands.iter().any(|sub| std::ptr::eq(*sub, named))
                }
                _ => false,
            };
            assert!(same, "nub {} parses against another table", verb.canonical);
        }
    }
}
