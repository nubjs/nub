//! `os`, `cpu` and `libc` as bun records them.
//!
//! bun keeps the platforms a package allows as a set over the names it knows, and
//! writes the set, not the manifest's list: in its own order, by whichever of the
//! allowed and the refused names is shorter, a single name as a bare string.

use serde_json::Value;

// The order is bun's: by length, then by name.
pub(super) const OS: &[&str] = &[
    "aix", "linux", "sunos", "win32", "darwin", "android", "freebsd", "openbsd",
];
pub(super) const CPU: &[&str] = &[
    "arm", "ppc", "x32", "x64", "ia32", "mips", "s390", "arm64", "ppc64", "s390x", "mipsel",
];
const LIBC: &[&str] = &["musl", "glibc"];

/// What `declared` allows of `known`, or `None` where it names no platform bun
/// knows and refuses none, which allows all of them.
fn allowed(known: &[&'static str], declared: &[String]) -> Option<Vec<&'static str>> {
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    // Both hold only until a name bun knows comes after them.
    let (mut any, mut unknown) = (false, false);
    for name in declared.iter().filter(|name| !name.is_empty()) {
        let (list, bare) = match name.strip_prefix('!') {
            Some(refused) => (&mut removed, refused),
            None => (&mut added, name.as_str()),
        };
        match known.iter().find(|known| **known == bare) {
            Some(known) => {
                list.push(*known);
                (any, unknown) = (false, false);
            }
            None if name == "any" => any = true,
            None => unknown |= !name.starts_with('!'),
        }
    }
    if !any && added.is_empty() && removed.is_empty() {
        return unknown.then(Vec::new);
    }
    let all = any || added.is_empty();
    let allows = |name: &&&'static str| (all || added.contains(*name)) && !removed.contains(*name);
    let allowed: Vec<_> = known.iter().filter(allows).copied().collect();
    (allowed.len() < known.len()).then_some(allowed)
}

/// The value of an entry's `os` or `cpu`, or `None` for a package that allows every
/// platform.
pub(super) fn recorded(known: &[&'static str], declared: &[String]) -> Option<Value> {
    let allowed = allowed(known, declared)?;
    if allowed.is_empty() {
        return Some(Value::from("none"));
    }
    let refused = known.iter().filter(|name| !allowed.contains(name));
    let refused: Vec<String> = refused.map(|name| format!("!{name}")).collect();
    let mut names = if allowed.len() < refused.len() {
        allowed.into_iter().map(String::from).collect()
    } else {
        refused
    };
    Some(match names.len() {
        1 => Value::from(names.remove(0)),
        _ => Value::from(names),
    })
}

/// The value of an entry's `libc`. bun writes the one a package is built for, by name.
pub(super) fn recorded_libc(declared: &[String]) -> Option<Value> {
    match allowed(LIBC, declared)?.as_slice() {
        [libc] => Some(Value::from(*libc)),
        _ => None,
    }
}
