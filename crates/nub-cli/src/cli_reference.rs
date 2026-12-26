//! Holds the docs' CLI reference, and the two hand-written `nub` help pages, to
//! the CLI's own definitions.
//!
//! `docs/content/docs/cli.mdx` owns its order, its `##` groups and the prose
//! under each. Everything below a command's `###` heading, and every table on
//! the page, is rendered here from the metadata each parser carries. The test
//! fails when the two differ, and `make cli-reference` rewrites the page.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use usage_rs::spec::{ArgMeta, CommandMeta, FlagMeta, Spec};

use crate::pm_engine::{ENGINE_VERBS, VerbSpec, present::rewrite_help};

type Meta = &'static CommandMeta<'static>;

/// Spellings whose whole meaning is a command documented under another name:
/// that command, what to type, and what it stands for.
const SHORTHANDS: &[(&str, &str, &str)] = &[
    (
        "nub install",
        "nub install <package>...",
        "nub add <package>...",
    ),
    ("nub list", "nub la", "nub list --long"),
    ("nub list", "nub ll", "nub list --long"),
    (
        "nub config",
        "nub config [options]",
        "nub config list [options]",
    ),
    ("nub config", "nub get <key>", "nub config get <key>"),
    (
        "nub config",
        "nub set <key> <value>",
        "nub config set <key> <value>",
    ),
    (
        "nub config",
        "nub global config <command>",
        "nub config <command> --global",
    ),
];

struct Shared {
    heading: &'static str,
    /// What a command that takes these options calls them.
    name: &'static str,
    meta: fn() -> Meta,
}

/// The option groups many commands flatten, each documented once.
macro_rules! shared_options {
    ($($root:ident, $heading:tt, $name:tt, [$($field:ident: $flags:ty),+];)+) => {
        $(
            #[derive(usage_rs::Cli)]
            #[usage(name = "nub")]
            #[allow(dead_code)]
            struct $root {
                $(#[usage(flatten)] $field: $flags,)+
            }
        )+
        const SHARED: &[Shared] = &[
            $(Shared { heading: $heading, name: $name, meta: || $root::spec().root }),+
        ];
    };
}
shared_options! {
    WorkspaceOptions, "Workspace options", "workspace",
        [flags: crate::pm_engine::WorkspaceFilterFlags];
    NetworkOptions, "Network options", "network",
        [flags: aube::cli_args::NetworkArgs];
    VersionOptions, "Version and platform options", "version and platform",
        [age: crate::pm_engine::ResolveAgeFlags, platform: crate::pm_engine::PlatformFlags];
    OutputOptions, "Output options", "output",
        [flags: crate::pm_engine::OutputFlags];
}

/// Each engine verb with the root its dispatch parses, or `None` for a verb nub
/// refuses before parsing.
pub(crate) fn engine_roots() -> Vec<(&'static VerbSpec, Option<&'static Spec<'static>>)> {
    use crate::pm_engine::publish_family::ROOT_PROBE;
    ENGINE_VERBS
        .iter()
        .map(|verb| {
            ROOT_PROBE.set(Some(Vec::new()));
            let help = ["--help".to_string()];
            let _ = crate::pm_engine::dispatch_verb(verb, verb.canonical, &help, "pnpm");
            let roots = ROOT_PROBE.take().expect("the probe was set");
            (verb, roots.first().copied())
        })
        .collect()
}

struct Entry {
    /// What to type, and the page's heading: `nub add`, `nub <file>`, `nubx`.
    name: String,
    aliases: Vec<&'static str>,
    meta: Meta,
}

impl Entry {
    fn new(name: impl Into<String>, meta: Meta, aliases: &[&'static str]) -> Self {
        Entry {
            name: name.into(),
            aliases: aliases.to_vec(),
            meta,
        }
    }

    fn is_file_run(&self) -> bool {
        self.name == "nub <file>"
    }

    /// The word that selects the command: `add`, or `nubx` for its own binary.
    fn word(&self) -> &str {
        self.name.strip_prefix("nub ").unwrap_or(&self.name)
    }
}

/// The `nubr` section, from the usage text the command prints: it is a
/// JavaScript program, with no parser of Nub's behind it.
fn nubr() -> String {
    let source = include_str!("../../../runtime/nubr.mjs");
    let usage = source.split_once("const USAGE = `nubr — ");
    let usage = usage.and_then(|(_, rest)| rest.split_once("`;"));
    let (usage, _) = usage.expect("runtime/nubr.mjs declares its usage text");
    let about = usage.lines().next().unwrap_or_default();
    let mut out = format!("{}{}.\n\n```bash\n", about[..1].to_uppercase(), &about[1..]);
    for line in usage.lines().filter(|line| line.starts_with("  nubr ")) {
        let (typed, note) = line.trim().split_once("  ").unwrap_or((line.trim(), ""));
        let _ = writeln!(out, "{typed:24}  # {}", note.trim());
    }
    out.push_str("```\n");
    out
}

/// The public command surface.
struct Surface {
    entries: Vec<Entry>,
    /// Registered words the reference leaves out: a verb nub refuses, and a
    /// command whose own docs page is unpublished.
    omitted: Vec<&'static str>,
}

fn surface() -> Surface {
    let cli = crate::cli::Cli::spec().root;
    let mut entries = vec![Entry::new("nub <file>", cli, &[])];
    let mut omitted = Vec::new();
    for sub in cli.subcommands {
        let word = sub.cmd.name;
        if word == "nubx" {
            // Hidden as `nub nubx`: it is an executable of its own.
            entries.push(Entry::new(word, sub, &[]));
        } else if unpublished(word) {
            omitted.push(word);
        } else if !sub.hide {
            entries.push(Entry::new(format!("nub {word}"), sub, &aliases(sub)));
        }
    }
    use crate::command_groups::{AgentCli, NodeCli, PmCli};
    for (word, spec) in [
        ("node", NodeCli::spec()),
        ("pm", PmCli::spec()),
        ("agent", AgentCli::spec()),
    ] {
        entries.push(Entry::new(format!("nub {word}"), spec.root, &[]));
    }
    for (verb, root) in engine_roots() {
        let word = verb.canonical;
        let meta = match root {
            _ if word == "dlx" => crate::pm_engine::install_family::dlx_help_spec().root,
            Some(root) => root.root,
            None => {
                omitted.push(word);
                omitted.extend(verb.aliases);
                continue;
            }
        };
        if !SHORTHANDS
            .iter()
            .any(|short| shorthand_word(short) == Some(word))
        {
            entries.push(Entry::new(format!("nub {word}"), meta, verb.aliases));
        }
    }
    Surface { entries, omitted }
}

/// `la` from `nub la`, and none from `nub config`, a command of its own.
fn shorthand_word<'a>(shorthand: &(&'a str, &'a str, &'a str)) -> Option<&'a str> {
    let word = shorthand.1.split(' ').nth(1)?;
    (shorthand.0.strip_prefix("nub ") != Some(word)).then_some(word)
}

