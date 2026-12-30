//! One path for each installed file on Windows, whichever link leads to it.
//!
//! An install there links its packages with junctions, and a junction holds the folder as
//! the installer spelled it: `c:\app` from a shell that stands in `c:\app`, or
//! `C:\Users\RUNNER~1` where Windows hands out the short name. Rolldown's resolver takes
//! that text into the module id, while every other path in a build is the one Windows
//! itself gives for the folder. A package reached both ways would be in the program twice,
//! and one reached through a link would not be recognized by the folder it is in.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rolldown::plugin::{
    HookResolveIdArgs, HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext,
    PluginContextResolveOptions,
};

use super::bundle::canonicalize_for_bundler;

#[derive(Debug, Default)]
pub struct OneSpelling {
    folders: Mutex<HashMap<PathBuf, PathBuf>>,
}

impl OneSpelling {
    /// `file` by its folder's real path, and `None` where it has that already. The file's
    /// own name stays as the import wrote it.
    fn respell(&self, file: &Path) -> Option<PathBuf> {
        let (folder, name) = (file.parent()?, file.file_name()?);
        let real = {
            let mut known = self.folders.lock().ok()?;
            known
                .entry(folder.to_path_buf())
                .or_insert_with(|| canonicalize_for_bundler(folder))
                .join(name)
        };
        // Not by `==`, to which `c:\app` and `C:\app` are one path. A module id is text.
        (real.as_os_str() != file.as_os_str()).then_some(real)
    }
}

impl Plugin for OneSpelling {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:one-spelling")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        // A relative import starts from a module that has been through here.
        if args.importer.is_none() || args.specifier.starts_with('.') {
            return Ok(None);
        }
        let options = PluginContextResolveOptions {
            import_kind: args.kind,
            ..Default::default()
        };
        let Ok(resolved) = ctx
            .resolve(args.specifier, args.importer, Some(options))
            .await?
        else {
            return Ok(None);
        };
        if resolved.external.is_external() || !Path::new(resolved.id.as_str()).is_absolute() {
            return Ok(None);
        }
        let Some(real) = self.respell(Path::new(resolved.id.as_str())) else {
            return Ok(None);
        };
        let mut output = HookResolveIdOutput::from_resolved_id(resolved);
        output.id = real.to_string_lossy().into();
        // `sideEffects` patterns are matched against the module's path from its manifest.
        output.package_json_path = output.package_json_path.map(|manifest| {
            self.respell(Path::new(&manifest))
                .map_or(manifest, |real| real.to_string_lossy().into_owned())
        });
        Ok(Some(output))
    }
}
