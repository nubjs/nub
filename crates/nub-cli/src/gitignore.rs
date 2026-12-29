//! Which directories a project's `.gitignore` files leave out, for a walk that
//! takes each directory's own file along on its way down and never enters what
//! one leaves out. So nothing below an ignored directory can be brought back,
//! as in Git. `.git/info/exclude` and the user's own excludes file aren't read.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use aube_util::path_glob::{Dots, PathGlob};

/// The files that apply in a directory, innermost first.
#[derive(Clone, Default)]
pub(crate) struct Gitignore(Option<Rc<File>>);

struct File {
    dir: PathBuf,
    rules: Vec<Rule>,
    outer: Gitignore,
}

struct Rule {
    /// It starts with `!`.
    keep: bool,
    path: PathGlob,
}

impl Gitignore {
    /// The files above `dir`, up to the root of its repository.
    pub(crate) fn above(dir: &Path) -> Self {
        let mut above: Vec<&Path> = dir.ancestors().collect();
        let repository = above.iter().position(|at| at.join(".git").exists());
        above.truncate(repository.map_or(0, |at| at + 1));
        let outermost_first = above.into_iter().skip(1).rev();
        outermost_first.fold(Self::default(), |outer, at| outer.with_file_in(at))
    }

    pub(crate) fn with_file_in(&self, dir: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(dir.join(".gitignore")) else {
            return self.clone();
        };
        Self(Some(Rc::new(File {
            dir: dir.to_path_buf(),
            rules: text.lines().filter_map(Rule::parse).collect(),
            outer: self.clone(),
        })))
    }

    /// The last rule that matches decides, and an inner file goes first.
    pub(crate) fn leaves_out(&self, dir: &Path) -> bool {
        let mut file = self.0.as_deref();
        while let Some(at) = file {
            let path = dir.strip_prefix(&at.dir).unwrap_or(dir);
            let names: Vec<_> = path.iter().map(|name| name.to_string_lossy()).collect();
            let path = names.join("/");
            let mut rules = at.rules.iter().rev();
            if let Some(rule) = rules.find(|rule| rule.path.is_match(&path, Dots::Match)) {
                return !rule.keep;
            }
            file = at.outer.0.as_deref();
        }
        false
    }
}

impl Rule {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let pattern = line.strip_prefix('!').unwrap_or(line);
        let keep = pattern.len() < line.len();
        // `\#` and `\!` are names that start with one.
        let pattern = pattern.strip_prefix('\\').unwrap_or(pattern);
        let pattern = pattern.trim_end_matches('/');
        let path = match (pattern.strip_suffix("/**"), pattern.strip_prefix('/')) {
            // What is in `dir`, and not `dir` itself.
            (Some(dir), _) => format!("{}/*", dir.trim_start_matches('/')),
            (None, Some(path)) => path.to_string(),
            (None, None) if pattern.contains('/') => pattern.to_string(),
            // A single name matches at any depth.
            (None, None) => format!("**/{pattern}"),
        };
        Some(Self {
            keep,
            path: PathGlob::new(&path),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row is what `git check-ignore` says about the directories.
    #[test]
    fn directories_are_left_out_as_git_does() {
        // Files by directory, what they leave out, and what they don't.
        type Case<'a> = (&'a [(&'a str, &'a str)], &'a [&'a str], &'a [&'a str]);
        let cases: &[Case] = &[
            (&[("", "out/\n")], &["out", "app/out"], &["app", "outer"]),
            (&[("", "/out\r\n")], &["out"], &["app/out"]),
            (&[("", "app/out")], &["app/out"], &["out", "lib/app/out"]),
            (&[("", "**/gen/js")], &["gen/js", "app/gen/js"], &["gen"]),
            (&[("", "app/**")], &["app/src"], &["app"]),
            (&[("", "*.out\n# app\n\n")], &["cdk.out", ".out"], &["app"]),
            (
                &[("", "asset.?\ntmp-[0-9]")],
                &["asset.1", "tmp-2"],
                &["asset.10", "tmp-x"],
            ),
            (&[("", "/*\n!/src")], &["app"], &["src", "src/lib"]),
            (&[("", "\\!odd\n{a,b}")], &["!odd", "{a,b}"], &["odd", "a"]),
            (
                &[("", "gen\n"), ("app", "!gen\n/out\n")],
                &["gen", "app/out"],
                &["app/gen", "out", "app/src/out"],
            ),
        ];
        for (files, left_out, kept) in cases {
            let tmp = tempfile::tempdir().unwrap();
            for (dir, text) in *files {
                std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
                std::fs::write(tmp.path().join(dir).join(".gitignore"), text).unwrap();
            }
            let leaves_out = |dir: &str| {
                let dir = tmp.path().join(dir);
                let mut above: Vec<&Path> = dir.ancestors().skip(1).collect();
                above.retain(|at| at.starts_with(tmp.path()));
                let files = above.into_iter().rev();
                let rules = files.fold(Gitignore::default(), |rules, at| rules.with_file_in(at));
                rules.leaves_out(&dir)
            };
            for dir in *left_out {
                assert!(leaves_out(dir), "{dir} with {files:?}");
            }
            for dir in *kept {
                assert!(!leaves_out(dir), "{dir} with {files:?}");
            }
        }
    }

    #[test]
    fn files_above_a_project_count_up_to_its_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repository/apps/web");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "outside").unwrap();
        std::fs::write(tmp.path().join("repository/.gitignore"), "gen").unwrap();
        std::fs::write(tmp.path().join("repository/apps/.gitignore"), "/web/tmp").unwrap();
        assert!(!Gitignore::above(&project).leaves_out(&project.join("gen")));

        std::fs::create_dir(tmp.path().join("repository/.git")).unwrap();
        let rules = Gitignore::above(&project);
        assert!(rules.leaves_out(&project.join("gen")));
        assert!(rules.leaves_out(&project.join("tmp")));
        assert!(!rules.leaves_out(&project.join("outside")));
    }
}