fn aliases(meta: Meta) -> Vec<&'static str> {
    let visible = |alias: &&&'static str| !meta.hidden_aliases.contains(alias);
    meta.cmd.aliases.iter().filter(visible).copied().collect()
}

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/docs")
}

/// Whether the docs hold back the command's own page. The reference is published
/// with the site, so it holds the command back too.
fn unpublished(word: &str) -> bool {
    std::fs::read_to_string(docs().join(format!("{word}.mdx"))).is_ok_and(|page| {
        page.lines()
            .skip(1)
            .take_while(|line| *line != "---")
            .any(|line| line.trim() == "unpublished: true")
    })
}

#[derive(Clone, PartialEq)]
struct Row {
    name: String,
    text: String,
}

fn table(first: &str, rows: &[Row]) -> String {
    let mut out = format!("| {first} | Description |\n| --- | --- |\n");
    for row in rows {
        let [name, text] = [&row.name, &row.text].map(|cell| cell.replace('|', "\\|"));
        let _ = writeln!(out, "| {name} | {text} |");
    }
    out
}

fn list(items: &[String], joiner: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one} {joiner} {two}"),
        [rest @ .., last] => format!("{}, {joiner} {last}", rest.join(", ")),
    }
}

/// Renders one surface, collecting what its definitions get wrong.
struct Renderer {
    shared: Vec<(&'static Shared, Vec<Row>)>,
    problems: Vec<String>,
}

impl Renderer {
    fn new() -> Self {
        let mut renderer = Renderer {
            shared: Vec::new(),
            problems: Vec::new(),
        };
        for shared in SHARED {
            let rows = renderer.rows(shared.heading, (shared.meta)());
            renderer.shared.push((shared, rows));
        }
        renderer
    }

