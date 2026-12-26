//! What a project that a command makes for itself takes from the user's: the one of a `dlx`,
//! and the one that node-gyp is installed in.

use crate::diagnostic::IntoDiagnostic;
use aube_registry::config::inherited_npmrc_value;
use aube_settings::Heir;
use miette::Context;

/// Copy what a scratch install takes from the project at `root` into
/// `scratch_dir`. Each file is copied under its own name rather than merged
/// into one, so the scratch install reads a setting exactly as the project's
/// own install does: pnpm 11 takes release age from its workspace file and
/// ignores the same key in `.npmrc`.
///
/// A missing file writes nothing, and the install runs with the user's config
/// and the built-in defaults.
pub(super) fn take_project_config(
    root: &std::path::Path,
    scratch_dir: &std::path::Path,
) -> miette::Result<()> {
    take_npmrc(root, scratch_dir)?;
    take_workspace_yaml(root, scratch_dir)
}

/// The `.npmrc` half of [`take_project_config`], which carries Bun's and
/// Yarn's spellings too: the loader has already translated them.
///
/// Entries come back normalized to `key=value` pairs from the same loader
/// `install::run` consumes, so re-parsing the synthesized file yields
/// identical values: each key and value goes through [`aube_npmrc::encode`],
/// so a `#`, `;`, quote or line break in it can neither cut the value nor
/// inject another line.
fn take_npmrc(root: &std::path::Path, scratch_dir: &std::path::Path) -> miette::Result<()> {
    let entries: Vec<(String, String)> = aube_registry::config::load_project_npmrc_entries(root)
        .into_iter()
        .filter_map(|(key, value)| {
            let value = inherited_npmrc_value(Heir::Scratch, &key, value, root)?;
            Some((key, value))
        })
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    let mut body = String::new();
    for (key, value) in entries {
        // A list folded from `key[]=` lines goes back out one line per item.
        let items = if key.ends_with("[]") {
            serde_json::from_str::<Vec<String>>(&value).unwrap_or_else(|_| vec![value])
        } else {
            vec![value]
        };
        for value in items {
            body.push_str(&aube_npmrc::encode(&key));
            body.push('=');
            body.push_str(&aube_npmrc::encode(&value));
            body.push('\n');
        }
    }
    let npmrc = scratch_dir.join(".npmrc");
    aube_util::fs_atomic::atomic_write_with_permissions(&npmrc, body.as_bytes(), owner_only())
        .into_diagnostic()
        .wrap_err("failed to write the scratch .npmrc")?;
    Ok(())
}

/// For a file that can hold the project's logins.
fn owner_only() -> Option<std::fs::Permissions> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    None
}

