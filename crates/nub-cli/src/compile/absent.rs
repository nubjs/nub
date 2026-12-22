//! Imports a dependency can live without: what the build does when they are not
//! installed.
//!
//! A package probes for its optional peers in code of its own — a `try` around a
//! `require`, an `import()` with a catch handler, a loader named in
//! `peerDependenciesMeta`. Under Node the probe fails and the package carries on.
//! [`super::bundle`] refuses any import it cannot resolve, which stops the build of
//! a program that runs.
//!
//! The answer here is decided at BUILD time and carried in the output: the edge is
//! pointed at a generated module whose only act is to throw the error Node throws.
//! It is not left as an external, for three reasons.
//!
//! - An external is resolved again on the machine the program runs on. Node climbs
//!   out of the extracted tree into `$HOME/node_modules` and `/node_modules`, and a
//!   `require` also reads `NODE_PATH` and `$HOME/.node_modules`, so an unrelated
//!   install would answer for a package the build never saw.
//! - A static import of an external fails the whole CHUNK when it links. A
//!   generated module fails when it is evaluated, so it takes down its importers and
//!   nothing the bundler happened to place beside them.
//! - Nothing is left to resolve, so the payload stays sealed: no resolve hook, and
//!   no reason to extract.
//!
//! Only an import written in a package under `node_modules` qualifies, and only when
//! it NAMES a package that is absent. A computed name may be an installed package, and
//! a guard around it would then hide that the executable does not carry it. One that is
//! installed and still did not resolve is a different problem, and the project's own
//! files are the author's to fix.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookNoopReturn, HookResolveIdArgs,
    HookResolveIdOutput, HookResolveIdReturn, HookUsage, Plugin, PluginContext,
    PluginContextResolveOptions, SharedLoadPluginContext,
};
use rolldown_common::side_effects::HookSideEffects;
use rolldown_common::{ExportsKind, ImportKind, ModuleInfo, ModuleType, NormalModule};
use rolldown_utils::url::clean_url;

use super::bundle::is_package_specifier;

/// How the import is written, which decides the error Node gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Form {
    Import,
    DynamicImport,
    Require,
}

impl Form {
    fn of(kind: ImportKind) -> Option<Self> {
        match kind {
            ImportKind::Import => Some(Self::Import),
            ImportKind::DynamicImport => Some(Self::DynamicImport),
            ImportKind::Require => Some(Self::Require),
            _ => None,
        }
    }
}

/// Per module, each literal specifier it names and whether EVERY site naming it that
/// way is guarded. One unguarded site makes the pair unguarded, because the bundler
/// resolves the pair once for all of them.
pub type Guards = Arc<Mutex<HashMap<String, BTreeMap<(Form, String), bool>>>>;

/// One import left out of the executable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Absent {
    pub specifier: String,
    pub form: Form,
    /// The importing file from its last `node_modules` on: the part that means
    /// something on another machine, and the only part that is not a build path.
    pub importer: String,
    /// The importing package.
    pub owner: String,
}

impl Absent {
    pub fn new(specifier: &str, form: Form, importer: &str) -> Option<Self> {
        let (owner, _) = owning_package(importer)?;
        Some(Self {
            specifier: specifier.to_string(),
            form,
            importer: portable(importer),
            owner,
        })
    }

    /// What was left out, as the note names it: the package, or the specifier when it
    /// is a file.
    pub fn subject(&self) -> &str {
        package_of(&self.specifier).unwrap_or(&self.specifier)
    }

    /// A JavaScript expression building the error Node gives this import. The first
    /// line is Node's own text, which packages match on as well as the code.
    pub fn error_expression(&self) -> String {
        let subject = self.subject();
        let why = format!(
            "\n\n  {subject} was not installed when this executable was built, so it is not part of it."
        );
        match self.form {
            Form::Require => format!(
                "Object.assign(new Error({}),{{code:\"MODULE_NOT_FOUND\",requireStack:[{}]}})",
                js_string(&format!(
                    "Cannot find module '{}'\nRequire stack:\n- {}{why}",
                    self.specifier, self.importer
                )),
                js_string(&self.importer)
            ),
            Form::Import | Form::DynamicImport => format!(
                "Object.assign(new Error({}),{{code:\"ERR_MODULE_NOT_FOUND\"}})",
                js_string(&format!(
                    "Cannot find {} '{subject}' imported from {}{why}",
                    if package_of(&self.specifier).is_some() {
                        "package"
                    } else {
                        "module"
                    },
                    self.importer
                ))
            ),
        }
    }

