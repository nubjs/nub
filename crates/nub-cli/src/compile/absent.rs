//! Imports of a dependency that lead nowhere: what the build does when a package, or
//! the file of it that is named, is not installed.
//!
//! A package probes for its optional peers in code of its own — a `try` around a
//! `require`, an `import()` with a catch handler, a loader named in
//! `peerDependenciesMeta` — or loads one in a function that a program may never call.
//! Under Node only an import that is reached fails. [`super::bundle`] refuses any
//! import it cannot resolve, which stops the build of a program that runs.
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
//! it NAMES what is absent. A computed name may be an installed package, and a guard
//! around it would then hide that the executable does not carry it. The project's own
//! files are the author's to fix, unless the author catches the failure of a path that an
//! installed package doesn't export. An import that the program can't start without is
//! refused too: see [`AbsentImports::starts`].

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

use super::bundle::{answer_with, is_package_specifier};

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

/// What the sites that name one specifier in one way have in common. The bundler
/// resolves the pair once for all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sites {
    /// EVERY one is guarded.
    pub guarded: bool,
    /// One runs whenever its module does, and nothing catches its failure.
    pub first: bool,
}

/// Per module, each literal specifier it names.
pub type Named = Arc<Mutex<HashMap<String, BTreeMap<(Form, String), Sites>>>>;

/// What is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    Package,
    /// A file, in a package that is installed when the specifier names one.
    File,
    /// The package is installed, and its `exports` have no such path.
    Export,
}

/// One import left out of the executable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Absent {
    pub specifier: String,
    pub form: Form,
    /// The importing file from its last `node_modules` on: the part that means
    /// something on another machine, and the only part that is not a build path. The name of
    /// a file of the project's own.
    pub importer: String,
    /// The importing package, or the project's own file.
    pub owner: String,
    pub gap: Gap,
}

impl Absent {
    pub fn new(specifier: &str, form: Form, importer: &str, gap: Gap) -> Option<Self> {
        let (owner, importer) = match owning_package(importer) {
            Some((owner, _)) => (owner, portable(importer)),
            None => {
                let file = Path::new(clean_url(importer)).file_name()?;
                let file = file.to_string_lossy().into_owned();
                (file.clone(), file)
            }
        };
        Some(Self {
            specifier: specifier.to_string(),
            form,
            importer,
            owner,
            gap,
        })
    }

    /// What was left out, as the note names it: the package, or the specifier when it
    /// is a file.
    pub fn subject(&self) -> &str {
        match self.gap {
            Gap::Package => package_of(&self.specifier).unwrap_or(&self.specifier),
            Gap::File | Gap::Export => &self.specifier,
        }
    }