/// The workspace-file half of [`take_project_config`]. The catalogs come along
/// so `dlx tool@catalog:` finds its version, as in pnpm. An install takes
/// settings from the file at its root and catalogs from the nearest one, which
/// differ in a `workspaces` project inside a pnpm workspace.
///
/// A file the project's own install could not read fails here too: running on
/// without it would drop the project's release-age policy unannounced.
fn take_workspace_yaml(
    root: &std::path::Path,
    scratch_dir: &std::path::Path,
) -> miette::Result<()> {
    let dir = crate::dirs::find_workspace_yaml_root(root).unwrap_or_else(|| root.to_path_buf());
    let mut config = aube_manifest::workspace::load_raw(&dir)
        .map_err(miette::Report::new)
        .wrap_err("failed to load workspace config")?;
    config.retain(|key, _| {
        matches!(key.as_str(), "catalog" | "catalogs")
            || dir == root && Heir::Scratch.takes_workspace_yaml_key(key)
    });
    if config.is_empty() {
        return Ok(());
    }
    let body = yaml_serde::to_string(&config)
        .into_diagnostic()
        .wrap_err("failed to write the scratch workspace config")?;
    let path = aube_manifest::workspace::workspace_yaml_target(scratch_dir);
    aube_util::fs_atomic::atomic_write(&path, body.as_bytes())
        .into_diagnostic()
        .wrap_err("failed to write the scratch workspace config")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npmrc_forwards_project_scope_into_scratch() {
        // A project `.npmrc` in the user's cwd is forwarded into the scratch
        // project's `.npmrc`, so a dlx install reads the same project config
        // `npx` would (registry / minimumReleaseAge / scoped auth).
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            user.path().join(".npmrc"),
            "minimumReleaseAge=4321\nregistry=https://registry.example.test/\n",
        )
        .unwrap();

        take_npmrc(user.path(), scratch.path()).unwrap();

        let written = std::fs::read_to_string(scratch.path().join(".npmrc")).unwrap();
        assert!(
            written.contains("minimumReleaseAge=4321"),
            "project minimumReleaseAge must be forwarded, got: {written:?}"
        );
        assert!(
            written.contains("registry=https://registry.example.test/"),
            "project registry must be forwarded, got: {written:?}"
        );
        // It can hold logins.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(scratch.path().join(".npmrc")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn npmrc_keeps_each_list_item() {
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            user.path().join(".npmrc"),
            "trustPolicyExclude[]=\" child \"\ntrustPolicyExclude[]=a,b\n_password=\"a#b;c\"\n",
        )
        .unwrap();

        take_npmrc(user.path(), scratch.path()).unwrap();
        assert_eq!(
            aube_registry::config::load_project_npmrc_entries(scratch.path()),
            aube_registry::config::load_project_npmrc_entries(user.path()),
        );

        let read = |dir: &std::path::Path| {
            let entries = aube_registry::config::load_project_npmrc_entries(dir);
            let (key, raw) =
                aube_settings::values::npmrc_list_entry("trustPolicyExclude", &entries).unwrap();
            aube_settings::values::npmrc_list_entry_items(key, raw, true)
        };
        assert_eq!(read(user.path()), [" child ", "a,b"]);
        assert_eq!(read(scratch.path()), read(user.path()));
    }

    #[test]
    fn npmrc_takes_only_registry_and_trust_settings() {
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            user.path().join(".npmrc"),
            "npmrc-auth-file=auth.npmrc\n\
             @acme:registry=https://npm.acme.test/\n\
             //npm.acme.test/:cafile=certs/acme.pem\n\
             fetch-timeout=9000\n\
             trustPolicy=no-downgrade\n\
             virtual-store-dir=/app/.store\n\
             pnpmfile[]=a.cjs\n\
             shamefully-hoist=true\n\
             node-linker=hoisted\n\
             some-new-setting=1\n",
        )
        .unwrap();
        std::fs::write(
            user.path().join("auth.npmrc"),
            "//npm.acme.test/:_authToken=abc\nenableModulesDir=false\n",
        )
        .unwrap();

        take_npmrc(user.path(), scratch.path()).unwrap();

        let cafile = user.path().join("certs/acme.pem");
        let mut written = aube_registry::config::load_project_npmrc_entries(scratch.path());
        written.sort();
        assert_eq!(
            written,
            [
                ("//npm.acme.test/:_authToken".to_string(), "abc".to_string()),
                (
                    "//npm.acme.test/:cafile".to_string(),
                    cafile.display().to_string()
                ),
                (
                    "@acme:registry".to_string(),
                    "https://npm.acme.test/".to_string()
                ),
                ("fetch-timeout".to_string(), "9000".to_string()),
                ("trustPolicy".to_string(), "no-downgrade".to_string()),
            ]
        );
    }

    #[test]
    fn workspace_yaml_takes_registries_trust_settings_and_catalogs() {
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let inherited = "minimumReleaseAge: 4321\n\
             minimumReleaseAgeExclude: ['@acme/*']\n\
             trustPolicy: no-downgrade\n\
             registries:\n  '@acme': https://npm.acme.test/\n\
             catalog:\n  tool: 1.0.0\n\
             catalogs:\n  next:\n    tool: 2.0.0\n";
        std::fs::write(
            user.path().join("pnpm-workspace.yaml"),
            format!(
                "packages: ['packages/*']\n\
                 nodeLinker: hoisted\n\
                 pnpmfile: hooks.cjs\n\
                 overrides:\n  dep: 1.0.0\n\
                 {inherited}"
            ),
        )
        .unwrap();

        take_project_config(user.path(), scratch.path()).unwrap();

        let written = aube_manifest::workspace::load_raw(scratch.path()).unwrap();
        assert_eq!(written, yaml_serde::from_str(inherited).unwrap());
    }

    /// Running on without the file would drop the project's release age.
    #[test]
    fn workspace_yaml_reports_a_file_it_cannot_parse() {
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(
            user.path().join("pnpm-workspace.yaml"),
            "minimumReleaseAge: [\n",
        )
        .unwrap();
        assert!(take_project_config(user.path(), scratch.path()).is_err());
    }

    #[test]
    fn npmrc_no_project_config_writes_nothing() {
        // No project `.npmrc` → no scratch `.npmrc` written; the install then
        // runs on user-scope config + built-in defaults (the prior behavior).
        let user = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();

        take_npmrc(user.path(), scratch.path()).unwrap();

        assert!(
            !scratch.path().join(".npmrc").exists(),
            "no project .npmrc should leave the scratch dir without one"
        );
    }
}
