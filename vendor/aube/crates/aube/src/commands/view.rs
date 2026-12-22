//! `aube view [<pkg>[@version]] [field]...` — print package info from the registry.
//!
//! Mirrors `npm view` / `pnpm view`. Aliases: `info`, `show`. Fetches the
//! *full* packument (no corgi header, so description/repo/license/etc. are
//! preserved), resolves the target version from a tag or semver range, and
//! prints a human-readable summary, the fields asked for, or everything as
//! JSON.
//!
//! This is a read-only command — no project lock needed. When no package is
//! passed, the target package name is read from the local manifest.

use crate::commands::{make_client, packument_full_cache_dir, resolve_version, split_name_spec};
use miette::miette;
use serde_json::Value;

macro_rules! terminal_println {
    () => {
        println!()
    };
    ($($arg:tt)*) => {{
        let rendered = format!($($arg)*);
        println!("{}", aube_util::terminal::sanitize(&rendered));
    }};
}

pub const AFTER_LONG_HELP: &str = "\
Examples:

  $ aube view
  my-package@1.0.0 | MIT | deps: 0 | versions: 1

  $ aube view react
  react@18.3.1 | MIT | deps: 1 | versions: 2037
  React is a JavaScript library for building user interfaces.
  https://react.dev/

  keywords: react

  dist
  .tarball: https://registry.npmjs.org/react/-/react-18.3.1.tgz
  .shasum:  a0b2eb79...
  .integrity: sha512-...

  # A specific version
  $ aube view react@17.0.2

  # A single field
  $ aube view react version
  18.3.1

  $ aube view react dist.tarball
  https://registry.npmjs.org/react/-/react-18.3.1.tgz

  # Several fields
  $ aube view react version license
  version = '18.3.1'
  license = 'MIT'

  # All versions ever published
  $ aube view react versions --json

  # Raw JSON for the resolved version
  $ aube view react@next --json
";

#[derive(Debug, usage_rs::Args)]
pub struct ViewArgs {
    /// Package to view, optionally with a version or dist-tag.
    ///
    /// Examples: `lodash`, `lodash@4.17.21`, `react@next`, `express@^4`.
    pub package: Option<String>,

    /// Fields to print, such as `version` or `dist.tarball`.
    ///
    /// Examples: `version`, `dependencies`, `dist.tarball`,
    /// `maintainers.0.name`, `versions`, `dist-tags`, `time.modified`. One the
    /// package lacks prints empty. When omitted, prints a formatted summary.
    pub fields: Vec<String>,

