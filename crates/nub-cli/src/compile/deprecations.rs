//! The warnings that Node keeps to itself in a program that isn't compiled: some deprecations
//! that a package causes, and [`TYPELESS`].
//!
//! `url.parse()` prints a warning, but not where a file under `node_modules` calls it, since
//! whoever runs the program can't do anything about that. In a bundle the packages have no
//! such place. So the program starts with `--disable-warning` for each of these that a
//! package in it can cause. The flag is for the whole program, and what its own files cause
//! is theirs to see, so there is none for what the text of one of them may cause.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_span::SourceType;

use super::absent::owning_package;
use super::bundle::BundledFile;
use super::parsed::Parsed;

type Version = (u64, u64, u64);

struct Deprecation {
    code: &'static str,
    /// Whether this Node prints it for a program and not for a package.
    is_kept: fn(Version) -> bool,
    /// Whether a module with this text may cause it.
    may_cause: fn(&str) -> bool,
}

const KNOWN: [Deprecation; 3] = [
    Deprecation {
        code: "DEP0005",
        is_kept: |_| true,
        may_cause: |code| {
            let called = |(at, _)| code[at + "Buffer".len()..].trim_start().starts_with('(');
            words(code, "Buffer").any(called)
        },
    },
    Deprecation {
        code: "DEP0040",
        is_kept: |node| node >= (23, 7, 0) || ((22, 14, 0)..(23, 0, 0)).contains(&node),
        may_cause: |code| code.contains("punycode"),
    },
    Deprecation {
        code: "DEP0169",
        is_kept: |node| node >= (24, 0, 0),
        may_cause: takes_url_apart,
    },
];

/// Which of [`KNOWN`] the modules of a bundle may cause, a bit for each.
#[derive(Debug, Default)]
pub struct Causes {
    own: AtomicU8,
    packages: AtomicU8,
}

impl Causes {
    pub(super) fn note(&self, file: &str, code: &str) {
        let seen = match owning_package(file) {
            Some(_) => &self.packages,
            None => &self.own,
        };
        for (index, one) in KNOWN.iter().enumerate() {
            let bit = 1 << index;
            if seen.load(Ordering::Relaxed) & bit == 0 && (one.may_cause)(code) {
                seen.fetch_or(bit, Ordering::Relaxed);
            }
        }
    }

    /// The options for `node`, `None` for one that isn't known yet. `shipped` are the files
    /// that the program has beside the bundle.
    pub(super) fn flags<'a>(
        &self,
        node: Option<Version>,
        shipped: impl Iterator<Item = &'a Path>,
    ) -> Vec<String> {
        if self.packages.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        for file in shipped.filter(|it| SourceType::from_path(it).is_ok()) {
            if let Ok(code) = std::fs::read_to_string(file) {
                self.note(&file.to_string_lossy(), &code);
            }
        }
        let quiet = self.packages.load(Ordering::Relaxed) & !self.own.load(Ordering::Relaxed);
        KNOWN
            .iter()
            .enumerate()
            .filter(|(index, one)| quiet & (1 << index) != 0 && node.is_none_or(one.is_kept))
            .map(|(_, one)| format!("--disable-warning={}", one.code))
            .collect()
    }
}

/// What Node says of an ES module in a `.js` or `.ts` file when the program's `package.json` has
/// no `"type"`, and that it should get one. A program unpacks a `package.json` without it on
/// purpose, to a place where nobody can add it.
const TYPELESS: &str = "MODULE_TYPELESS_PACKAGE_JSON";

/// The option for a program that has such a module among the files beside its bundle: `shipped`
/// from where they are, and `copied` by the bundler.
pub(super) fn typeless<'a>(
    mut shipped: impl Iterator<Item = &'a Path>,
    copied: &[BundledFile],
) -> Option<String> {
    let may_warn = |file: &Path| {
        file.extension().is_some_and(|it| it == "js" || it == "ts")
            && owning_package(&file.to_string_lossy()).is_none()
    };
    let is_module = |file: &Path, code: &[u8]| {
        Parsed::read(file, &String::from_utf8_lossy(code))
            .is_some_and(|it| ModuleSyntax::of(it.program()).is_esm())
    };
    let warns = shipped
        .any(|file| may_warn(file) && std::fs::read(file).is_ok_and(|code| is_module(file, &code)))
        || copied.iter().any(|it| {
            let file = Path::new(&it.name);
            may_warn(file) && is_module(file, &it.bytes)
        });
    warns.then(|| format!("--disable-warning={TYPELESS}"))
}