    /// The generated module, whose id is `id`.
    ///
    /// A static import and a `require` end in CommonJS, because a missing export of an ES
    /// module is a build error and nothing here says which names the importer asks for. It
    /// is an accessor rather than a `throw` at the top level: the bundler's CommonJS wrapper
    /// keeps the module object it made before the body ran, so a body that throws once
    /// hands an empty object to every later `require`. The static form puts an ES module in
    /// front, since `export *` straight from CommonJS does not evaluate its target.
    fn source(&self, id: &str) -> String {
        let error = self.error_expression();
        let accessor = format!(
            "Object.defineProperty(module, \"exports\", {{ get() {{ throw {error}; }} }});\n"
        );
        match self.form {
            Form::DynamicImport => format!("throw {error};\nexport {{}};\n"),
            Form::Require => accessor,
            Form::Import if id.ends_with(VALUE_SUFFIX) => accessor,
            Form::Import => {
                let value = js_string(&format!("{id}{VALUE_SUFFIX}"));
                format!(
                    "import {value};\nexport * from {value};\nexport {{ default }} from {value};\n"
                )
            }
        }
    }
}

fn js_string(text: &str) -> String {
    serde_json::to_string(text).expect("a string serializes")
}

/// The package a bare specifier names. `None` for a path, a `#import` or a URL.
pub fn package_of(specifier: &str) -> Option<&str> {
    if specifier.is_empty()
        || specifier.starts_with(['.', '/', '\\', '#', '\0'])
        || specifier.contains(':')
    {
        return None;
    }
    let mut slashes = specifier.match_indices('/').map(|(at, _)| at);
    let end = if specifier.starts_with('@') {
        slashes.next()?;
        slashes.next()
    } else {
        slashes.next()
    };
    Some(&specifier[..end.unwrap_or(specifier.len())])
}

/// The name and root directory of the package `module` belongs to, when it sits under a
/// `node_modules`.
pub fn owning_package(module: &str) -> Option<(String, PathBuf)> {
    let path = Path::new(clean_url(module));
    let parts: Vec<Component<'_>> = path.components().collect();
    let at = parts
        .iter()
        .rposition(|part| part.as_os_str() == "node_modules")?;
    let mut name = parts.get(at + 1)?.as_os_str().to_str()?.to_string();
    let mut end = at + 2;
    if name.starts_with('@') {
        name = format!("{name}/{}", parts.get(at + 2)?.as_os_str().to_str()?);
        end += 1;
    }
    // A file directly in `node_modules` belongs to no package.
    (parts.len() > end).then(|| (name, parts[..end].iter().collect()))
}

fn portable(module: &str) -> String {
    let path = clean_url(module).replace('\\', "/");
    match path.rfind("node_modules/") {
        Some(at) => path[at..].to_string(),
        None => path,
    }
}

/// Whether Node could find `package` from `importer`: a directory of that name in any
/// `node_modules` above it.
pub fn installed(importer: &str, package: &str) -> bool {
    Path::new(clean_url(importer))
        .ancestors()
        .skip(1)
        .any(|dir| dir.join("node_modules").join(package).exists())
}

/// Whether `package`'s own manifest says it runs without `wanted`.
fn declares_optional(root: &Path, wanted: &str) -> bool {
    let Some(manifest) = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return false;
    };
    manifest["peerDependenciesMeta"][wanted]["optional"] == true
        || manifest["optionalDependencies"].get(wanted).is_some()
}

/// Whether a dependency's import of an absent package is one it can live without.
///
/// `guarded` is what the source shows; the manifest is asked otherwise.
pub fn tolerates(importer: &str, specifier: &str, guarded: bool) -> bool {
    let Some((_, root)) = owning_package(importer) else {
        return false;
    };
    match package_of(specifier) {
        Some(package) => {
            (guarded || declares_optional(&root, package)) && !installed(importer, package)
        }
        // A missing FILE inside a package is only ever excused by a guard.
        None => guarded,
    }
}

const ID_PREFIX: &str = "\0nub:absent:";
/// Marks the CommonJS half of a static import's module.
const VALUE_SUFFIX: &str = ":value";