    /// Print the fields, or the version's full metadata, as JSON.
    #[usage(long)]
    pub json: bool,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

pub async fn run(args: ViewArgs) -> miette::Result<()> {
    args.network.install_overrides();
    let cwd = crate::dirs::project_root_or_cwd()?;
    let package = match &args.package {
        Some(package) => package.clone(),
        None => {
            let manifest = super::load_manifest_or_default(&cwd)?;
            manifest.name.ok_or_else(|| {
                miette!(
                    "package name required: pass a package name or run inside a project with a package.json `name` field"
                )
            })?
        }
    };

    let (name, version_spec) = split_name_spec(&package);
    let name = name.to_string();

    let client = make_client(&cwd);

    // Disk-backed cache with ETag/Last-Modified revalidation so repeated
    // `aube view` calls are cheap (near-instant within the TTL, 304 otherwise).
    let packument = client
        .fetch_packument_full_cached(&name, &packument_full_cache_dir())
        .await
        .map_err(|e| match e {
            aube_registry::Error::NotFound(n) => miette!("package not found: {n}"),
            other => miette!("failed to fetch {name}: {other}"),
        })?;

    let version = resolve_version(&packument, version_spec).ok_or_else(|| {
        miette!(
            "no matching version for {name}@{}",
            version_spec.unwrap_or("latest")
        )
    })?;

    let version_meta = packument
        .get("versions")
        .and_then(|v| v.get(&version))
        .ok_or_else(|| miette!("version {version} not present in packument for {name}"))?;

    if args.fields.is_empty() && !args.json {
        print_summary(&packument, version_meta, &name, &version);
        return Ok(());
    }

    let info = package_info(&packument, version_meta);
    let output = if args.fields.is_empty() {
        pretty(&info)
    } else {
        render_fields(&info, &args.fields, args.json)
    };
    // JSON goes out as it is: a script reads it.
    if args.json && !output.is_empty() {
        println!("{output}");
    } else if !output.is_empty() {
        terminal_println!("{output}");
    }
    Ok(())
}

/// What a field is looked up in: the version's own metadata, with what the registry
/// keeps for all of them, under pnpm's names.
fn package_info(packument: &Value, version_meta: &Value) -> Value {
    let keys = |field: Option<&Value>| -> Vec<Value> {
        let object = field.and_then(Value::as_object).into_iter();
        object
            .flat_map(|it| it.keys())
            .cloned()
            .map(Value::from)
            .collect()
    };
    let versions = keys(packument.get("versions"));
    let deps = keys(version_meta.get("dependencies"));
    let tags = packument.get("dist-tags");

    let mut info = version_meta.as_object().cloned().unwrap_or_default();
    for (name, value) in [
        ("versionsCount", Some(versions.len().into())),
        ("versions", Some(versions.into())),
        ("depsCount", (!deps.is_empty()).then(|| deps.len().into())),
        ("distTags", tags.cloned()),
        ("dist-tags", tags.cloned()),
        ("time", packument.get("time").cloned()),
    ] {
        if let Some(value) = value {
            info.insert(name.to_string(), value);
        }
    }
    Value::Object(info)
}

/// The fields as `pnpm view` prints them: the value of one alone, a line each for
/// several. One the package lacks is empty, so that a script can ask whether a
/// version is `deprecated`.
fn render_fields(info: &Value, fields: &[String], json: bool) -> String {
    let text = |value: Option<&Value>| match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(value) => pretty(value),
    };
    match (fields, json) {
        ([field], true) => dotted_get(info, field).map(pretty).unwrap_or_default(),
        ([field], false) => text(dotted_get(info, field)),
        (_, true) => {
            let found = fields.iter().filter_map(|field| {
                let value = dotted_get(info, field)?;
                Some((field.clone(), value.clone()))
            });
            pretty(&Value::Object(found.collect()))
        }
        (_, false) => {
            let line = |field: &String| match dotted_get(info, field) {
                Some(Value::String(text)) => format!("{field} = '{}'", one_line(text)),
                Some(value @ (Value::Array(_) | Value::Object(_))) => format!("{field} = {value}"),
                value => format!("{field} = {}", text(value)),
            };
            fields.iter().map(line).collect::<Vec<_>>().join("\n")
        }
    }
}

fn one_line(text: &str) -> String {
    text.replace('\r', "").replace(['\n', '\t'], " ")
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Walk a dotted path (`dist.tarball`, `maintainers.0.name`) into a JSON
/// value. Numeric segments index into arrays.
fn dotted_get<'a>(mut value: &'a Value, path: &str) -> Option<&'a Value> {
    for segment in path.split('.') {
        if let Ok(idx) = segment.parse::<usize>() {
            value = value.get(idx)?;
        } else {
            value = value.get(segment)?;
        }
    }
    Some(value)
}

