//! pnpm's matcher for lists of name patterns (`@pnpm/matcher`): branch names in
//! `mergeGitBranchLockfilesBranchPattern`, package names in the hoist patterns,
//! `ignoredOptionalDependencies`, `peerDependencyRules.ignoreMissing` and `allowAny`,
//! `--filter` and the names given to `list`, `why`, `outdated` and `update`.
//!
//! `*` is any run of characters, `/` included, and from pnpm 11 `?` is one
//! character. Everything else is literal, case included. A leading `!` ignores:
//! a list of ignores alone matches what none of them does, and a mixed list is
//! read in order, a later ignore cancelling an earlier match and a later
//! include restoring it.

/// A compiled list of name patterns.
#[derive(Debug, Clone, Default)]
pub struct NameMatcher {
    /// Each pattern without its `!`, and whether it had one.
    patterns: Vec<(String, bool)>,
    /// `?` is one character, as from pnpm 11, and not itself.
    one_char: bool,
}

impl NameMatcher {
    pub fn new<S: AsRef<str>>(patterns: &[S], one_char: bool) -> Self {
        let patterns = patterns.iter().map(|pattern| {
            let pattern = pattern.as_ref();
            match pattern.strip_prefix('!') {
                Some(ignored) => (ignored.to_string(), true),
                None => (pattern.to_string(), false),
            }
        });
        Self {
            patterns: patterns.collect(),
            one_char,
        }
    }

    /// As the project's pnpm reads them. One that declares none reads them as pnpm 11.
    pub fn for_project<S: AsRef<str>>(patterns: &[S]) -> Self {
        Self::new(patterns, one_char())
    }

    /// For a list kept as a set, whose order is gone: its includes are read before its
    /// ignores, as a list that takes some names out of others is written.
    pub fn for_set(patterns: &std::collections::BTreeSet<String>) -> Self {
        let (ignores, includes): (Vec<&String>, Vec<&String>) =
            patterns.iter().partition(|it| it.starts_with('!'));
        let ordered: Vec<&String> = includes.into_iter().chain(ignores).collect();
        Self::for_project(&ordered)
    }

    /// Whether no name matches: there is no pattern.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn matches(&self, name: &str) -> bool {
        let hit = |pattern: &str| wildcard_match(pattern, name, self.one_char);
        if self.patterns.iter().all(|(_, ignore)| *ignore) {
            let ignored = self.patterns.iter().any(|(pattern, _)| hit(pattern));
            return !self.patterns.is_empty() && !ignored;
        }
        let mut matched = false;
        for (pattern, ignore) in &self.patterns {
            if (*ignore || !matched) && hit(pattern) {
                matched = !ignore;
            }
        }
        matched
    }
}

/// A set of names that may hold patterns, as a lockfile records
/// `ignoredOptionalDependencies`.
pub trait NamePatternSet {
    /// Whether `name` matches, as [`NameMatcher::for_set`] reads the set.
    fn matches_name(&self, name: &str) -> bool;
}

impl NamePatternSet for std::collections::BTreeSet<String> {
    fn matches_name(&self, name: &str) -> bool {
        let pattern = |it: &String| it.starts_with('!') || it.contains(['*', '?']);
        match self.iter().any(pattern) {
            true => NameMatcher::for_set(self).matches(name),
            false => self.contains(name),
        }
    }
}

/// Whether `name` matches the one `pattern`, a leading `!` being a character, as the
/// project's pnpm reads it.
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    wildcard_match(pattern, name, one_char())
}

fn one_char() -> bool {
    crate::engine_context().pnpm_reaches((11, 0, 0))
}

fn wildcard_match(pattern: &str, name: &str, one_char: bool) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut at, mut from) = (0, 0);
    // Where the last `*` was, and the first character of the name it may take.
    let mut star: Option<(usize, usize)> = None;
    while from < name.len() {
        match pattern.get(at) {
            Some('*') => {
                star = Some((at, from));
                at += 1;
            }
            Some(&c) if c == name[from] || (one_char && c == '?') => {
                at += 1;
                from += 1;
            }
            _ => match star {
                Some((star_at, taken)) => {
                    at = star_at + 1;
                    from = taken + 1;
                    star = Some((star_at, from));
                }
                None => return false,
            },
        }
    }
    pattern[at..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_reads_as_pnpm_reads_it() {
        let cases: &[(&[&str], &str, bool)] = &[
            (&["main"], "main", true),
            (&["rel/*"], "rel/1/2", true),
            (&["*"], "main", true),
            (&["[m]ain"], "main", false),
            (&["!main"], "main", false),
            (&["!other"], "main", true),
            (&["!main", "!rel/2"], "rel/1", true),
            (&["*", "!main"], "main", false),
            (&["!main", "*"], "main", true),
            (&["main", "!rel/*"], "rel/1", false),
            (&["Main"], "main", false),
            (&[], "main", false),
        ];
        for (patterns, name, matched) in cases {
            let matcher = NameMatcher::new(patterns, true);
            assert_eq!(matcher.matches(name), *matched, "{patterns:?} on {name}");
        }
        // A set has no order: its includes come first.
        let set: std::collections::BTreeSet<String> = ["*", "!fsevents"].map(String::from).into();
        assert!(!set.matches_name("fsevents"));
        assert!(set.matches_name("chokidar"));
        let set: std::collections::BTreeSet<String> = ["fsevents".to_string()].into();
        assert!(set.matches_name("fsevents") && !set.matches_name("fsevent"));
        assert!(NameMatcher::new(&["m?in"], true).matches("main"));
        assert!(!NameMatcher::new(&["m?in"], false).matches("main"));
        assert!(NameMatcher::new(&["m?in"], false).matches("m?in"));
    }
}