    /// One paragraph of help as a table cell.
    fn text(&mut self, of: &str, help: Option<&str>) -> String {
        let text = rewrite_help(help.unwrap_or_default());
        let prose: String = text.split('`').step_by(2).collect();
        for (wrong, what) in [
            (text.is_empty(), "has no description"),
            (!text.ends_with('.'), "is not a sentence"),
            (prose.contains(['<', '{']), "has markup outside a code span"),
            (text.to_lowercase().contains("aube"), "names the engine"),
        ] {
            if wrong {
                self.problems.push(format!("{of}: {what}: {text:?}"));
                break;
            }
        }
        text
    }

    fn arg_row(&mut self, of: &str, arg: &ArgMeta<'_>) -> Row {
        let shown = arg_name(arg);
        Row {
            text: self.text(&format!("{of} {shown}"), arg.help),
            name: format!("`{shown}`"),
        }
    }

    fn flag_row(&mut self, of: &str, flag: &FlagMeta<'_>) -> Row {
        let shown = flag_name(flag);
        let mut text = self.text(&format!("{of} {shown}"), flag.help);
        if flag.repeatable && flag.flag.takes_value {
            text.push_str(" Repeatable.");
        }
        if !flag.choices.is_empty() && !flag.hide_possible_values {
            let choices: Vec<String> = flag.choices.iter().map(|c| format!("`{c}`")).collect();
            let _ = write!(text, " One of {}.", list(&choices, "or"));
        }
        if let [default] = flag.default
            && !flag.hide_default_value
        {
            let _ = write!(text, " Defaults to `{default}`.");
        }
        Row {
            name: format!("`{shown}`"),
            text,
        }
    }

    /// The options every command takes. `--version` is not declared global,
    /// because `nub upgrade --version` is an option of its own.
    fn global_rows(&mut self) -> Vec<Row> {
        let flags = crate::cli::Cli::spec().root.flags.iter();
        flags
            .filter(|flag| flag.flag.global || flag.flag.longs.contains(&"version"))
            .map(|flag| self.flag_row("nub", flag))
            .collect()
    }

    /// A command's own arguments and options, without Nub's global ones.
    fn rows(&mut self, of: &str, meta: Meta) -> Vec<Row> {
        let mut rows = Vec::new();
        for arg in meta.args.iter().filter(|arg| !arg.hide) {
            rows.push(self.arg_row(of, arg));
        }
        for flag in meta.flags.iter().filter(|f| is_own(f)) {
            rows.push(self.flag_row(of, flag));
        }
        rows
    }

    /// Takes each shared group `rows` holds in full out of it. A row worded
    /// differently from the group's stays where it is, so a difference shows.
    fn take_shared(&self, rows: &mut Vec<Row>) -> Option<(String, Vec<Row>)> {
        let mut taken = Vec::new();
        let mut options = Vec::new();
        for (shared, group) in &self.shared {
            if group.iter().all(|row| rows.contains(row)) {
                options.extend(rows.extract_if(.., |row| group.contains(row)));
                let anchor = slug(shared.heading);
                taken.push(format!("[{}](#{anchor})", shared.name));
            }
        }
        (!taken.is_empty()).then(|| (list(&taken, "and"), options))
    }