/// Where `word` stands in `code` as a word of its own.
fn words<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
    let in_name = |it: char| it.is_alphanumeric() || it == '_' || it == '$';
    code.match_indices(word).filter(move |(at, _)| {
        !code[..*at].ends_with(in_name) && !code[at + word.len()..].starts_with(in_name)
    })
}

/// Whether `code` may call `parse`, `resolve` or `format` of `url`. All three parse.
fn takes_url_apart(code: &str) -> bool {
    let quote = ['"', '\'', '`'];
    let taken = words(code, "url").filter_map(|(at, _)| {
        let before = code[..at].trim_end_matches("node:").strip_suffix(quote)?;
        code[at + "url".len()..]
            .starts_with(quote)
            .then_some(before)
    });
    taken.into_iter().any(|before| {
        let before = before.trim_end().trim_end_matches("require(");
        let before = before.trim_end_matches("from").trim_end();
        let before = before.trim_end_matches('=').trim_end();
        // The names it takes, or else any that the file has.
        let names = before
            .strip_suffix('}')
            .and_then(|before| before.rsplit('{').next())
            .unwrap_or(code);
        let of_others = ["JSON.", "Promise.", "path.", "util."];
        ["parse", "resolve", "resolveObject", "format"]
            .iter()
            .any(|name| {
                words(names, name)
                    .any(|(at, _)| !of_others.iter().any(|it| names[..at].ends_with(it)))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(modules: &[(&str, &str)], node: Option<Version>) -> String {
        let causes = Causes::default();
        for (file, code) in modules {
            causes.note(file, code);
        }
        let flags = causes.flags(node, std::iter::empty());
        flags.join(" ").replace("--disable-warning=", "")
    }

    #[test]
    fn a_warning_goes_only_where_node_keeps_it_and_no_own_file_may_cause_it() {
        let package = (
            "/app/node_modules/old/index.js",
            "require('punycode'); require(\"url\").parse(a); new Buffer(1);",
        );
        let of = |own: &str, node| flags(&[package, ("/app/main.js", own)], Some(node));
        let own = "import { fileURLToPath } from 'node:url'; import { resolve } from 'path';\n\
                   resolve(JSON.parse(Buffer.from(b))); toBuffer(1); const url = 'url:parse';";
        for (node, codes) in [
            ((20, 11, 0), "DEP0005"),
            ((22, 13, 0), "DEP0005"),
            ((22, 14, 0), "DEP0005 DEP0040"),
            ((23, 6, 1), "DEP0005"),
            ((24, 0, 0), "DEP0005 DEP0040 DEP0169"),
        ] {
            assert_eq!(of(own, node), codes, "{node:?}");
        }
        assert_eq!(flags(&[package], None), "DEP0005 DEP0040 DEP0169");
        assert_eq!(flags(&[("/app/main.js", package.1)], None), "");
        for (own, codes) in [
            ("Buffer (5)", "DEP0040 DEP0169"),
            ("import p from 'punycode/'", "DEP0005 DEP0169"),
            ("import { URL, parse as p } from 'url'", "DEP0005 DEP0040"),
            ("const { format } = require('node:url')", "DEP0005 DEP0040"),
            ("import u from \"url\"; u.resolve(a, b)", "DEP0005 DEP0040"),
        ] {
            assert_eq!(of(own, (26, 0, 0)), codes, "{own}");
        }
    }

    #[test]
    fn a_module_that_no_manifest_calls_one_is_not_reported() {
        let option = |name: &str, code: &str| {
            let (name, bytes) = (name.to_string(), code.as_bytes().to_vec());
            typeless(std::iter::empty(), &[BundledFile { name, bytes }])
        };
        let quiet = Some("--disable-warning=MODULE_TYPELESS_PACKAGE_JSON".to_string());
        for (file, code) in [
            (
                "/app/w.js",
                "import { parentPort } from 'node:worker_threads'",
            ),
            ("/app/w.ts", "export const a: number = 1"),
            ("w.js", "await 1"),
        ] {
            assert_eq!(option(file, code), quiet, "{file}: {code}");
        }
        for (file, code) in [
            ("/app/w.mjs", "export {}"),
            ("/app/w.js", "require('./a'); import('./b')"),
            ("/app/w.ts", "import type { A } from './a.ts'"),
            ("/app/page.html", "export {}"),
            ("/app/node_modules/dep/index.js", "export {}"),
        ] {
            assert_eq!(option(file, code), None, "{file}: {code}");
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("w.js");
        std::fs::write(&file, "export {}").unwrap();
        assert_eq!(typeless([file.as_path()].into_iter(), &[]), quiet);
    }
}
