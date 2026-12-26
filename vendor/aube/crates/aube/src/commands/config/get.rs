use super::{
    ListLocation, is_protected_key, read_merged, read_project_entries, read_user_entries,
    resolve_aliases, setting_default_value, setting_for_key,
};
use miette::miette;
use std::path::Path;

#[derive(Debug, usage_rs::Args)]
pub struct GetArgs {
    /// Setting to print.
    ///
    /// Accepts either a pnpm canonical name (e.g. `autoInstallPeers`)
    /// or an `.npmrc` alias (e.g. `auto-install-peers`).
    pub key: String,

    /// Read only your user settings.
    #[usage(short = 'g', long, conflicts = "--local")]
    pub global: bool,

    /// Print JSON.
    ///
    /// Matches `pnpm config get --json`: a missing key renders as
    /// `undefined`, a found value is JSON-encoded.
    #[usage(long)]
    pub json: bool,

    /// Read only the project's settings.
    #[usage(long, conflicts = "--global")]
    pub local: bool,
}

impl GetArgs {
    fn effective_location(&self) -> ListLocation {
        if self.global {
            ListLocation::User
        } else if self.local {
            ListLocation::Project
        } else {
            ListLocation::Merged
        }
    }
}

pub fn run(args: GetArgs) -> miette::Result<()> {
    // Refuse to echo auth-bearing keys, matching `npm config get`'s
    // protected-key guard. Without this, `config get
    // //registry.npmjs.org/:_authToken` would print the registry token.
    if is_protected_key(&args.key) {
        return Err(miette!(
            "The {} option is protected, and cannot be retrieved in this way",
            args.key
        ));
    }

    match value(&crate::dirs::cwd()?, &args.key, args.effective_location())? {
        Some(value) => print(&args, &value),
        None => println!("undefined"),
    }
    Ok(())
}

/// What the sources at `location` set `key` to, for the project around `dir`.
pub(super) fn value(
    dir: &Path,
    key: &str,
    location: ListLocation,
) -> miette::Result<Option<String>> {
    let aliases = resolve_aliases(key);
    let project = super::project_dir(dir);
    let entries: Vec<(String, String)> = match location {
        ListLocation::Merged => read_merged(&project)?,
        ListLocation::User => read_user_entries(&project)?,
        ListLocation::Project => read_project_entries(&project)?,
    };
    let found = find_value(&entries, &aliases);

    let managed_entries = super::aube_config::load_managed_entries();
    if matches!(location, ListLocation::Merged)
        && !managed_entries.is_empty()
        && let Some(meta) = setting_for_key(key)
    {
        let own = found.clone().or_else(|| setting_default_value(meta));
        let managed = aube_settings::values::apply_managed_raw(meta.name, own, &managed_entries);
        return Ok(managed.or(found));
    }
    Ok(found)
}

fn print(args: &GetArgs, value: &str) {
    let value = super::printed(&args.key, value);
    if args.json {
        println!("{}", serde_json::json!(value));
    } else {
        println!("{value}");
    }
}

pub(super) fn find_value(entries: &[(String, String)], aliases: &[String]) -> Option<String> {
    for (k, v) in entries.iter().rev() {
        if aliases.iter().any(|a| a == k) {
            return Some(v.clone());
        }
    }
    None
}