    /// Everything under the command's heading.
    fn command(&mut self, entry: &Entry) -> String {
        let Entry { name, meta, .. } = entry;
        let mut rows = self.rows(name, meta);
        let about = if entry.is_file_run() {
            let global = self.global_rows();
            rows.retain(|row| !global.contains(row));
            // The root's one positional IS the file run, so its help is the
            // command's description.
            rows.remove(0).text
        } else {
            self.text(name, meta.about)
        };
        let subs: Vec<Meta> = if entry.is_file_run() {
            Vec::new()
        } else {
            let visible = meta.subcommands.iter().filter(|sub| !sub.hide);
            visible.copied().collect()
        };
        let mut sub_rows = Vec::new();
        for sub in &subs {
            let full = format!("{name} {}", sub.cmd.name);
            let mut text = self.text(&full, sub.about);
            let aliases: Vec<String> = aliases(sub).iter().map(|a| format!("`{a}`")).collect();
            match aliases.len() {
                0 => {}
                1 => drop(write!(text, " Alias: {}.", aliases[0])),
                _ => drop(write!(text, " Aliases: {}.", aliases.join(", "))),
            }
            sub_rows.push(Row {
                name: format!("**`{full}{}`**", arg_names(sub)),
                text,
            });
            sub_rows.extend(self.rows(&full, sub));
        }
        // A group flattens what its subcommands share onto its own root too.
        rows.retain(|row| !sub_rows.contains(row));
        let shared = self.take_shared(&mut rows);

        let mut out = format!("{about}\n\n{}", usage(entry, &subs));
        // On a group, an option its subcommands don't inherit parses only
        // ahead of them.
        let group = !sub_rows.is_empty();
        let inherited = |row: &Row| {
            let mut flags = meta.flags.iter().filter(|flag| flag.flag.global);
            flags.any(|flag| row.name == format!("`{}`", flag_name(flag)))
        };
        let (every, own): (Vec<Row>, Vec<Row>) =
            rows.into_iter().partition(|row| group && inherited(row));
        for (intro, first, rows) in [
            ("", "Command", sub_rows),
            ("\nEvery subcommand also takes:\n", "Option", every),
            ("\nBefore the subcommand:\n", "Option", own),
        ] {
            if !rows.is_empty() {
                let intro = if group { intro } else { "" };
                let _ = write!(out, "{intro}\n{}", table(first, &rows));
            }
        }
        if let Some((options, rows)) = shared {
            let place = if group && !rows.iter().all(inherited) {
                ", before the subcommand"
            } else {
                ""
            };
            let _ = writeln!(out, "\nAlso takes the {options} options{place}.");
        }
        out
    }
}

/// The command's usage, its aliases, and the shorthands for it.
fn usage(entry: &Entry, subs: &[Meta]) -> String {
    let Entry { name, meta, .. } = entry;
    let options = meta.flags.iter().any(is_own);
    let mut line = if entry.is_file_run() {
        "nub [options] <file> [args]...".to_string()
    } else if !subs.is_empty() {
        let required = meta.subcommand_required;
        format!(
            "{name} {}",
            if required { "<command>" } else { "[command]" }
        )
    } else {
        let options = if options { " [options]" } else { "" };
        format!("{name}{options}{}", arg_names(meta))
    };
    let mut lines = Vec::new();
    let note = match entry.aliases.as_slice() {
        [] => String::new(),
        [one] => format!("alias: {one}"),
        many => format!("aliases: {}", many.join(", ")),
    };
    lines.push((std::mem::take(&mut line), note));
    for (_, typed, full) in SHORTHANDS.iter().filter(|short| short.0 == name) {
        lines.push((typed.to_string(), full.to_string()));
    }
    let width = lines.iter().map(|(typed, _)| typed.len()).max();
    let width = width.unwrap_or_default();
    let mut out = "```bash\n".to_string();
    for (typed, note) in lines {
        let _ = match note.as_str() {
            "" => writeln!(out, "{typed}"),
            note => writeln!(out, "{typed:width$}  # {note}"),
        };
    }
    out.push_str("```\n");
    out
}

/// ` <package>... [tag]`: the arguments a usage line lists.
fn arg_names(meta: Meta) -> String {
    let visible = meta.args.iter().filter(|arg| !arg.hide);
    visible.map(|arg| format!(" {}", arg_name(arg))).collect()
}

fn placeholder(name: &str) -> String {
    name.to_lowercase().replace('_', "-")
}

fn arg_name(arg: &ArgMeta<'_>) -> String {
    let name = placeholder(arg.value_names.first().unwrap_or(&arg.arg.name));
    let rest = if arg.arg.var { "..." } else { "" };
    if arg.required {
        format!("<{name}>{rest}")
    } else {
        format!("[{name}]{rest}")
    }
}

/// Whether `flag` belongs in its command's table. Nub's global options have one
/// of their own; an option a group's subcommands inherit, such as
/// `nub owner --otp`, is not one of them.
fn is_own(flag: &FlagMeta<'_>) -> bool {
    let mut nub = crate::cli::Cli::spec().root.flags.iter();
    let inherited = flag.flag.global;
    !flag.hide && !(inherited && nub.any(|global| global.flag.longs == flag.flag.longs))
}

/// Every spelling of `flag`, ready to go between backticks: `` -g`, `--global ``.
fn flag_name(flag: &FlagMeta<'_>) -> String {
    let shorts = flag.flag.shorts.iter();
    let shorts = shorts
        .filter(|short| !flag.hidden_shorts.contains(short))
        .map(|short| format!("-{}", *short as char));
    let longs = flag.flag.longs.iter();
    let longs = longs
        .filter(|long| !flag.hidden_longs.contains(long))
        .map(|long| format!("--{long}"));
    let mut shown = shorts.chain(longs).collect::<Vec<_>>().join("`, `");
    // `--flag=<true|false>` is every switch's grammar, not a value of its own.
    if flag.flag.takes_value && flag.value_name != Some("BOOL") {
        let value = placeholder(flag.value_name.unwrap_or(flag.flag.name));
        shown.push_str(&match (flag.flag.require_equals, flag.value_optional) {
            (true, true) => format!("[=<{value}>]"),
            (true, false) => format!("=<{value}>"),
            (false, true) => format!(" [{value}]"),
            (false, false) => format!(" <{value}>"),
        });
    }
    shown
}

/// The anchor the docs give a heading.
fn slug(heading: &str) -> String {
    let kept = heading.chars().filter_map(|c| match c {
        ' ' => Some('-'),
        '-' | '_' => Some(c),
        c if c.is_alphanumeric() => Some(c.to_ascii_lowercase()),
        _ => None,
    });
    kept.collect()
}

struct Section<'a> {
    heading: &'a str,
    body: String,
}

