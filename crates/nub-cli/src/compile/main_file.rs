//! Which file a package without `exports` is loaded from.
//!
//! Node reads `main`, then `index.js`, and never `module`. The two files a package names
//! there can differ in more than their format: `isobject` exports a function from one and
//! an object holding it from the other. So `main` is what the bundle takes.
//!
//! `module` is the way out for a package whose `main` a bundle can't hold. A UMD file
//! passes `require` to a function, and a `require("./part")` through that parameter is a
//! plain call: nothing says which file it means until it runs.
//!
//! The file it takes also decides what `import d from "./file.cjs"` gives. Node says
//! `module.exports`, whatever the package calls itself. A bundler says `exports.default`
//! when the file marks itself as compiled from an ES module, unless the importing file's
//! package says `"type": "module"`. Node needs no `type` for a file that is written as an
//! ES module, so [`MainFile::type_for_imports`] says which files get Node's answer.
//!
//! TypeScript that is compiled to CommonJS has a `require` for each `import`, so a package
//! with a file for each of the two gives it the one for `require`: the same copy that the
//! CommonJS packages beside it load.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookUsage, Plugin, PluginContext, PluginContextResolveOptions,
    SharedLoadPluginContext,
};
use rolldown_common::{ImportKind, ModuleDefFormat, ModuleType, ResolvedId};
use rolldown_utils::url::clean_url;

use super::absent::package_of;
use super::bundle::{
    CommonJsEmit, answer_from, answer_with, canonicalize_for_bundler, compiles_to_commonjs,
    requires_through_a_parameter,
};
use super::loads::Loads;
use super::native::resolve_package_root;

/// What the bundler's own resolver reads. [`MainFile`] holds the rest of the rule, so a
/// bundler that takes one needs the other.
pub fn fields() -> Option<Vec<String>> {
    Some(vec!["main".to_string()])
}

/// After a `module` file's path, the id of a module that has what the file exports and all of
/// it as its default. That is what an `import` gets from the `main` file in Node.
const WITH_DEFAULT: &str = "?default";

type Answers<T> = Mutex<HashMap<String, T>>;

/// What `ask` says of `file`, which is read for it the first time only.
fn once<T: Copy>(answers: &Answers<T>, file: &str, ask: impl FnOnce() -> T) -> T {
    if let Some(known) = answers.lock().ok().and_then(|all| all.get(file).copied()) {
        return known;
    }
    let answer = ask();
    if let Ok(mut all) = answers.lock() {
        all.insert(file.to_string(), answer);
    }
    answer
}

/// Which files are TypeScript that is compiled to CommonJS.
#[derive(Debug, Default)]
pub struct Emits {
    /// `--tsconfig`.
    tsconfig: Option<PathBuf>,
    known: Answers<Option<CommonJsEmit>>,
}

impl Emits {
    pub(super) fn of(&self, file: &str) -> Option<CommonJsEmit> {
        once(&self.known, file, || {
            compiles_to_commonjs(file, self.tsconfig.as_deref())
        })
    }
}

/// The packages taken from their `module` file. Node never loads one, so it is written for
/// what a bundler makes of its imports.
///
/// A file of such a package can be imported by its path too, and a file that is loaded
/// before its package is known gets Node's answer. Which comes first depends on how the
/// bundler's threads run, so the bundle is made again then, with the packages known from
/// the start.
#[derive(Debug, Clone, Default)]
pub struct FromModule(Arc<Mutex<Taken>>);

#[derive(Debug, Default)]
struct Taken {
    packages: BTreeSet<PathBuf>,
    /// The files that were asked about and belonged to none of them.
    others: HashSet<String>,
}

impl Taken {
    /// Whether `file` belongs to one of them. What is installed inside a package doesn't, and
    /// with `require("..")` that can be all that a project has installed.
    fn holds(&self, file: &str) -> bool {
        let installed = |inside: &Path| inside.iter().any(|name| name == "node_modules");
        self.packages.iter().any(|package| {
            let inside = Path::new(file).strip_prefix(package);
            inside.is_ok_and(|inside| !installed(inside))
        })
    }
}

impl FromModule {
    fn add(&self, package: PathBuf) {
        self.0.lock().unwrap().packages.insert(package);
    }

    fn holds(&self, file: &str) -> bool {
        let mut taken = self.0.lock().unwrap();
        let held = taken.holds(file);
        if !held {
            taken.others.insert(file.to_string());
        }
        held
    }

