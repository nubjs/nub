//! Which members a workspace has, how they depend on each other and in what
//! order they run, against what npm and pnpm answered for the same workspaces.
//! The answers are recorded by tests/reference-answers/record.mjs.

use aube_manifest::WorkspaceConfig;
use aube_util::pkg::PlainRanges;
use aube_workspace::graph::{Linking, Overrides};
use aube_workspace::{EffectiveFilter, RootSelection, SelectOptions, find_workspace_packages};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Where pnpm 11 and 12 disagree, or both read something no workspace can mean,
/// which of the recorded tools Nub answers as, why, and on which inputs.
type Followed<'a> = (&'a str, &'a str, &'a [&'a str]);

/// An input Nub answers as none of them does, its answer, and why.
type Own<'a> = (&'a str, &'a [&'a str], &'a str);

const FOLLOWED_MEMBERS: &[Followed] = &[
    (
        "npm",
        "`\\` separates directories; pnpm names no member by it",
        &[r#"["packages\\*"]"#],
    ),
    (
        "npm",
        "an empty pattern names nothing; pnpm refuses the workspace",
        &[r#"[""]"#],
    ),
    (
        "npm",
        "a character class names no hidden directory, and `^` negates it as `!` does",
        &[r#"["packages/[!a]*"]"#, r#"["packages/[^a]*"]"#],
    ),
    (
        "npm",
        "`!(...)` stands for any name but those, and for no hidden one",
        &[
            r#"["packages/!(a)"]"#,
            r#"["packages/!(a|b)"]"#,
            r#"["packages/!(*-temp)"]"#,
        ],
    ),
    (
        "npm",
        "parentheses with no operator before them are part of the name",
        &[r#"["(group)/*"]"#],
    ),
    (
        "npm",
        "a brace group may lead out of the workspace",
        &[r#"["{../sibling,packages/a}"]"#],
    ),
    (
        "pnpm11",
        "pnpm 12 refuses `***`, an unclosed `{` or `[`, and extended globs",
        &[
            r#"["packages/***"]"#,
            r#"["packages/{a,b"]"#,
            r#"["packages/[a"]"#,
            r#"["packages/@(a|b)"]"#,
            r#"["packages/+(a|b)"]"#,
            r#"["packages/?(a|b)"]"#,
            r#"["packages/*(a|b)"]"#,
        ],
    ),
    (
        "pnpm11",
        "braces around one name are part of the name, as in a shell",
        &[r#"["{packages/a}"]"#],
    ),
    (
        "pnpm11",
        "a hidden directory spelled out in a brace group is named",
        &[r#"["{.config,packages}/*"]"#, r#"["packages/{.hidden,a}"]"#],
    ),
    (
        "pnpm12",
        "`../**` also covers the workspace it is written in",
        &[r#"["../**"]"#],
    ),
];

const OWN_MEMBERS: &[Own] = &[
    (
        r#"["packages/[^/]*"]"#,
        &[
            "packages/a",
            "packages/a-temp",
            "packages/ab",
            "packages/b",
            "packages/test",
        ],
        "a `/` in a character class separates nothing, and the class names no hidden directory",
    ),
    (
        r#"["!(packages)/*"]"#,
        &["(group)/p", "apps/api", "apps/web", "my dir/p", "plug+in/p"],
        "a leading `!(` opens a group and excludes nothing; npm reads an exclusion",
    ),
    (
        r#"["packages/*","!packages/!(a)"]"#,
        &["packages/a"],
        "`!(a)` excludes every member but `a`",
    ),
];

const FOLLOWED_YAML: &[Followed] = &[(
    "pnpm11",
    "a setting in a shape nobody reads does not hide the members",
    &["packages:\n  - packages/a\nautoInstallPeers: [1]\n"],
)];

const OWN_YAML: &[Own] = &[(
    "packages:\n  -\tpackages/a\n",
    &["refused"],
    "libyaml takes no tab between `-` and a plain value",
)];

const FOLLOWED_GRAPH: &[Followed] = &[
    (
        "pnpm12",
        "an empty range is any version, so the install links the sibling",
        &[r#""ui": """#],
    ),
    (
        "pnpm10",
        "the install takes what an `npm:` alias names from the registry",
        &[r#""ui": "npm:other@^2.0.0""#],
    ),
    (
        "pnpm10",
        "a cycle runs as one batch, after what it needs and before what needs it",
        &[
            "a cycle of two",
            "a cycle in the middle",
            "a cycle in the middle, ignored",
        ],
    ),
];

const OWN_GRAPH: &[Own] = &[(
    r#""ui": "^1.0.0" by default"#,
    &["ui", "app"],
    "the install links a sibling that meets a plain range unless told not to, as npm does",
)];

fn recorded(json: &str) -> Value {
    serde_json::from_str(json).unwrap()
}

fn rows<'a>(recorded: &'a Value, list: &str) -> &'a Vec<Value> {
    recorded[list].as_array().unwrap()
}

fn write(path: PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Collects every disagreement, so one run shows them all.
#[derive(Default)]
struct Report(Vec<String>);

impl Report {
    fn compare(
        &mut self,
        input: &str,
        ours: Vec<String>,
        row: &Value,
        followed: &[Followed],
        own: &[Own],
    ) {
        let ours = serde_json::json!(ours);
        let gives = |tool: &str| row.get(tool) == Some(&ours);
        let tools = ["npm", "pnpm10", "pnpm11", "pnpm12"];
        let agreed = gives("pnpm11") && gives("pnpm12");
        let follows = followed.iter().find(|(.., inputs)| inputs.contains(&input));
        let kept = own.iter().find(|(text, ..)| *text == input);
        let wrong = match (follows, kept) {
            (None, None) if agreed => return,
            (None, None) => "is a new difference".into(),
            _ if agreed => "is pnpm's answer, so it needs no entry".into(),
            (Some((tool, ..)), _) if gives(tool) => return,
            (Some((tool, ..)), _) => format!("is not what {tool} answers"),
            (_, Some(_)) if tools.into_iter().any(gives) => "is an answer to follow".into(),
            (_, Some((_, answer, _))) if ours == serde_json::json!(answer) => return,
            _ => "is not the answer listed".to_string(),
        };
        let answers: Vec<String> = tools
            .iter()
            .filter_map(|tool| Some(format!("    {tool}: {}", row.get(tool)?)))
            .collect();
        self.0
            .push(format!("{input:?}: {ours} {wrong}\n{}", answers.join("\n")));
    }

    fn finish(self) {
        assert!(self.0.is_empty(), "\n{}\n", self.0.join("\n"));
    }
}

/// The members of `root`, as pnpm's `-r` reports them: from the root, without it.
fn members(root: &Path) -> Vec<String> {
    let Ok(members) = find_workspace_packages(root) else {
        return vec!["refused".into()];
    };
    let mut members: Vec<String> = members
        .iter()
        .map(|dir| from_root(root, dir))
        .filter(|dir| !dir.is_empty())
        .collect();
    members.sort();
    members
}

fn from_root(root: &Path, dir: &Path) -> String {
    let dir = pathdiff::diff_paths(dir, root).unwrap();
    dir.to_str().unwrap().replace('\\', "/")
}

#[test]
fn a_pattern_names_the_members_pnpms_does() {
    let recorded = recorded(include_str!(
        "../../../../../tests/reference-answers/members.json"
    ));
    let dir = tempfile::tempdir().unwrap();
    let plant = |name: &str| {
        let root = dir.path().join(name).join("root");
        for dir in rows(&recorded, "tree") {
            write(root.join(dir.as_str().unwrap()).join("package.json"), "{}");
        }
        root
    };
    let mut report = Report::default();
    let root = plant("patterns");
    for row in rows(&recorded, "patterns") {
        let patterns = row["patterns"].to_string();
        write(
            root.join("package.json"),
            &format!(r#"{{"name":"root","workspaces":{patterns}}}"#),
        );
        report.compare(
            &patterns,
            members(&root),
            row,
            FOLLOWED_MEMBERS,
            OWN_MEMBERS,
        );
    }
    for (i, row) in rows(&recorded, "yaml").iter().enumerate() {
        // A process reads one directory's `pnpm-workspace.yaml` once.
        let root = plant(&format!("yaml-{i}"));
        let yaml = row["yaml"].as_str().unwrap();
        write(root.join("package.json"), r#"{"workspaces":["tools"]}"#);
        write(root.join("pnpm-workspace.yaml"), yaml);
        report.compare(yaml, members(&root), row, FOLLOWED_YAML, OWN_YAML);
        // An install reads every setting in the file, and pnpm 12 checks them.
        if let Err(error) = WorkspaceConfig::load(&root)
            && row["pnpm12"].is_array()
            && !OWN_YAML.iter().any(|(text, ..)| *text == yaml)
        {
            report.0.push(format!("{yaml:?}: refused, {error}"));
        }
    }
    report.finish();
}

#[test]
fn projects_link_and_run_as_pnpms_do() {
    let recorded = recorded(include_str!(
        "../../../../../tests/reference-answers/graph.json"
    ));
    let mut report = Report::default();
    for row in rows(&recorded, "cases") {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root.join("package.json"), r#"{"name":"root"}"#);
        let settings = row["yaml"].as_str().unwrap();
        write(
            root.join("pnpm-workspace.yaml"),
            &format!("packages: [\"*\"]\n{settings}"),
        );
        for (name, fields) in row["projects"].as_object().unwrap() {
            let defaults = serde_json::json!({"name": name, "version": "1.0.0"});
            let mut manifest = defaults.as_object().unwrap().clone();
            manifest.extend(fields.as_object().unwrap().clone());
            manifest.retain(|_, value| !value.is_null());
            let manifest = Value::Object(manifest).to_string();
            write(root.join(name).join("package.json"), &manifest);
        }
        let args: Vec<&str> = row["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let ran = run_order(root, &args);
        let name = row["name"].as_str().unwrap();
        report.compare(name, ran, row, FOLLOWED_GRAPH, OWN_GRAPH);
    }
    report.finish();
}

/// The projects a recursive run with `args` visits, one at a time.
fn run_order(root: &Path, args: &[&str]) -> Vec<String> {
    let of = |flag: &str| -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].to_string())
            .collect()
    };
    let recursive = args == ["-r"];
    let filter = EffectiveFilter {
        filters: if recursive {
            vec!["*".into()]
        } else {
            of("--filter")
        },
        filter_prods: of("--filter-prod"),
        recursive,
        ..EffectiveFilter::default()
    };
    let config = WorkspaceConfig::load(root).unwrap();
    let mut catalogs = config.catalogs;
    catalogs
        .entry("default".into())
        .or_default()
        .extend(config.catalog);
    // What `aube`'s own reading of the setting gives, which this crate is below.
    let linking = Linking {
        catalogs,
        plain_ranges: match serde_json::to_value(&config.link_workspace_packages).unwrap() {
            Value::Bool(false) => PlainRanges::Registry,
            Value::Bool(true) => PlainRanges::Projects,
            Value::String(_) => PlainRanges::ProjectsDeep,
            _ => PlainRanges::Members,
        },
        overrides: Overrides {
            rules: aube_util::overrides::compile(&config.overrides),
            root: root.to_path_buf(),
            ..Overrides::default()
        },
    };
    let options = SelectOptions {
        prefix: root,
        root: RootSelection::AutoExclude,
        linking: &linking,
    };
    let members = find_workspace_packages(root).unwrap();
    aube_workspace::selector::select_workspace_projects(root, &members, &filter, options)
        .unwrap()
        .into_ordered()
        .iter()
        .map(|project| from_root(root, &project.dir))
        .collect()
}