/// `page` cut at its `##` and `###` headings. The first section holds what
/// comes before them, under an empty heading.
fn sections(page: &str) -> Vec<Section<'_>> {
    let mut out = vec![Section {
        heading: "",
        body: String::new(),
    }];
    for line in page.lines() {
        if line.starts_with("## ") || line.starts_with("### ") {
            out.push(Section {
                heading: line,
                body: String::new(),
            });
        } else {
            let section = out.last_mut().expect("starts with one section");
            section.body.push_str(line);
            section.body.push('\n');
        }
    }
    out
}

/// `body` with its table replaced, or `table` after its prose when it has none.
fn with_table(body: &str, table: &str) -> String {
    let lines: Vec<&str> = body.trim().lines().collect();
    let start = lines.iter().position(|line| line.starts_with('|'));
    let start = start.unwrap_or(lines.len());
    let rows = lines[start..].iter().take_while(|l| l.starts_with('|'));
    let after = lines[start + rows.count()..].join("\n");
    let before = lines[..start].join("\n");
    let parts = [before.trim(), table.trim(), after.trim()];
    let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    parts.join("\n\n")
}

/// `page` with everything the definitions own rendered from them, and what
/// neither the page nor the definitions can fix by themselves.
fn render(page: &str) -> (String, Vec<String>) {
    let surface = surface();
    let mut renderer = Renderer::new();
    let mut sections = sections(page);
    let mut documented = Vec::new();
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for section in &mut sections {
        let heading = section.heading.trim_start_matches('#').trim();
        if section.heading.starts_with("## ") {
            groups.push((heading, Vec::new()));
        }
        if let Some(name) = heading.strip_prefix('`').and_then(|h| h.strip_suffix('`')) {
            if let Some(entry) = surface.entries.iter().find(|entry| entry.name == name) {
                section.body = renderer.command(entry);
                documented.push(name);
            } else if name == "nubr" {
                section.body = nubr();
                documented.push(name);
            } else if name != "nub compile" || cfg!(feature = "compile") {
                // Without the feature there is no `compile` to render from, so
                // this build leaves its section alone.
                renderer.problems.push(format!(
                    "the page documents `{name}`, which is not a public command"
                ));
            }
            if let Some((_, commands)) = groups.last_mut() {
                commands.push(name);
            }
        } else if heading == "Global options" {
            let rows = renderer.global_rows();
            section.body = with_table(&section.body, &table("Option", &rows));
            documented.push(heading);
        } else if let Some(index) = SHARED.iter().position(|s| s.heading == heading) {
            let rows = table("Option", &renderer.shared[index].1);
            section.body = with_table(&section.body, &rows);
            documented.push(heading);
        }
    }
    let index: String = groups
        .iter()
        .filter(|(_, commands)| !commands.is_empty())
        .map(|(group, commands)| {
            let link = |name: &&str| {
                let word = match *name {
                    "nub <file>" => *name,
                    name => name.strip_prefix("nub ").unwrap_or(name),
                };
                format!("[`{word}`](#{})", slug(name))
            };
            let commands: Vec<String> = commands.iter().map(link).collect();
            format!(
                "| [{group}](#{}) | {} |\n",
                slug(group),
                commands.join(", ")
            )
        })
        .collect();
    let index = format!("| Group | Commands |\n| --- | --- |\n{index}");
    if let Some(section) = sections.iter_mut().find(|s| s.heading == "## Commands") {
        section.body = with_table(&section.body, &index);
        documented.push("Commands");
    }

    let names = surface.entries.iter().map(|entry| entry.name.as_str());
    let wanted = names.chain(SHARED.iter().map(|shared| shared.heading));
    for name in wanted.chain(["nubr", "Commands", "Global options"]) {
        match documented.iter().filter(|seen| **seen == name).count() {
            1 => {}
            0 => renderer.problems.push(format!(
                "the page has no `{name}` heading: add one to the group it belongs in"
            )),
            _ => renderer
                .problems
                .push(format!("the page documents `{name}` twice")),
        }
    }

    let mut out = String::new();
    for section in sections {
        let body = section.body.trim();
        for part in [section.heading, body] {
            if !part.is_empty() {
                out.push_str(part);
                out.push_str("\n\n");
            }
        }
    }
    (format!("{}\n", out.trim_end()), renderer.problems)
}

