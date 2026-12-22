//! Which members a workspace has, how they depend on each other and in what
//! order they run, against what npm and pnpm answered for the same workspaces.
//! The answers are recorded by tests/reference-answers/record.mjs.

use aube_manifest::WorkspaceConfig;
use aube_workspace::{EffectiveFilter, RootSelection, SelectOptions, find_workspace_packages};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// An input answered differently on purpose: its text, our answer, and why.
type Intended<'a> = (&'a str, &'a [&'a str], &'a str);

/// Pattern lists, as JSON.
const INTENDED_MEMBERS: &[Intended] = &[];

/// Whole `pnpm-workspace.yaml` files.
const INTENDED_YAML: &[Intended] = &[];

/// `<spec of the dependency, or the filter> under <settings>`.
const INTENDED_GRAPH: &[Intended] = &[];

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
    /// pnpm 11 and 12 answer the same nearly everywhere; where they do not, or
    /// where `ours` is neither, the input has to be in `intended`.
    fn compare(&mut self, input: &str, ours: Vec<String>, row: &Value, intended: &[Intended]) {
        let ours = serde_json::to_value(ours).unwrap();
        let pnpm = ours == row["pnpm11"] && ours == row["pnpm12"];
        let listed = intended.iter().find(|(text, ..)| *text == input);
        let wrong = match listed {
            Some(_) if pnpm => "is pnpm's answer now, so it is no difference",
            Some((_, answer, _)) if ours != serde_json::json!(answer) => "is not the answer listed",
            None if !pnpm => "is a new difference",
            _ => return,
        };
        let answers: Vec<String> = ["npm", "pnpm10", "pnpm11", "pnpm12"]
            .iter()
            .filter_map(|name| Some(format!("    {name}: {}", row.get(name)?)))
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
    let mut members: Vec<String> = find_workspace_packages(root)
        .unwrap()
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

/// The recorded tree, without `links/b` where a symlink takes a privilege.
fn plant(recorded: &Value, root: &Path) {
    for dir in rows(recorded, "tree") {
        write(root.join(dir.as_str().unwrap()).join("package.json"), "{}");
    }
    #[cfg(unix)]
    {
        std::fs::create_dir(root.join("links")).unwrap();
        std::os::unix::fs::symlink("../packages/b", root.join("links/b")).unwrap();
    }
}

#[test]
fn a_pattern_names_the_members_pnpms_does() {
    let recorded = recorded(include_str!(
        "../../../../../tests/reference-answers/members.json"
    ));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    plant(&recorded, &root);
    let mut report = Report::default();
    for row in rows(&recorded, "patterns") {
        let patterns = row["patterns"].to_string();
        if cfg!(not(unix)) && row["pnpm11"].to_string().contains("links/") {
            continue;
        }
        write(
            root.join("package.json"),
            &format!(r#"{{"name":"root","workspaces":{patterns}}}"#),
        );
        report.compare(&patterns, members(&root), row, INTENDED_MEMBERS);
    }
    std::fs::write(root.join("package.json"), r#"{"workspaces":["tools"]}"#).unwrap();
    for row in rows(&recorded, "yaml") {
        let yaml = row["yaml"].as_str().unwrap();
        write(root.join("pnpm-workspace.yaml"), yaml);
        report.compare(yaml, members(&root), row, INTENDED_YAML);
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
        let input = format!("{} {settings}{}", args.join(" "), row["projects"]);
        report.compare(&input, ran, row, INTENDED_GRAPH);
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
        .or_insert_with(BTreeMap::new)
        .extend(config.catalog);
    let options = SelectOptions {
        prefix: root,
        root: RootSelection::AutoExclude,
        catalogs: &catalogs,
    };
    let members = find_workspace_packages(root).unwrap();
    aube_workspace::selector::select_workspace_projects(root, &members, &filter, options)
        .unwrap()
        .into_ordered()
        .iter()
        .map(|project| from_root(root, &project.dir))
        .collect()
}