/// Whether `id` is one of the CommonJS modules generated here.
pub fn is_generated(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

/// Points a dependency's import of an absent optional package at a generated module that
/// throws.
///
/// Guarded means one of: inside a `try` that has a `catch`, an `import()` with a catch
/// handler, or a package the importing package lists under `optionalDependencies` or
/// marks optional in `peerDependenciesMeta`.
#[derive(Debug)]
pub struct AbsentImports {
    guards: Guards,
    /// Packages an `--alias` names, whose failure is about the alias.
    aliased: Vec<String>,
    records: Mutex<BTreeMap<String, Absent>>,
    /// Each module's static imports, for [`Self::required_at_startup`]. Only ES modules:
    /// a CommonJS module's edges are `require` calls, which may never run.
    static_imports: Mutex<HashMap<String, Vec<String>>>,
}

impl AbsentImports {
    pub fn new(guards: Guards, aliased: Vec<String>) -> Self {
        Self {
            guards,
            aliased,
            records: Mutex::default(),
            static_imports: Mutex::default(),
        }
    }

    /// The records whose generated module is in the output, keyed by module id.
    pub fn survivors(&self, emitted: &BTreeSet<&str>) -> BTreeMap<String, Absent> {
        self.records
            .lock()
            .map(|records| {
                records
                    .iter()
                    .filter(|(id, _)| {
                        emitted.contains(id.as_str())
                            || emitted.contains(format!("{id}{VALUE_SUFFIX}").as_str())
                    })
                    .map(|(id, record)| (id.clone(), record.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Which of `ids` the program cannot start without: reached from `root` through
    /// static imports alone. Node refuses such a program before any of its code runs, so
    /// no guard can be what makes it work.
    pub fn required_at_startup(&self, root: &str, ids: &BTreeMap<String, Absent>) -> Vec<Absent> {
        let Ok(edges) = self.static_imports.lock() else {
            return Vec::new();
        };
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut queue = vec![root];
        while let Some(id) = queue.pop() {
            if seen.insert(id)
                && let Some(next) = edges.get(id)
            {
                queue.extend(next.iter().map(String::as_str));
            }
        }
        ids.iter()
            .filter(|(id, record)| record.form == Form::Import && seen.contains(id.as_str()))
            .map(|(_, record)| record.clone())
            .collect()
    }

    fn candidate(&self, args: &HookResolveIdArgs<'_>) -> Option<Absent> {
        let importer = args.importer?;
        let form = Form::of(args.kind)?;
        owning_package(importer)?;
        if nub_phantom_core::builtins::is_builtin(args.specifier)
            || self
                .aliased
                .iter()
                .any(|from| is_package_specifier(args.specifier, from))
        {
            return None;
        }
        // The bundler already leaves a missing relative `require` in a `try` alone, and
        // that is how a package probes for its own compiled addon.
        if form == Form::Require && package_of(args.specifier).is_none() {
            return None;
        }
        let guarded = self.guards.lock().is_ok_and(|guards| {
            guards.get(importer).is_some_and(|named| {
                named
                    .get(&(form, args.specifier.to_string()))
                    .copied()
                    .unwrap_or(false)
            })
        });
        tolerates(importer, args.specifier, guarded)
            .then(|| Absent::new(args.specifier, form, importer))
            .flatten()
    }
}

impl Plugin for AbsentImports {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:absent-imports")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::ModuleParsed
    }

    fn resolve_id(
        &self,
        ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let candidate = self.candidate(args);
        let importer = args.importer.map(str::to_string);
        let kind = args.kind;
        let own = is_generated(args.specifier).then(|| args.specifier.to_string());
        async move {
            if let Some(id) = own {
                return Ok(Some(HookResolveIdOutput::from_id(id)));
            }
            let Some(record) = candidate else {
                return Ok(None);
            };
            let options = PluginContextResolveOptions {
                import_kind: kind,
                ..Default::default()
            };
            // The build's own answer first: a loader, an alias in a tsconfig or a
            // `browser` field can satisfy a name no `node_modules` holds.
            if let Ok(resolved) = ctx
                .resolve(&record.specifier, importer.as_deref(), Some(options))
                .await?
            {
                return Ok(Some(HookResolveIdOutput::from_resolved_id(resolved)));
            }
            let id = format!(
                "{ID_PREFIX}{:?}:{}:{}",
                record.form, record.specifier, record.importer
            )
            .replace('/', "+");
            if let Ok(mut records) = self.records.lock() {
                records.insert(id.clone(), record);
            }
            Ok(Some(HookResolveIdOutput::from_id(id)))
        }
    }

    fn load(
        &self,
        _ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        let source = args
            .id
            .starts_with(ID_PREFIX)
            .then(|| {
                self.records.lock().ok().and_then(|records| {
                    let key = args.id.strip_suffix(VALUE_SUFFIX).unwrap_or(args.id);
                    records.get(key).map(|record| record.source(args.id))
                })
            })
            .flatten();
        async move {
            Ok(source.map(|code| HookLoadOutput {
                code: code.into(),
                module_type: Some(ModuleType::Js),
                // Evaluating it is the whole point, whether or not anything it exports
                // is used.
                side_effects: Some(HookSideEffects::True),
                ..Default::default()
            }))
        }
    }

    fn module_parsed(
        &self,
        _ctx: &PluginContext,
        module_info: Arc<ModuleInfo>,
        _module: &NormalModule,
    ) -> impl std::future::Future<Output = HookNoopReturn> + Send {
        if module_info.input_format != ExportsKind::CommonJs
            && let Ok(mut edges) = self.static_imports.lock()
        {
            edges.insert(
                module_info.id.as_str().to_string(),
                module_info
                    .imported_ids
                    .iter()
                    .map(|id| id.as_str().to_string())
                    .collect(),
            );
        }
        async move { Ok(()) }
    }
}

/// Say what was left out, and which package asked for it.
pub fn report(left_out: &BTreeSet<Absent>) {
    const MAX: usize = 6;
    if left_out.is_empty() {
        return;
    }
    let mut by_owner: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for record in left_out {
        by_owner
            .entry(&record.owner)
            .or_default()
            .insert(record.subject());
    }
    super::note("note: left out optional imports that are not installed:");
    for (owner, subjects) in by_owner {
        let shown: Vec<&str> = subjects.iter().copied().take(MAX).collect();
        let more = subjects.len() - shown.len();
        super::note(&format!(
            "  {}{} (imported by {owner})",
            shown.join(", "),
            if more == 0 {
                String::new()
            } else {
                format!(" and {more} more")
            }
        ));
    }
}
