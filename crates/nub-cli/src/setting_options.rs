//! pnpm's options that only spell a setting, which it takes on most of its commands.
//!
//! No parser of Nub's declares them, so a command's help names what the command itself
//! consults. [`crate::switches::take_settings`] takes them off the line of any command that
//! doesn't have an option of the name.

use aube_settings::meta;
use aube_settings::values::to_kebab_case;

/// The settings that scripts spell this way, by their options.
const SETTINGS: &[&str] = &[
    "child-concurrency",
    "dangerously-allow-all-builds",
    "fetch-retries",
    "fetch-retry-factor",
    "fetch-retry-maxtimeout",
    "fetch-retry-mintimeout",
    "fetch-timeout",
    "lockfile",
    "network-concurrency",
    "package-import-method",
    "store-dir",
    "strict-peer-dependencies",
    "unsafe-perm",
];

/// Switches that change nothing here. The first groups what the scripts of several projects
/// print, and `--no-runtime` leaves out a Node that pnpm would install for `devEngines`.
const IGNORED: &[&str] = &["aggregate-output", "runtime"];

/// Not a setting: pnpm ignores it as `--config.ignore-workspace`.
pub(crate) const IGNORE_WORKSPACE: &str = "ignore-workspace";

/// An option at the start of `words`.
pub(crate) struct Spelled {
    pub(crate) name: String,
    pub(crate) value: String,
    /// How many words it spans.
    pub(crate) width: usize,
}

/// How many words the option at the start of `words` spans.
pub(crate) fn span(words: &[String]) -> Option<usize> {
    match read(words) {
        Ok(option) => option.map(|option| option.width),
        // An attached value that isn't one, or a value that is missing.
        Err(_) => words
            .first()
            .map(|word| if word.contains('=') { 1 } else { 2 }),
    }
}

pub(crate) fn read(words: &[String]) -> Result<Option<Spelled>, String> {
    let Some((option, attached)) = words.first().and_then(|word| parse(word)) else {
        return Ok(None);
    };
    let next = words.get(1).map(String::as_str);
    let next = next.filter(|_| attached.is_none());
    let name = option.name;
    let (value, detached) = if option.takes_value {
        let value = attached.or(next);
        let value = value.ok_or_else(|| format!("'--{name}' needs a value"))?;
        (value.to_string(), next.is_some())
    } else {
        let next = next.filter(|word| matches!(*word, "true" | "false"));
        let on = match attached.or(next) {
            // nopt reads an empty value as the bare switch.
            None | Some("true" | "") => true,
            Some("false") => false,
            Some(other) => return Err(crate::switches::refused_value(other, &format!("--{name}"))),
        };
        ((on != option.negated).to_string(), next.is_some())
    };
    Ok(Some(Spelled {
        name: name.to_string(),
        value,
        width: 1 + usize::from(detached),
    }))
}

struct Parsed<'w> {
    name: &'w str,
    takes_value: bool,
    negated: bool,
}

/// The option that `word` is, and the value attached to it.
fn parse(word: &str) -> Option<(Parsed<'_>, Option<&str>)> {
    let body = word.strip_prefix("--")?;
    let (name, attached) = match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    };
    let (name, negated) = match name.strip_prefix("no-") {
        Some(name) => (name, true),
        None => (name, false),
    };
    let takes_value = SETTINGS.contains(&name) && !is_switch(name);
    let known = [SETTINGS, IGNORED, &[IGNORE_WORKSPACE]]
        .iter()
        .any(|names| names.contains(&name));
    let option = Parsed {
        name,
        takes_value,
        negated,
    };
    (known && !(takes_value && negated)).then_some((option, attached))
}

fn is_switch(name: &str) -> bool {
    let mut settings = meta::all().filter(|setting| to_kebab_case(setting.name) == name);
    settings.any(|setting| setting.type_ == "bool")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An option without a setting would go by unnoticed, since a name that nothing looks up
    /// isn't an error.
    #[test]
    fn every_option_spells_a_setting() {
        for option in SETTINGS {
            let is_setting = meta::all().any(|setting| to_kebab_case(setting.name) == *option);
            assert!(is_setting, "--{option}");
        }
    }
}