    /// A JavaScript expression building the error Node gives this import. The first
    /// line is Node's own text, which packages match on as well as the code.
    pub fn error_expression(&self) -> String {
        let subject = self.subject();
        let why = format!(
            "\n\n  {subject} was not installed when this executable was built, so it is not part of it."
        );
        if self.gap == Gap::Export
            && let Some(package) = package_of(&self.specifier)
        {
            let path = &self.specifier[package.len()..];
            let from = match self.form {
                Form::Require => String::new(),
                Form::Import | Form::DynamicImport => format!(" imported from {}", self.importer),
            };
            return format!(
                "Object.assign(new Error({}),{{code:\"ERR_PACKAGE_PATH_NOT_EXPORTED\"}})",
                js_string(&format!(
                    "Package subpath '.{path}' is not defined by \"exports\" in node_modules/{package}/package.json{from}"
                ))
            );
        }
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
                    match self.gap {
                        Gap::Package => "package",
                        Gap::File | Gap::Export => "module",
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
    /// is an accessor rather than a `throw`, since the `module` in it is what tells the
    /// bundler that this is CommonJS. The static form puts an ES module in front, since
    /// `export *` straight from CommonJS does not evaluate its target.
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
    super::closure::is_bare(specifier).then(|| super::closure::package_of(specifier))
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
    if super::closure::name_segments(&name) == 2 {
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
    let Ok(manifest) = nub_core::package_json::load::<serde_json::Value>(root.join("package.json"))
    else {
        return false;
    };
    manifest["peerDependenciesMeta"][wanted]["optional"] == true
        || manifest["optionalDependencies"].get(wanted).is_some()
}

/// Whether a dependency says that it can live without an absent package.
///
/// `guarded` is what the source shows; the manifest is asked otherwise.
pub fn optional(importer: &str, specifier: &str, guarded: bool) -> bool {
    owning_package(importer).is_some_and(|(_, root)| {
        package_of(specifier).is_some_and(|package| {
            (guarded || declares_optional(&root, package)) && !installed(importer, package)
        })
    })
}

/// What is missing for a dependency's import of `specifier`, which names a package.
///
/// `None` also where only the resolver can tell: a package that has no usable `main`, or a
/// path that is there and still doesn't resolve. That is a fault of the build.
pub fn gap(importer: &str, specifier: &str) -> Option<Gap> {
    owning_package(importer)?;
    missing(importer, specifier)
}

fn missing(importer: &str, specifier: &str) -> Option<Gap> {
    if nub_phantom_core::builtins::is_builtin(specifier) {
        return None;
    }
    let package = package_of(specifier)?;
    let mut places = Path::new(clean_url(importer)).ancestors().skip(1);
    let Some(root) = places.find_map(|dir| {
        let root = dir.join("node_modules").join(package);
        root.exists().then_some(root)
    }) else {
        return Some(Gap::Package);
    };
    let path = specifier[package.len()..].strip_prefix('/')?;
    let manifest = nub_core::package_json::load::<serde_json::Value>(root.join("package.json"));
    let exports = manifest.ok().map(|mut manifest| manifest["exports"].take());
    if let Some(exports) = exports.filter(|exports| !exports.is_null()) {
        return (!may_export(&exports, path)).then_some(Gap::Export);
    }
    let there = |ending: &str| root.join(format!("{path}{ending}")).exists();
    let endings = [
        "", ".js", ".json", ".node", ".mjs", ".cjs", ".ts", ".mts", ".cts",
    ];
    (!endings.into_iter().any(there)).then_some(Gap::File)
}

/// Whether a key of `exports` covers `path`. Where that leads is left open.
fn may_export(exports: &serde_json::Value, path: &str) -> bool {
    let Some(keys) = exports.as_object() else {
        return false;
    };
    keys.keys()
        .filter_map(|key| key.strip_prefix("./"))
        .any(|key| match key.split_once('*') {
            Some((start, end)) => path.starts_with(start) && path.ends_with(end),
            None => key == path || (key.ends_with('/') && path.starts_with(key)),
        })
}

const ID_PREFIX: &str = "\0nub:absent:";
/// Marks the CommonJS half of a static import's module.
const VALUE_SUFFIX: &str = ":value";

/// Whether `id` is one of the CommonJS modules generated here.
pub fn is_generated(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

/// Points a dependency's import of what is not installed at a generated module that throws.
///
/// A missing FILE, named by a relative path, is only ever excused by a guard: a `try` that
/// has a `catch`, or an `import()` with a catch handler.
#[derive(Debug)]
pub struct AbsentImports {
    named: Named,
    /// Packages an `--alias` names, whose failure is about the alias.
    aliased: Vec<String>,
    records: Mutex<BTreeMap<String, Absent>>,
    edges: Mutex<HashMap<String, Edges>>,
}

/// What one module leads to, by module id.
#[derive(Debug)]
struct Edges {
    esm: bool,
    /// By `import` and `require`, which the bundler doesn't tell apart.
    imported: Vec<String>,
    dynamic: Vec<String>,
}

impl AbsentImports {
    pub fn new(named: Named, aliased: Vec<String>) -> Self {
        Self {
            named,
            aliased,
            records: Mutex::default(),
            edges: Mutex::default(),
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

    /// The modules that run whenever the program does, `root` first: reached from it through
    /// static imports, and through each `require` and `import()` that is in no function,
    /// condition or `try`. Node fails when one of these is missing, so no guard elsewhere
    /// can be what makes the program work.
    pub fn starts(&self, root: &str) -> BTreeSet<String> {
        let (Ok(edges), Ok(named), Ok(records)) =
            (self.edges.lock(), self.named.lock(), self.records.lock())
        else {
            return BTreeSet::new();
        };
        let leads = |from: &str, (form, specifier): &(Form, String), to: &str| {
            let record = records.get(to);
            record.map_or_else(
                || may_lead(from, specifier, to),
                |record| record.form == *form && record.specifier == *specifier,
            )
        };
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut queue = vec![root];
        while let Some(id) = queue.pop() {
            if !seen.insert(id.to_string()) {
                continue;
            }
            let Some(edges) = edges.get(id) else {
                continue;
            };
            let sites = named.get(id);
            let by = |form: Form, first: bool, to: &str| {
                sites.into_iter().flatten().any(|(name, site)| {
                    name.0 == form && site.first == first && leads(id, name, to)
                })
            };
            queue.extend(edges.imported.iter().map(String::as_str).filter(|to| {
                by(Form::Import, true, to)
                    || (!by(Form::Require, false, to) && (edges.esm || by(Form::Require, true, to)))
            }));
            let dynamic = edges.dynamic.iter().map(String::as_str);
            queue.extend(dynamic.filter(|to| {
                by(Form::DynamicImport, true, to) && !by(Form::DynamicImport, false, to)
            }));
        }
        seen
    }

    fn candidate(&self, args: &HookResolveIdArgs<'_>) -> Option<Absent> {
        let importer = args.importer?;
        let form = Form::of(args.kind)?;
        if nub_phantom_core::builtins::is_builtin(args.specifier)
            || self
                .aliased
                .iter()
                .any(|from| is_package_specifier(args.specifier, from))
        {
            return None;
        }
        let guarded = || {
            let named = self.named.lock().ok()?;
            let site = (form, args.specifier.to_string());
            Some(named.get(importer)?.get(&site)?.guarded)
        };
        let own = owning_package(importer).is_none();
        let gap = match package_of(args.specifier) {
            // The bundler leaves a `require` in a `try` of a package that isn't there to the
            // program, and refuses one of a path that an installed package doesn't export.
            Some(_) if own => {
                guarded().filter(|guarded| *guarded)?;
                missing(importer, args.specifier).filter(|gap| *gap == Gap::Export)?
            }
            Some(_) => gap(importer, args.specifier)?,
            // The bundler already leaves a missing relative `require` in a `try` alone, and
            // that is how a package probes for its own compiled addon.
            None if own || form == Form::Require => return None,
            None => guarded()?.then_some(Gap::File)?,
        };
        Absent::new(args.specifier, form, importer, gap)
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
                return Ok(Some(answer_with(ctx, resolved)));
            }
            // The form comes last: the bundler takes an id that ends in `.cjs` for CommonJS.
            let id = format!(
                "{ID_PREFIX}{}:{}:{:?}",
                record.specifier, record.importer, record.form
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
        if let Ok(mut edges) = self.edges.lock() {
            let ids = |ids: &mut dyn Iterator<Item = &rolldown_common::ModuleId>| {
                ids.map(|id| id.as_str().to_string()).collect()
            };
            let found = Edges {
                esm: module_info.input_format != ExportsKind::CommonJs,
                imported: ids(&mut module_info.imported_ids.iter()),
                dynamic: ids(&mut module_info.dynamically_imported_ids.iter()),
            };
            edges.insert(module_info.id.as_str().to_string(), found);
        }
        async move { Ok(()) }
    }
}

/// Whether `specifier`, in the module `from`, can be what led to the module `to`. The bundler
/// says which modules one leads to, and not by which name.
fn may_lead(from: &str, specifier: &str, to: &str) -> bool {
    if let Some(package) = package_of(specifier) {
        return owning_package(to).is_some_and(|(name, _)| name == package);
    }
    let Some(dir) = Path::new(clean_url(from)).parent() else {
        return false;
    };
    let at = super::assets::normalize(&dir.join(specifier));
    let to = Path::new(clean_url(to)).with_extension("");
    to == at || to == at.with_extension("") || to == at.join("index")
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
    let mut lines = vec!["note: left out optional imports that are not installed:".to_string()];
    for (owner, subjects) in by_owner {
        let shown: Vec<&str> = subjects.iter().copied().take(MAX).collect();
        let more = subjects.len() - shown.len();
        lines.push(format!(
            "  {}{} (imported by {owner})",
            shown.join(", "),
            if more == 0 {
                String::new()
            } else {
                format!(" and {more} more")
            }
        ));
    }
    super::note(&lines.join("\n"));
}
