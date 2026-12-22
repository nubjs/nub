//! `.npmignore` and `.gitignore` files as npm reads them, and so pnpm. It is
//! not how git does. All rules apply in order, from the package's own ignore
//! file to the innermost one, and the last that matches a file decides, even
//! when an earlier one leaves out its directory. So `*` and then `!lib/**`
//! packs `lib`.

use super::glob::{PathPattern, expand_braces};
use std::path::Path;
use std::sync::LazyLock;

/// What npm leaves out of every directory unless its ignore file says
/// otherwise. `.git` and `.npmrc` aren't here because nothing brings them back.
static DEFAULTS: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    parse(
        ".npmignore
         .gitignore
         .svn
         .hg
         CVS
         /.lock-wscript
         /.wafpickle-*
         /build/config.gypi
         npm-debug.log
         .*.swp
         .DS_Store
         ._*
         *.orig
         **/{.svn,.hg,CVS,.DS_Store,._*}/**
         /archived-packages/**",
    )
});

/// What npm packs from the project dir whatever the rules say.
static ALWAYS_PACKED: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    parse(
        "/readme{,.*[^~$]}
         /copying{,.*[^~$]}
         /license{,.*[^~$]}
         /licence{,.*[^~$]}",
    )
});

/// Whether npm leaves out whatever has this name. That it leaves out what is in
/// a directory, as with `archived-packages`, says nothing about the name.
pub(super) fn is_left_out_by_default(name: &str) -> bool {
    let name = name.to_lowercase();
    let mut rules = DEFAULTS.iter();
    rules.any(|rule| rule.matches(&[name.as_str()], Item::File))
}

pub(super) fn is_always_packed(name: &str) -> bool {
    let name = name.to_lowercase();
    let mut rules = ALWAYS_PACKED.iter();
    rules.any(|rule| rule.matches(&[name.as_str()], Item::File))
}

/// The ignore files of the directories being read, outermost first.
#[derive(Default)]
pub(super) struct IgnoreRules {
    levels: Vec<Level>,
}

struct Level {
    /// How many names lead to the directory.
    depth: usize,
    /// Whether the outer rules pack the directory itself. If they only lead
    /// into it, its own rules can't bring back what the outer ones leave out.
    is_packed: bool,
    rules: Vec<Rule>,
}

/// What a path is matched as.
#[derive(Clone, Copy, PartialEq)]
enum Item {
    File,
    /// A directory, with everything in it.
    WholeDirectory,
    /// A directory that has to be read, for which it is enough that a `!` rule
    /// leads into it.
    Directory,
}

impl IgnoreRules {
    /// Adds the rules for what is in `dir`, which is `rel` in the package: the
    /// defaults, then its `.npmignore` or else its `.gitignore`.
    pub(super) fn enter(&mut self, dir: &Path, rel: &str) {
        let files = [".npmignore", ".gitignore"].map(|name| dir.join(name));
        let rules = match files.iter().find(|file| file.is_file()).map(std::fs::read) {
            Some(Ok(text)) => parse(&String::from_utf8_lossy(&text)),
            Some(Err(err)) => {
                tracing::debug!("pack: no ignore rules from {}: {err}", dir.display());
                Vec::new()
            }
            None => Vec::new(),
        };
        let level = Level {
            depth: rel.split('/').filter(|name| !name.is_empty()).count(),
            is_packed: self.keeps(rel, Item::File) || self.keeps(rel, Item::WholeDirectory),
            rules,
        };
        self.levels.push(level);
    }

    pub(super) fn leave(&mut self) {
        self.levels.pop();
    }

    pub(super) fn keeps_file(&self, rel: &str) -> bool {
        self.keeps(rel, Item::File)
    }

    pub(super) fn leads_into(&self, rel: &str) -> bool {
        self.keeps(rel, Item::Directory)
    }

    /// Whether a rule leaves out a directory that the file is in, and no later
    /// one brings back the file or a directory between the two. npm packs that
    /// file if it reads the directory for another one: after `private`,
    /// `!private/a.js` packs all of `private`.
    pub(super) fn leaves_out_directory_of(&self, rel: &str) -> bool {
        let rel = rel.to_lowercase();
        let names: Vec<&str> = rel.split('/').collect();
        let mut left_out_by = None;
        for len in 1..=names.len() {
            let item = if len == names.len() {
                Item::File
            } else {
                Item::Directory
            };
            let levels = self.levels.iter().filter(|level| level.depth < len);
            let rules = levels.flat_map(|level| {
                let rules = DEFAULTS.iter().chain(&level.rules);
                rules.map(|rule| (rule, &names[level.depth..len]))
            });
            let last = rules
                .enumerate()
                .filter(|(_, (rule, names))| rule.matches_itself(names, item))
                .last();
            let Some((at, (rule, _))) = last else {
                continue;
            };
            if !rule.keep {
                left_out_by = left_out_by.max(Some(at));
            } else if left_out_by < Some(at) {
                left_out_by = None;
            }
        }
        left_out_by.is_some()
    }

    fn keeps(&self, rel: &str, item: Item) -> bool {
        let rel = rel.to_lowercase();
        let names: Vec<&str> = rel.split('/').collect();
        let mut is_kept = true;
        for level in &self.levels {
            if !is_kept && !level.is_packed {
                continue;
            }
            for rule in DEFAULTS.iter().chain(&level.rules) {
                if rule.keep != is_kept && rule.matches(&names[level.depth..], item) {
                    is_kept = rule.keep;
                }
            }
        }
        is_kept
    }
}

/// One line of an ignore file.
struct Rule {
    /// It starts with `!`.
    keep: bool,
    /// What its braces expand to.
    patterns: Vec<RulePattern>,
}

struct RulePattern {
    path: PathPattern,
    /// A single name matches at any depth, `/name` only next to the file.
    is_name: bool,
    /// It ends in a slash.
    only_directories: bool,
}

fn parse(text: &str) -> Vec<Rule> {
    text.lines().filter_map(Rule::parse).collect()
}

impl Rule {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if line.starts_with('#') {
            return None;
        }
        let pattern = line.trim_start_matches('!');
        let patterns = expand_braces(&pattern.to_lowercase());
        let patterns = patterns.iter().map(|pattern| RulePattern {
            path: PathPattern::new(pattern.split('/')),
            is_name: !pattern.trim_end_matches('/').contains('/'),
            only_directories: pattern.ends_with('/'),
        });
        Some(Self {
            keep: (line.len() - pattern.len()) % 2 == 1,
            patterns: patterns
                .filter(|pattern| !pattern.path.is_empty())
                .collect(),
        })
    }

    /// Whether this is a rule for the path with these lowercase names.
    fn matches(&self, names: &[&str], item: Item) -> bool {
        self.matches_itself(names, item)
            || self.keep
                && item == Item::Directory
                && self
                    .patterns
                    .iter()
                    .any(|pattern| pattern.path.leads_into(names))
    }

    /// The same without the directories that a `!` rule only leads into.
    fn matches_itself(&self, names: &[&str], item: Item) -> bool {
        let is_dir = item != Item::File;
        self.patterns.iter().any(|pattern| {
            let is_name = pattern.is_name && (item == Item::Directory || !pattern.only_directories);
            let names_to_match = match names {
                [.., name] if is_name => std::slice::from_ref(name),
                _ => names,
            };
            (is_dir || !pattern.only_directories) && pattern.path.is_match(names_to_match, is_dir)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Directories with their ignore file, and the files that are packed then.
    type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str]);

    /// Every row is what npm packs.
    #[test]
    fn rules_apply_in_order_and_the_last_match_decides() {
        let files = [
            ".gitignore",
            "a.js",
            "dist/a.js",
            "dist/b.js",
            "lib/a.js",
            "lib/sub/.npmignore",
            "lib/sub/a.js",
            "lib/sub/b.js",
        ];
        let lib = ["lib/a.js", "lib/sub/a.js", "lib/sub/b.js"];
        let sub = ["lib/sub/a.js", "lib/sub/b.js"];
        let cases: &[Case] = &[
            // Only what a later rule brings back.
            (&[("", "*\n!lib/**")], &lib),
            (&[("", "*\n!/lib/**/*.js\n")], &lib),
            (&[("", "/*\n!lib")], &lib),
            (&[("", "*\n!lib/sub/b.js")], &["lib/sub/b.js"]),
            (&[("", "*\n!lib/**\nlib/sub/")], &["lib/a.js"]),
            (&[("", "*\n!*.js")], &["a.js"]),
            (&[("", "*\n!.gitignore")], &[".gitignore"]),
            // `!` can't bring back a file whose directory isn't read.
            (&[("", "dist\nlib\n!b.js")], &["a.js"]),
            (
                &[("", "lib\ndist\n!dist/b.js")],
                &["a.js", "dist/a.js", "dist/b.js"],
            ),
            // The rules of `lib/sub` go last, if `lib/sub` itself is packed.
            (
                &[("", "/*\n!/lib\na.js"), ("lib/sub", "!a.js\nb.js")],
                &["lib/sub/a.js"],
            ),
            (
                &[("", "*\n!lib/*/b.js"), ("lib/sub", "!a.js")],
                &["lib/sub/b.js"],
            ),
            // One line.
            (&[("", "/*\n!/lib\nA.JS")], &["lib/sub/b.js"]),
            (&[("", "/{a.js,dist}\n/lib/!(sub)")], &sub),
            (
                &[("", "\u{feff}a.js \r\n#dist\n\r\n dist/ \r\n")],
                &["lib/sub/b.js"],
            ),
            (&[("", "a.js\n!!dist\n./lib")], &["lib/sub/b.js"]),
        ];
        for (ignore_files, expected) in cases {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tmp.path().join("lib/sub")).unwrap();
            for (dir, text) in *ignore_files {
                std::fs::write(tmp.path().join(dir).join(".npmignore"), text).unwrap();
            }
            let is_kept = |file: &&str| {
                let mut rules = IgnoreRules::default();
                rules.enter(tmp.path(), "");
                for (at, _) in file.match_indices('/') {
                    let dir = &file[..at];
                    if !rules.leads_into(dir) {
                        return false;
                    }
                    rules.enter(&tmp.path().join(dir), dir);
                }
                rules.keeps_file(file)
            };
            let kept: Vec<&str> = files.into_iter().filter(is_kept).collect();
            assert_eq!(kept, *expected, "ignore files: {ignore_files:?}");
        }
    }
}