/// Human-readable summary: header line, description, homepage, keywords,
/// dist info, declared dependencies, maintainers, dist-tags.
fn print_summary(packument: &Value, version_meta: &Value, name: &str, version: &str) {
    // `license` is either a bare string (modern) or an object with a `type`
    // field (legacy) — look it up once and branch on the shape.
    let license = match version_meta.get("license") {
        Some(Value::String(s)) => s.as_str(),
        Some(obj) => obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown"),
        None => "unknown",
    };

    let deps_count = version_meta
        .get("dependencies")
        .and_then(|v| v.as_object())
        .map(|o| o.len())
        .unwrap_or(0);

    let versions_count = packument
        .get("versions")
        .and_then(|v| v.as_object())
        .map(|o| o.len())
        .unwrap_or(0);

    terminal_println!(
        "{name}@{version} | {license} | deps: {deps_count} | versions: {versions_count}"
    );

    if let Some(desc) = version_meta.get("description").and_then(|v| v.as_str())
        && !desc.is_empty()
    {
        terminal_println!();
        terminal_println!("{desc}");
    }

    if let Some(home) = version_meta.get("homepage").and_then(|v| v.as_str())
        && !home.is_empty()
    {
        terminal_println!("{home}");
    }

    if let Some(keywords) = version_meta.get("keywords").and_then(|v| v.as_array())
        && !keywords.is_empty()
    {
        let kws: Vec<String> = keywords
            .iter()
            .filter_map(|k| k.as_str().map(String::from))
            .collect();
        if !kws.is_empty() {
            terminal_println!();
            terminal_println!("keywords: {}", kws.join(", "));
        }
    }

    if let Some(bin) = version_meta.get("bin") {
        let names: Vec<String> = match bin {
            Value::String(_) => vec![name.split('/').next_back().unwrap_or(name).to_string()],
            Value::Object(map) => map.keys().cloned().collect(),
            _ => vec![],
        };
        if !names.is_empty() {
            terminal_println!();
            terminal_println!("bin: {}", names.join(", "));
        }
    }

    if let Some(dist) = version_meta.get("dist").and_then(|v| v.as_object()) {
        terminal_println!();
        terminal_println!("dist");
        for key in [
            "tarball",
            "shasum",
            "integrity",
            "unpackedSize",
            "fileCount",
        ] {
            if let Some(v) = dist.get(key) {
                let display = match v {
                    Value::String(s) => s.clone(),
                    _ => v.to_string(),
                };
                terminal_println!(".{key}: {display}");
            }
        }
    }

    if let Some(deps) = version_meta.get("dependencies").and_then(|v| v.as_object())
        && !deps.is_empty()
    {
        terminal_println!();
        terminal_println!("dependencies:");
        for (k, v) in deps {
            if let Some(range) = v.as_str() {
                terminal_println!("{k}: {range}");
            }
        }
    }

    if let Some(maintainers) = version_meta.get("maintainers").and_then(|v| v.as_array())
        && !maintainers.is_empty()
    {
        terminal_println!();
        terminal_println!("maintainers:");
        for m in maintainers {
            let who = m
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>");
            let email = m.get("email").and_then(|v| v.as_str()).unwrap_or("");
            if email.is_empty() {
                terminal_println!("- {who}");
            } else {
                terminal_println!("- {who} <{email}>");
            }
        }
    }

    if let Some(tags) = packument.get("dist-tags").and_then(|v| v.as_object())
        && !tags.is_empty()
    {
        terminal_println!();
        terminal_println!("dist-tags:");
        for (k, v) in tags {
            if let Some(s) = v.as_str() {
                terminal_println!("{k}: {s}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Spec splitting is covered by `commands::split_name_spec_tests`; these
    // tests focus on the view-specific logic (version resolution, dotted
    // field traversal).

    #[test]
    fn resolve_version_defaults_to_latest_tag() {
        let p = serde_json::json!({
            "dist-tags": { "latest": "2.0.0", "next": "3.0.0-rc.1" },
            "versions": {
                "1.0.0": {}, "2.0.0": {}, "3.0.0-rc.1": {}
            }
        });
        assert_eq!(resolve_version(&p, None).as_deref(), Some("2.0.0"));
        assert_eq!(resolve_version(&p, Some("")).as_deref(), Some("2.0.0"));
    }

    #[test]
    fn resolve_version_follows_dist_tag() {
        let p = serde_json::json!({
            "dist-tags": { "latest": "2.0.0", "next": "3.0.0-rc.1" },
            "versions": {
                "1.0.0": {}, "2.0.0": {}, "3.0.0-rc.1": {}
            }
        });
        assert_eq!(
            resolve_version(&p, Some("next")).as_deref(),
            Some("3.0.0-rc.1")
        );
    }

    #[test]
    fn resolve_version_accepts_exact() {
        let p = serde_json::json!({
            "dist-tags": { "latest": "2.0.0" },
            "versions": { "1.0.0": {}, "2.0.0": {} }
        });
        assert_eq!(resolve_version(&p, Some("1.0.0")).as_deref(), Some("1.0.0"));
    }

    #[test]
    fn resolve_version_semver_range_picks_highest_match() {
        let p = serde_json::json!({
            "dist-tags": { "latest": "2.3.1" },
            "versions": {
                "1.0.0": {}, "2.0.0": {}, "2.3.0": {}, "2.3.1": {}, "3.0.0": {}
            }
        });
        assert_eq!(resolve_version(&p, Some("^2")).as_deref(), Some("2.3.1"));
    }

    // Each output is what pnpm 11 and 12 print.
    #[test]
    fn fields_print_as_pnpm_prints_them() {
        let packument = serde_json::json!({
            "dist-tags": { "latest": "2.0.0" },
            "time": { "created": "2015-02-24T05:53:13.392Z" },
            "versions": {
                "1.0.0": {},
                "2.0.0": {
                    "version": "2.0.0",
                    "license": "MIT",
                    "description": "one\r\ntwo\n\tthree",
                    "dependencies": { "is-number": "^6.0.0" },
                    "dist": { "unpackedSize": 6510 }
                }
            }
        });
        let info = package_info(&packument, &packument["versions"]["2.0.0"]);
        let print = |line: &str, json: bool| {
            let fields: Vec<String> = line.split(' ').map(str::to_string).collect();
            render_fields(&info, &fields, json)
        };
        for (fields, text, json) in [
            ("version", "2.0.0", "\"2.0.0\""),
            ("dist.unpackedSize", "6510", "6510"),
            ("dist-tags.latest", "2.0.0", "\"2.0.0\""),
            (
                "versions",
                "[\n  \"1.0.0\",\n  \"2.0.0\"\n]",
                "[\n  \"1.0.0\",\n  \"2.0.0\"\n]",
            ),
            ("deprecated", "", ""),
            (
                "license version",
                "license = 'MIT'\nversion = '2.0.0'",
                "{\n  \"license\": \"MIT\",\n  \"version\": \"2.0.0\"\n}",
            ),
            (
                "description",
                "one\r\ntwo\n\tthree",
                "\"one\\r\\ntwo\\n\\tthree\"",
            ),
            (
                "description version",
                "description = 'one two  three'\nversion = '2.0.0'",
                "{\n  \"description\": \"one\\r\\ntwo\\n\\tthree\",\n  \"version\": \"2.0.0\"\n}",
            ),
            (
                "deprecated versionsCount",
                "deprecated = \nversionsCount = 2",
                "{\n  \"versionsCount\": 2\n}",
            ),
            (
                "dependencies time.created",
                "dependencies = {\"is-number\":\"^6.0.0\"}\ntime.created = '2015-02-24T05:53:13.392Z'",
                "{\n  \"dependencies\": {\n    \"is-number\": \"^6.0.0\"\n  },\n  \"time.created\": \"2015-02-24T05:53:13.392Z\"\n}",
            ),
        ] {
            assert_eq!(print(fields, false), text, "view pkg {fields}");
            assert_eq!(print(fields, true), json, "view pkg {fields} --json");
        }
    }

    #[test]
    fn dotted_get_walks_object_and_array() {
        let v = serde_json::json!({
            "dist": { "tarball": "https://x" },
            "maintainers": [{ "name": "alice" }]
        });
        assert_eq!(
            dotted_get(&v, "dist.tarball").and_then(|v| v.as_str()),
            Some("https://x")
        );
        assert_eq!(
            dotted_get(&v, "maintainers.0.name").and_then(|v| v.as_str()),
            Some("alice")
        );
        assert!(dotted_get(&v, "missing").is_none());
    }
}