    /// Whether the bundle that was just made asked about a file before its package was known.
    pub fn came_late(&self) -> bool {
        let mut taken = self.0.lock().unwrap();
        let others = std::mem::take(&mut taken.others);
        others.iter().any(|file| taken.holds(file))
    }
}

#[derive(Debug, Default)]
pub struct MainFile {
    manifests: Mutex<HashMap<PathBuf, Option<Manifest>>>,
    /// Per file a `main` led to, whether a bundle can't hold it.
    unbundlable: Answers<bool>,
    pub emits: Arc<Emits>,
    from_module: FromModule,
    pub loads: Arc<Mutex<Loads>>,
    typed: OnceLock<Option<tempfile::TempDir>>,
}

#[derive(Debug, Clone)]
struct Manifest {
    exports: bool,
    module: Option<PathBuf>,
    format: ModuleDefFormat,
}

impl MainFile {
    pub fn new(
        tsconfig: Option<PathBuf>,
        target_node: Option<(u64, u64, u64)>,
        from_module: &FromModule,
    ) -> Self {
        let loads = Loads {
            target_node,
            ..Loads::default()
        };
        Self {
            emits: Arc::new(Emits {
                tsconfig,
                ..Emits::default()
            }),
            loads: Arc::new(Mutex::new(loads)),
            from_module: from_module.clone(),
            ..Self::default()
        }
    }

    fn manifest(&self, dir: &Path) -> Option<Manifest> {
        let mut known = self.manifests.lock().ok()?;
        if let Some(found) = known.get(dir) {
            return found.clone();
        }
        let found = nub_core::package_json::load::<serde_json::Value>(dir.join("package.json"))
            .ok()
            .map(|manifest| Manifest {
                exports: manifest.get("exports").is_some_and(|map| !map.is_null()),
                module: manifest["module"].as_str().map(|file| dir.join(file)),
                format: match manifest["type"].as_str() {
                    Some("module") => ModuleDefFormat::EsmPackageJson,
                    Some("commonjs") => ModuleDefFormat::CjsPackageJson,
                    _ => ModuleDefFormat::Unknown,
                },
            });
        known.insert(dir.to_path_buf(), found.clone());
        found
    }

    /// The package directory `specifier` names, and the `module` file its manifest offers.
    /// `None` when an `exports` map or a file of that name answers instead.
    fn module_file(&self, specifier: &str, importer: &str) -> Option<(PathBuf, PathBuf)> {
        let importer = Path::new(clean_url(importer));
        let dir = if let Some(package) = package_of(specifier) {
            let root = resolve_package_root(importer, package)?;
            if self.manifest(&root)?.exports {
                return None;
            }
            root.join(specifier[package.len()..].trim_start_matches('/'))
        } else if specifier.starts_with('.') {
            importer.parent()?.join(specifier)
        } else {
            return None;
        };
        let module = self.manifest(&dir)?.module?;
        Some((canonicalize_for_bundler(&dir), module))
    }

    fn is_unbundlable(&self, file: &str) -> bool {
        once(&self.unbundlable, file, || {
            std::fs::read_to_string(clean_url(file))
                .is_ok_and(|source| requires_through_a_parameter(file, &source))
        })
    }