#[test]
fn the_docs_reference_matches_the_cli() {
    let path = docs().join("cli.mdx");
    let page = std::fs::read_to_string(&path).expect("read the CLI reference");
    let page = page.replace("\r\n", "\n");
    let (rendered, problems) = render(&page);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    if std::env::var_os("NUB_BLESS").is_some() {
        std::fs::write(&path, &rendered).expect("write the CLI reference");
        return;
    }
    let stale = page
        .lines()
        .chain(["<end of page>"])
        .zip(rendered.lines().chain(["<end of page>"]))
        .enumerate()
        .find(|(_, (is, should))| is != should);
    if let Some((line, (is, should))) = stale {
        panic!(
            "docs/content/docs/cli.mdx is out of date with the CLI: run `make cli-reference`.\n\
             line {}\n  page: {is}\n  cli:  {should}",
            line + 1
        );
    }
}

/// `nub -h` and `nub --help` are laid out by hand, so only a check keeps a
/// command from missing one, or outliving its removal.
#[test]
fn both_help_pages_list_every_command() {
    let Surface { entries, omitted } = surface();
    let public = entries.iter().filter(|entry| !entry.is_file_run());
    let public: Vec<&str> = public.map(Entry::word).collect();
    let mut known = public.clone();
    known.push("global");
    known.extend(entries.iter().flat_map(|entry| &entry.aliases));
    known.extend(SHORTHANDS.iter().filter_map(shorthand_word));
    // An unpublished command is still a command; a refused one is not.
    let refused = |word: &&str| crate::pm_engine::lookup_verb(word).is_some();
    known.extend(omitted.iter().filter(|word| !refused(word)));

    let mut problems = Vec::new();
    for (page, text) in [
        ("nub -h", crate::cli::render_curated_help()),
        ("nub --help", crate::cli::render_verbose_help()),
    ] {
        let mut listed = Vec::new();
        let mut in_commands = false;
        for line in text.lines() {
            if !line.is_empty() && !line.starts_with(' ') {
                in_commands = line.contains("ommands:") || line.contains("toolchain:");
            } else if in_commands && !line.ends_with(':') {
                let names = line.trim().split("  ").next().unwrap_or_default();
                let words = names.split([' ', ',', '/']);
                listed.extend(words.filter(|w| w.starts_with(char::is_alphabetic)));
            }
        }
        for word in &listed {
            if !known.contains(word) {
                problems.push(format!("{page} lists `{word}`, which is not a command"));
            }
        }
        // `help` is on both pages' usage lines instead.
        for word in public.iter().filter(|word| **word != "help") {
            if !listed.contains(word) {
                problems.push(format!("{page} does not list `{word}`"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The groups dispatched by hand have no parser variant to walk, so a new one
/// is only seen here.
#[test]
fn every_registered_word_is_documented_or_omitted() {
    let Surface { entries, omitted } = surface();
    let missing: Vec<&str> = crate::cli::SUBCOMMANDS
        .iter()
        .copied()
        .filter(|word| {
            !omitted.contains(word)
                && !SHORTHANDS
                    .iter()
                    .any(|short| shorthand_word(short) == Some(*word))
                && !entries
                    .iter()
                    .any(|entry| entry.word() == *word || entry.aliases.contains(word))
        })
        .collect();
    assert!(missing.is_empty(), "undocumented commands: {missing:?}");
}

/// What the engine's `install` and `ci` take and Nub's don't: the commands, the options, and
/// why they do without them.
const LEFT_OUT: &[(&[&str], &[&str], &str)] = &[
    (&["install"], &["--dry-run"], "no setting does it either"),
    (
        &["install"],
        &[
            "--dangerously-allow-all-builds",
            "--merge-git-branch-lockfiles",
            "--network-concurrency",
            "--no-side-effects-cache",
            "--no-verify-store-integrity",
            "--package-import-method",
            "--public-hoist-pattern",
            "--resolution-mode",
            "--side-effects-cache",
            "--verify-store-integrity",
        ],
        "a setting does the same",
    ),
    (
        &["install", "ci"],
        &[
            "--fetch-retries",
            "--fetch-retry-factor",
            "--fetch-retry-maxtimeout",
            "--fetch-retry-mintimeout",
            "--fetch-timeout",
        ],
        "a setting does the same",
    ),
    (
        &["install", "ci"],
        &[
            "--disable-global-virtual-store",
            "--disable-gvs",
            "--enable-global-virtual-store",
            "--enable-gvs",
        ],
        "a setting does the same, and no help names them",
    ),
    (
        &["install"],
        &["-w"],
        "without packages, an install covers the whole workspace anyway",
    ),
    (
        &["ci"],
        &[
            "--frozen-lockfile",
            "--no-frozen-lockfile",
            "--no-prefer-frozen-lockfile",
            "--prefer-frozen-lockfile",
        ],
        "it's always frozen",
    ),
];

/// `nub install` and `nub ci` have parsers of their own, so an option that only the engine
/// gets is refused there and nothing else tells.
#[test]
fn install_and_ci_take_what_the_engines_do() {
    #[derive(usage_rs::Cli)]
    #[usage(name = "nub")]
    #[allow(dead_code)]
    struct Install {
        #[usage(flatten)]
        args: aube::commands::install::InstallArgs,
    }
    #[derive(usage_rs::Cli)]
    #[usage(name = "nub")]
    #[allow(dead_code)]
    struct Ci {
        #[usage(flatten)]
        args: aube::commands::ci::CiArgs,
    }
    let nub = crate::cli::Cli::spec().root;
    let globals = nub.flags.iter().filter(|flag| flag.flag.global);
    let globals: Vec<String> = globals.flat_map(spellings).collect();
    let mut problems = Vec::new();
    for (command, engine) in [("install", Install::spec().root), ("ci", Ci::spec().root)] {
        let ours = nub.subcommands.iter().find(|sub| sub.cmd.name == command);
        let ours = ours.expect("the command is registered").flags.iter();
        let ours: Vec<String> = ours.flat_map(spellings).chain(globals.clone()).collect();
        let theirs: Vec<String> = engine.flags.iter().flat_map(spellings).collect();
        let left_out = LEFT_OUT.iter().filter(|(of, ..)| of.contains(&command));
        let left_out: Vec<&str> = left_out
            .flat_map(|(_, options, _)| *options)
            .copied()
            .collect();
        for option in theirs.iter().filter(|option| !ours.contains(option)) {
            if !left_out.contains(&option.as_str()) {
                problems.push(format!(
                    "the engine takes `{command} {option}` and `nub {command}` refuses it: add it \
                     to the parser and hand it on, or list it in `LEFT_OUT` with the reason"
                ));
            }
        }
        for option in left_out {
            let is_missing =
                theirs.iter().any(|it| it == option) && !ours.iter().any(|it| it == option);
            if !is_missing {
                problems.push(format!(
                    "`{command} {option}` is no longer left out: take it off `LEFT_OUT`"
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every way to type `flag`, the hidden ones included.
fn spellings(flag: &FlagMeta<'_>) -> Vec<String> {
    let shorts = flag
        .flag
        .shorts
        .iter()
        .map(|short| format!("-{}", *short as char));
    let longs = flag.flag.longs.iter().map(|long| format!("--{long}"));
    shorts.chain(longs).collect()
}