    /// The `"type"` the bundler has to read for a file's imports of CommonJS to give what
    /// they give when the file isn't compiled. `None` where the package's own is right.
    ///
    /// In a package that names none, Node goes by how the file is written. TypeScript that
    /// is compiled to CommonJS has `require` calls for imports, and its compiler's rule for
    /// them is the one the bundler has without a type, whatever the package says.
    fn type_for_imports(&self, found: &ResolvedId) -> Option<&'static str> {
        if !goes_by_type(Path::new(found.id.as_str())) || self.from_module.holds(&found.id) {
            return None;
        }
        let commonjs = self.emits.of(&found.id).is_some();
        match found.module_def_format {
            ModuleDefFormat::Unknown if !commonjs => Some("module"),
            ModuleDefFormat::CjsPackageJson if commonjs => Some("none"),
            _ => None,
        }
    }

    /// `found` as the plugin's answer. `None` where an answer can't hold all of it, and the
    /// bundler has to look it up again: a built-in, and a file with a query.
    ///
    /// The bundler reads the type from the manifest a file comes with, so the file gets
    /// another one where that isn't right. A `"module"` has the same meaning for a CommonJS
    /// file, whose only imports are the `import()` calls Node treats alike everywhere.
    fn answer(&self, ctx: &PluginContext, mut found: ResolvedId) -> Option<HookResolveIdOutput> {
        let path = Path::new(found.id.as_str());
        if found.external.is_external()
            || !path.is_absolute()
            || clean_url(&found.id).len() != found.id.len()
        {
            return None;
        }
        // The bundler asks the outermost manifest of an installed package where the nearest
        // names no type, and always for `.jsx` and `.tsx`.
        if goes_by_type(path) {
            let mut folders = path.ancestors().skip(1);
            let nearest = folders.find_map(|dir| self.manifest(dir));
            found.module_def_format = nearest.map_or(ModuleDefFormat::Unknown, |it| it.format);
        }
        let manifest = self
            .type_for_imports(&found)
            .and_then(|named| self.typed_manifest(named));
        Some(match manifest {
            Some(manifest) => answer_from(found, &manifest),
            None => answer_with(ctx, found),
        })
    }

    fn typed_manifest(&self, named: &str) -> Option<PathBuf> {
        let dir = self.typed.get_or_init(|| {
            let dir = tempfile::tempdir().ok()?;
            for named in ["module", "none"] {
                let manifest = format!(r#"{{"type":"{named}"}}"#);
                std::fs::write(dir.path().join(named), manifest).ok()?;
            }
            Some(dir)
        });
        Some(dir.as_ref()?.path().join(named))
    }
}

fn goes_by_type(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ["js", "jsx", "ts", "tsx"].iter().any(|one| ext == *one))
}

impl Plugin for MainFile {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:main-file")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let Some(file) = args.id.strip_suffix(WITH_DEFAULT) else {
            return Ok(None);
        };
        let file = serde_json::to_string(file)?;
        Ok(Some(HookLoadOutput {
            code: format!(
                "import * as all from {file};\nexport * from {file};\nexport {{ all as default }};\n"
            )
            .into(),
            module_type: Some(ModuleType::Js),
            ..Default::default()
        }))
    }

    async fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> HookResolveIdReturn {
        if !matches!(
            args.kind,
            ImportKind::Import | ImportKind::DynamicImport | ImportKind::Require
        ) {
            return Ok(None);
        }
        let resolve = async |specifier: &str, import_kind| {
            let options = PluginContextResolveOptions {
                import_kind,
                ..Default::default()
            };
            ctx.resolve(specifier, args.importer, Some(options)).await
        };
        let importer = args.importer.and_then(|file| self.emits.of(file));
        let kind = match (args.kind, importer) {
            (ImportKind::Import, Some(_)) => ImportKind::Require,
            (ImportKind::DynamicImport, Some(importer)) if importer.requires_dynamic => {
                ImportKind::Require
            }
            _ => args.kind,
        };
        let mut found = resolve(args.specifier, kind).await?;
        if found.is_err() && kind != args.kind {
            // Nub answers a `require` with a package's file for `import` when it has no other.
            found = resolve(args.specifier, args.kind).await?;
        }
        // An alias or a tsconfig path can lead out of the package, and then this isn't the
        // one being loaded.
        let module = args
            .importer
            .and_then(|importer| self.module_file(args.specifier, importer))
            .filter(|(dir, _)| {
                found.as_ref().map_or(true, |main| {
                    !main.external.is_external()
                        && Path::new(main.id.as_str()).starts_with(dir)
                        && self.is_unbundlable(&main.id)
                })
            });
        if let Some((dir, module)) = module {
            let node_imports = kind != ImportKind::Require
                && !args
                    .importer
                    .is_some_and(|file| self.from_module.holds(file));
            let manifest = dir.join("package.json");
            self.from_module.add(dir);
            found = resolve(&module.to_string_lossy(), kind).await?;
            if let Ok(file) = &found
                && node_imports
            {
                let id = format!("{}{WITH_DEFAULT}", file.id);
                // It counts for as much as the file does, where the package says that an
                // import nothing is taken from can go.
                return Ok(Some(HookResolveIdOutput {
                    id: id.into(),
                    ..answer_from(file.clone(), &manifest)
                }));
            }
        }
        let Ok(found) = found else {
            return Ok(None);
        };
        if let Ok(mut loads) = self.loads.lock() {
            let id = found.id.to_string();
            match kind {
                ImportKind::Require => loads.required.insert(id),
                ImportKind::Import => args.importer.is_some() && loads.imported.insert(id),
                _ => false,
            };
        }
        Ok(self.answer(ctx, found))
    }
}
