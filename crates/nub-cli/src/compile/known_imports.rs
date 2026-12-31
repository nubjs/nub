//! Imports that are not written as a plain `import` or `require` of a fixed name, and
//! whose files the build can still tell.
//!
//! Three forms, all of which Node runs and the bundler leaves alone:
//!
//! - `import(`./locales/${lang}.js`)`, and `require` of the same. The folder and the
//!   extension are fixed, so every file the value can name is on disk now. The call
//!   becomes a lookup in a table with one literal import per file. A `require` can leave
//!   the extension out, as in `require("./locales/" + lang)`. The folder can be one of
//!   an installed package, as in `require("dayjs/locale/" + lang)`.
//! - `createRequire(import.meta.url)("./data.json")`, directly or through a variable, and
//!   the same through another name for a CommonJS module's own `require`. The name is
//!   fixed; only the function calling it is a value. The call becomes a plain `require`,
//!   which the bundler follows.
//! - `const load = (name) => import(name)`, when every use of `load` is a call with a
//!   fixed name. It is written to keep a bundler for browsers away from the import. Each
//!   call becomes the `import()` it stands for: see [`Wrapper`].
//!
//! Rolldown has a transform for the first as a Vite plugin, in a crate it does not
//! publish. The matching here follows esbuild's: see [`Pattern`].
//!
//! THIS NEVER FAILS A BUILD THAT WORKED WITHOUT IT. A computed `require`, and a
//! `createRequire` under a name other than `require`, already build and are resolved
//! where the program runs. Following them brings files into the bundle that may not
//! parse or may import something that is not installed. When a build that followed one
//! fails, [`super::bundle`] runs again with a narrower [`Scope`], which leaves those as
//! written and keeps to the forms that are refused otherwise. An installed package left
//! that way ships as files: see [`super::own_files`]. The program's own source has nothing
//! like that behind it, so it is the last to be left, and the build says so: see
//! [`KnownImports::report`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingPattern,
    CallExpression, Declaration, ExportDefaultDeclaration, ExportDefaultDeclarationKind,
    ExportNamedDeclaration, Expression, FormalParameters, Function, FunctionBody,
    IdentifierReference, ImportDeclarationSpecifier, ObjectProperty, ObjectPropertyKind, Program,
    Statement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ScopeFlags, Scoping, SymbolId};
use oxc_span::GetSpan;
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContextResolveOptions, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;
use string_wizard::{Hires, MagicString, SourceMapOptions};

use super::absent::{owning_package, package_of};
use super::assets::{Flags, normalize};
use super::bundle::{
    argument_is_one_static_string, dynamic_import_allowed, is_package_specifier,
    node_classifies_as_commonjs, slash_path, static_specifier,
};
use super::own_path::{Around, Names as Paths};
use super::own_programs::run_as_files;
use super::parsed::Parsed;

/// Which calls to follow. See the module comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    #[default]
    All,
    /// In an installed package, only what the build refuses when it is left as written.
    OwnSource,
    /// Only that, everywhere.
    Refused,
}

/// A `require` in the program's own source whose files are known and not in the bundle.
#[derive(Debug)]
pub struct Left {
    line: usize,
    /// The folder it names a file in.
    folder: PathBuf,
    files: Vec<PathBuf>,
    /// The package whose folder that is, when the name starts with one.
    package: Option<String>,
}

/// What a `require` binding made by `createRequire` is renamed to, so that the plain
/// `require` written beside it is the bundler's.
///
/// The scan for unresolved imports knows this name too, and refuses a call through it
/// that leads nowhere.
pub(super) const OWN_REQUIRE: &str = "__nubOwnRequire";

#[derive(Debug, Default)]
pub struct KnownImports {
    pub scope: Scope,
    /// `--allow-dynamic-import`, which keeps the sites it names as written.
    pub allow_dynamic: Vec<String>,
    pub working_dir: PathBuf,
    /// `--external`: looked up where the program runs, so never followed.
    pub external: Vec<String>,
    pub flags: Arc<Flags>,
    /// What an importer's path is given relative to in an error message.
    pub root: PathBuf,
    /// Nub's own runtime, whose `createRequire` calls name files the payload carries.
    pub runtime_dir: Option<PathBuf>,
    /// Why the last [`Scope`] did not build.
    pub why: Option<String>,
    /// Whether a call was followed that would also have built as written: in an installed
    /// package, and in the program's own source.
    pub followed_in_packages: AtomicBool,
    pub followed_in_own_source: AtomicBool,
    /// Per module of the program's own source.
    pub left: Mutex<BTreeMap<String, Vec<Left>>>,
}

impl KnownImports {
    /// Say which files the program will look for and not find. `shipped` is every module
    /// in the output, and `included` the files `--include` puts beside it.
    pub fn report(&self, shipped: &BTreeSet<&str>, included: &BTreeSet<PathBuf>) {
        let Ok(left) = self.left.lock() else {
            return;
        };
        let relative = |path: &Path| {
            let path = pathdiff::diff_paths(path, &self.working_dir);
            path.map(|path| slash_path(&path)).unwrap_or_default()
        };
        for (module, sites) in left.iter().filter(|(id, _)| shipped.contains(id.as_str())) {
            for site in sites {
                if site.files.iter().all(|file| included.contains(file)) {
                    continue;
                }
                let folder = relative(&site.folder);
                let mut body: Vec<&str> = self.why.iter().flat_map(|why| why.lines()).collect();
                let what_now = match &site.package {
                    Some(package) => format!("the package with --unbundled {package}"),
                    None => format!("the folder with --include {folder}"),
                };
                let what_now = format!(
                    "The program looks for them on disk when it runs. Fix that file, or ship \
                     {what_now}."
                );
                body.push(&what_now);
                super::warn(
                    &format!(
                        "{}:{} loads files from {folder}, and they can't be bundled",
                        relative(Path::new(clean_url(module))),
                        site.line
                    ),
                    &body,
                );
            }
        }
    }
}

/// The part of a failed build's message that names the file.
pub fn reason(error: &anyhow::Error) -> String {
    let message = error.to_string();
    let lines = message
        .lines()
        .skip(1)
        .take_while(|line| !line.trim().is_empty());
    lines.take(2).map(str::trim).collect::<Vec<_>>().join("\n")
}

impl Plugin for KnownImports {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:known-imports")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let id = clean_url(args.id);
        if id.starts_with('\0')
            || !matches!(
                args.module_type,
                ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
            )
            || !may_apply(args.code)
            || self
                .runtime_dir
                .as_deref()
                .is_some_and(|dir| Path::new(id).starts_with(dir))
        {
            return Ok(None);
        }
        let mut found = self.find(id, args.code);
        self.keep_what_resolves(&ctx, args.id, &mut found).await;
        // From the entry's folder, `require` finds the files that ship beside the bundle.
        if Path::new(id).parent() == Some(&self.root) {
            found.templates.retain(|template| {
                let files = template.reached.files.values();
                template.require.is_none() || !run_as_files(files, &self.flags)
            });
        }
        if found.templates.is_empty() && found.fixed.is_empty() && found.wrappers.is_empty() {
            return Ok(None);
        }
        let mut answers = BTreeMap::new();
        for call in &found.fixed {
            if answers.contains_key(&call.specifier)
                || self
                    .external
                    .iter()
                    .any(|package| is_package_specifier(&call.specifier, package))
            {
                continue;
            }
            let options = PluginContextResolveOptions {
                import_kind: ImportKind::Require,
                ..Default::default()
            };
            if let Ok(Ok(resolved)) = ctx
                .resolve(&call.specifier, Some(args.id), Some(options))
                .await
            {
                let answer = if resolved.external.is_external() {
                    Answer::Shipped
                } else {
                    Answer::Bundled
                };
                answers.insert(call.specifier.clone(), answer);
            }
        }
        let own_source = owning_package(args.id).is_none();
        let scope = match self.scope {
            Scope::OwnSource if own_source => Scope::All,
            Scope::OwnSource => Scope::Refused,
            scope => scope,
        };
        let (mut edits, optional) = found.edits(args.code, &answers, scope);
        if scope == Scope::Refused && own_source {
            edits.extend(self.leave(args.id, args.code, &found));
        }
        for wrapper in &found.wrappers {
            if self.reaches_all(&ctx, args.id, wrapper).await {
                edits.extend(wrapper.edits());
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }
        if optional {
            let followed = if own_source {
                &self.followed_in_own_source
            } else {
                &self.followed_in_packages
            };
            followed.store(true, Ordering::Relaxed);
        }
        let magic = apply(args.code, edits)?;
        let map = magic.source_map(SourceMapOptions {
            hires: Hires::Boundary,
            include_content: true,
            source: args.id.to_string().into(),
        });
        Ok(Some(HookTransformOutput {
            code: Some(magic.to_string()),
            map: HookTransformOutputMap::from(map),
            ..Default::default()
        }))
    }
}

/// Where a fixed name leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Bundled,
    /// Into a package that ships beside the bundle, where the program's own
    /// `createRequire` finds it.
    Shipped,
}

/// The cheap reject: most modules hold none of the forms, and this pass parses.
fn may_apply(code: &str) -> bool {
    code.contains("createRequire")
        || computes_a_name(code, &["import(", "require("])
        || hands_on_require(code)
}

/// Whether one of `calls` is given anything but a plain string.
pub(super) fn computes_a_name(code: &str, calls: &[&str]) -> bool {
    calls.iter().any(|call| {
        code.match_indices(call)
            .any(|(at, _)| !argument_is_one_static_string(&code[at + call.len()..]))
    })
}

/// `load = require`, after which a call through `load` is a `require` too, or a function
/// that returns it.
pub(super) fn hands_on_require(code: &str) -> bool {
    code.match_indices("require").any(|(at, name)| {
        let before = code[..at].trim_end();
        ["=", "=>", "return"].iter().any(|it| before.ends_with(it))
            && !code[at + name.len()..]
                .trim_start()
                .starts_with(|next: char| next == '(' || next == '.' || next.is_alphanumeric())
    })
}

/// A call by a fixed name: where the function's name is written, and what it asks for.
type Asked = ((u32, u32), String);

/// A function that does nothing but `import()` its one parameter, and is only ever called
/// with a fixed name.
///
/// Every use has to be such a call. One that hands the function on, or passes it a value,
/// can ask for anything.
#[derive(Debug)]
struct Wrapper {
    /// The `import()` in it, which nothing reaches once the calls are rewritten.
    import: (u32, u32),
    calls: Vec<Asked>,
}

impl Wrapper {
    fn edits(&self) -> Vec<Edit> {
        let mut edits = vec![(self.import, "void 0".to_string())];
        edits.extend(
            self.calls
                .iter()
                .map(|(callee, _)| (*callee, "import".to_string())),
        );
        edits
    }
}

/// The functions shaped like a [`Wrapper`], by symbol, and the calls to each.
struct Wrappers<'s> {
    scoping: &'s Scoping,
    imports: BTreeMap<SymbolId, (u32, u32)>,
    exported: BTreeSet<SymbolId>,
    calls: BTreeMap<SymbolId, Vec<Asked>>,
}

impl<'s> Wrappers<'s> {
    fn find(program: &Program<'_>, scoping: &'s Scoping) -> Vec<Wrapper> {
        let mut found = Self {
            scoping,
            imports: BTreeMap::new(),
            exported: BTreeSet::new(),
            calls: BTreeMap::new(),
        };
        found.visit_program(program);
        let Self {
            imports,
            exported,
            mut calls,
            ..
        } = found;
        imports
            .into_iter()
            .filter(|(symbol, _)| {
                !exported.contains(symbol)
                    && !scoping.symbol_is_mutated(*symbol)
                    && scoping.symbol_redeclarations(*symbol).is_empty()
            })
            .filter_map(|(symbol, import)| {
                let calls = calls.remove(&symbol)?;
                (calls.len() == scoping.get_resolved_reference_ids(symbol).len())
                    .then_some(Wrapper { import, calls })
            })
            .collect()
    }

    /// The `import(name)` that is all of a function whose one parameter is `name`.
    fn import_of(
        &self,
        params: &FormalParameters<'_>,
        result: Option<&Expression<'_>>,
    ) -> Option<(u32, u32)> {
        let ([param], None) = (params.items.as_slice(), &params.rest) else {
            return None;
        };
        let (BindingPattern::BindingIdentifier(name), None) = (&param.pattern, &param.initializer)
        else {
            return None;
        };
        let Expression::ImportExpression(import) = result?.get_inner_expression() else {
            return None;
        };
        let Expression::Identifier(source) = import.source.get_inner_expression() else {
            return None;
        };
        let asked = self.scoping.get_reference(source.reference_id.get()?);
        (import.options.is_none()
            && import.phase.is_none()
            && asked.symbol_id().is_some()
            && asked.symbol_id() == name.symbol_id.get())
        .then_some((import.span.start, import.span.end))
    }

    fn function(&self, function: &Function<'_>) -> Option<(u32, u32)> {
        if function.generator {
            return None;
        }
        self.import_of(&function.params, only_return(function.body.as_deref()?))
    }

    fn value(&self, value: &Expression<'_>) -> Option<(u32, u32)> {
        match value.get_inner_expression() {
            Expression::FunctionExpression(function) => self.function(function),
            Expression::ArrowFunctionExpression(arrow) => {
                let result = arrow.get_expression().or_else(|| only_return(&arrow.body));
                self.import_of(&arrow.params, result)
            }
            _ => None,
        }
    }
}

/// What a body returns, when that is all it does.
pub(super) fn only_return<'b, 'a>(body: &'b FunctionBody<'a>) -> Option<&'b Expression<'a>> {
    match body.statements.as_slice() {
        [Statement::ReturnStatement(it)] => it.argument.as_ref(),
        _ => None,
    }
}

impl<'a> Visit<'a> for Wrappers<'_> {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &it.id
            && let Some(symbol) = id.symbol_id.get()
            && let Some(import) = it.init.as_ref().and_then(|init| self.value(init))
        {
            self.imports.insert(symbol, import);
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if it.is_declaration()
            && let Some(symbol) = it.id.as_ref().and_then(|id| id.symbol_id.get())
            && let Some(import) = self.function(it)
        {
            self.imports.insert(symbol, import);
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        match &it.declaration {
            Some(Declaration::VariableDeclaration(declaration)) => {
                for declarator in &declaration.declarations {
                    if let BindingPattern::BindingIdentifier(id) = &declarator.id {
                        self.exported.extend(id.symbol_id.get());
                    }
                }
            }
            Some(Declaration::FunctionDeclaration(function)) => {
                self.exported
                    .extend(function.id.as_ref().and_then(|id| id.symbol_id.get()));
            }
            _ => {}
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        if let ExportDefaultDeclarationKind::FunctionDeclaration(function) = &it.declaration {
            self.exported
                .extend(function.id.as_ref().and_then(|id| id.symbol_id.get()));
        }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && call.type_arguments.is_none()
            && let Expression::Identifier(callee) = &call.callee
            && let [argument] = call.arguments.as_slice()
            && let Some(specifier) = argument.as_expression().and_then(static_specifier)
            && let Some(symbol) = callee
                .reference_id
                .get()
                .and_then(|id| self.scoping.get_reference(id).symbol_id())
        {
            self.calls
                .entry(symbol)
                .or_default()
                .push(((callee.span.start, callee.span.end), specifier));
        }
        walk::walk_call_expression(self, call);
    }
}

/// A specifier with at least one value in it, such as `./locales/${lang}.js`.
///
/// What it must have, and why:
///
/// - It starts with `./` or `../`, or with the whole name of a package.
/// - It names a folder, or the start of a file name, before the first value. `./${x}.js`
///   would take in every script beside the module, the module included, and `pkg/${x}.js`
///   all of a package.
/// - It ends in a fixed file extension, which an `import()` needs anyway. `.node` does not
///   count: a folder of addons is one per platform, and only one of them can ship. A
///   `require` tries the extensions itself, so without one it matches the files it would
///   try: scripts and `.json`, and folders whose `package.json` names one.
///
/// A value that follows a `/` may hold a `/` of its own, so files in subfolders match.
/// Leaving them out would build a program that fails on a file that was there. Any other
/// value stays within one name. `node_modules`, names starting with a dot, linked
/// directories and `.d.ts` files never match.
///
/// `path.normalize` and `path.join` around the name of a `require` are read through, as in
/// `require(path.normalize(`../fonts/${font}.json`))`. The call stays, and what it returns is
/// looked up, so another function of that name costs files and changes nothing.
///
/// Where a package has `exports`, those say which names there are, and no extension is
/// added to one: see [`Pattern::exported`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    /// The fixed text around the values: always one more entry than there are values.
    text: Vec<String>,
    /// The name ends in no extension.
    bare: bool,
    /// The call is a `require`, which adds one to such a name.
    required: bool,
    /// The package it starts with.
    package: Option<String>,
}

/// Names, each with the file or folder it stands for.
type Files = BTreeMap<String, PathBuf>;

/// What a call can load.
#[derive(Debug)]
struct Reached {
    /// The part of the name before its last `/` that is fixed, on disk.
    folder: PathBuf,
    files: Files,
    /// What a name can leave out. See [`Pattern::bare`].
    endings: &'static [&'static str],
    /// The names are what a package's `exports` has under any condition, so each has to be
    /// resolved before it counts.
    candidates: bool,
}

impl Pattern {
    fn of(expr: &Expression<'_>, required: bool) -> Option<Self> {
        let mut text = vec![String::new()];
        match expr.get_inner_expression() {
            Expression::CallExpression(call) if required && is_path_call(&call.callee) => {
                for (i, part) in call.arguments.iter().enumerate() {
                    if i > 0 && !text.last()?.ends_with('/') {
                        text.last_mut()?.push('/');
                    }
                    flatten(part.as_expression()?, &mut text, 32)?;
                }
                // Without its `./`, the name is one of a package.
                if let Some(rest) = text[0].strip_prefix("./") {
                    text[0] = rest.to_string();
                }
            }
            _ => flatten(expr, &mut text, 32)?,
        }
        let (first, last) = (text.first()?, text.last()?);
        let package = package_of(first)
            .filter(|package| package.len() < first.len())
            .map(str::to_string);
        if text.len() < 2
            || !(first.starts_with("./") || first.starts_with("../") || package.is_some())
            // Characters an `import()` reads as part of a URL rather than of a name.
            || text.iter().any(|t| t.contains(['?', '#', '%', '\\']))
        {
            return None;
        }
        let within = package.as_ref().map_or(0, String::len);
        let (folder, name) = first[within..].rsplit_once('/')?;
        if name.is_empty()
            && folder
                .split('/')
                .all(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        let extension = last.rsplit('/').next()?.rsplit_once('.');
        let bare = extension.is_none();
        match extension {
            Some((_, extension)) => {
                !extension.is_empty()
                    && extension != "node"
                    && extension.bytes().all(|b| b.is_ascii_alphanumeric())
            }
            None => (required || package.is_some()) && !last.ends_with('/'),
        }
        .then_some(Self {
            text,
            bare,
            required,
            package,
        })
    }

    fn folder(&self) -> &str {
        self.text[0]
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder)
    }

    fn extension(&self) -> &str {
        self.text
            .last()
            .and_then(|last| last.rsplit_once('.'))
            .map_or("", |(_, extension)| extension)
    }

    /// Whether this can evaluate to a name that loads `file`.
    fn reaches(&self, file: &str) -> bool {
        if !self.bare {
            return self.matches(file);
        }
        let Some((stem, extension)) = file.rsplit_once('.') else {
            return false;
        };
        if !SCRIPTS_AND_JSON.contains(&extension) {
            return false;
        }
        self.matches(file)
            || self.matches(stem)
            || stem
                .strip_suffix("/index")
                .is_some_and(|dir| self.matches(dir))
    }

    fn matches(&self, name: &str) -> bool {
        fn rest(text: &[String], after: &str, name: &str) -> bool {
            let deep = after.ends_with('/');
            let (fixed, more) = (&text[0], &text[1..]);
            if more.is_empty() {
                return name
                    .strip_suffix(fixed.as_str())
                    .is_some_and(|value| deep || !value.contains('/'));
            }
            name.match_indices(fixed.as_str()).any(|(at, _)| {
                (deep || !name[..at].contains('/')) && rest(more, fixed, &name[at + fixed.len()..])
            })
        }
        name.strip_prefix(self.text[0].as_str())
            .is_some_and(|name| rest(&self.text[1..], &self.text[0], name))
    }

    fn reaches_subfolders(&self) -> bool {
        self.text[0].ends_with('/') || self.text[1..].iter().any(|text| text.contains('/'))
    }

    /// Every name this can evaluate to that leads to a file when `importer` asks.
    fn reached(&self, importer: &Path) -> Option<Reached> {
        let mut base = importer.parent()?.to_path_buf();
        if let Some(package) = &self.package {
            base = base
                .ancestors()
                .map(|dir| dir.join("node_modules"))
                .find(|modules| modules.join(package).is_dir())?;
            let root = base.join(package);
            let manifest =
                nub_core::package_json::load::<serde_json::Value>(root.join("package.json"));
            if let Ok(manifest) = manifest
                && !manifest["exports"].is_null()
            {
                return Some(Reached {
                    folder: base.join(self.folder()),
                    files: self.exported(package, &root, &manifest["exports"]),
                    endings: &[],
                    candidates: true,
                });
            }
        }
        let folder = base.join(self.folder());
        let mut files = Files::new();
        if self.required || !self.bare {
            self.walk(&folder, self.folder(), &mut files);
        }
        (!files.is_empty()).then_some(Reached {
            folder,
            files,
            endings: if self.bare { ENDINGS } else { &[] },
            candidates: false,
        })
    }

    /// The names that `exports` has for the files of a package, by the keys and, for one
    /// with a `*`, by the files on disk that its targets stand for.
    fn exported(&self, package: &str, root: &Path, exports: &serde_json::Value) -> Files {
        fn targets<'v>(value: &'v serde_json::Value, found: &mut Vec<&'v str>) {
            match value {
                serde_json::Value::String(target) => found.push(target),
                serde_json::Value::Array(any) => any.iter().for_each(|it| targets(it, found)),
                serde_json::Value::Object(any) => any.values().for_each(|it| targets(it, found)),
                _ => {}
            }
        }
        let mut names = Files::new();
        for (key, value) in exports.as_object().into_iter().flatten() {
            let Some(key) = key.strip_prefix('.').map(|key| format!("{package}{key}")) else {
                continue;
            };
            let mut found = Vec::new();
            targets(value, &mut found);
            for target in found {
                let Some((before, _)) = key.split_once('*') else {
                    names.insert(key.clone(), root.join(target));
                    continue;
                };
                // What is known of the value that `*` stands for.
                let value = match self.text[0].strip_prefix(before) {
                    Some(value) => value,
                    None if before.starts_with(&self.text[0]) => "",
                    None => continue,
                };
                let Some((start, end)) = target.split_once('*') else {
                    continue;
                };
                let known = format!("{start}{value}");
                let Some((folder, _)) = known.rsplit_once('/') else {
                    continue;
                };
                for (file, path) in files_under(&root.join(folder), folder) {
                    let value = file.strip_prefix(start).and_then(|it| it.strip_suffix(end));
                    names.extend(value.map(|value| (key.replace('*', value), path)));
                }
            }
        }
        names.retain(|name, file| {
            let file = file.to_string_lossy();
            let loads = !self.bare
                || file
                    .rsplit_once('.')
                    .is_some_and(|(_, extension)| SCRIPTS_AND_JSON.contains(&extension));
            loads && !is_declaration(&file) && self.matches(name)
        });
        names
    }

    fn walk(&self, dir: &Path, at: &str, found: &mut Files) {
        for (name, entry) in entries(dir) {
            let at = format!("{at}/{name}");
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if self.bare && self.matches(&at) && main_leads_to_code(&entry.path()) {
                    found.insert(at.clone(), entry.path());
                }
                if self.reaches_subfolders() {
                    self.walk(&entry.path(), &at, found);
                }
            } else if entry.path().is_file() {
                let names = written_as(&at).into_iter().filter(|at| self.reaches(at));
                found.extend(names.map(|name| (name, entry.path())));
            }
        }
    }
}

/// What can hold a file that a name leads to.
fn entries(dir: &Path) -> impl Iterator<Item = (String, std::fs::DirEntry)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        (!name.starts_with('.') && name != "node_modules").then_some((name, entry))
    })
}

/// Every file in `dir` and its folders, by a path that starts with `at` for `dir`.
fn files_under(dir: &Path, at: &str) -> Files {
    let mut files = Files::new();
    let mut folders = vec![(dir.to_path_buf(), at.to_string())];
    while let Some((dir, at)) = folders.pop() {
        for (name, entry) in entries(&dir) {
            let at = format!("{at}/{name}");
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                folders.push((entry.path(), at));
            } else if entry.path().is_file() {
                files.insert(at, entry.path());
            }
        }
    }
    files
}

/// Whether `require` of this folder loads what `main` says in its `package.json`. The
/// `index.js` it falls back to is among [`ENDINGS`].
fn main_leads_to_code(folder: &Path) -> bool {
    let main = nub_core::package_json::load::<serde_json::Value>(folder.join("package.json"))
        .ok()
        .and_then(|manifest| manifest["main"].as_str().map(|main| folder.join(main)));
    main.is_some_and(|main| {
        std::iter::once("")
            .chain(ENDINGS.iter().copied())
            .map(|ending| PathBuf::from(format!("{}{ending}", main.display())))
            .any(|file| {
                file.is_file()
                    && file.extension().is_some_and(|extension| {
                        SCRIPTS_AND_JSON.contains(&extension.to_str().unwrap_or_default())
                    })
            })
    })
}

/// The names a file answers to. A TypeScript source is imported by the name of the
/// JavaScript it stands for, which is how the resolver reads it as well.
fn written_as(file: &str) -> Vec<String> {
    const SOURCES: [(&str, &[&str]); 4] = [
        (".tsx", &[".js", ".jsx"]),
        (".ts", &[".js", ".jsx"]),
        (".mts", &[".mjs"]),
        (".cts", &[".cjs"]),
    ];
    let mut names = vec![file.to_string()];
    for (source, outputs) in SOURCES {
        if let Some(stem) = file.strip_suffix(source) {
            if is_declaration(file) {
                return Vec::new();
            }
            names.extend(outputs.iter().map(|output| format!("{stem}{output}")));
            break;
        }
    }
    names
}

/// Whether a file holds only types.
fn is_declaration(file: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|ending| file.ends_with(ending))
}

/// Split a template or a `+` chain into its fixed text, one value between each two.
fn flatten(expr: &Expression<'_>, text: &mut Vec<String>, depth: u32) -> Option<()> {
    let depth = depth.checked_sub(1)?;
    match expr.get_inner_expression() {
        Expression::StringLiteral(literal) => text.last_mut()?.push_str(&literal.value),
        Expression::TemplateLiteral(template) => {
            for (i, quasi) in template.quasis.iter().enumerate() {
                text.last_mut()?.push_str(quasi.value.cooked.as_ref()?);
                if let Some(value) = template.expressions.get(i) {
                    flatten(value, text, depth)?;
                }
            }
        }
        // String concatenation from the first text on; a `+` before any is arithmetic
        // for all this can tell, and so one value.
        Expression::BinaryExpression(sum)
            if sum.operator.as_str() == "+" && starts_with_text(&sum.left, depth) =>
        {
            flatten(&sum.left, text, depth)?;
            flatten(&sum.right, text, depth)?;
        }
        _ => {
            // Two values in a row are one.
            if text.len() == 1 || text.last().is_some_and(|last| !last.is_empty()) {
                text.push(String::new());
            }
        }
    }
    Some(())
}

fn is_path_call(callee: &Expression<'_>) -> bool {
    matches!(super::own_path::called(callee), Some("normalize" | "join"))
}

fn starts_with_text(expr: &Expression<'_>, depth: u32) -> bool {
    match expr.get_inner_expression() {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
        Expression::BinaryExpression(sum) if depth > 0 => starts_with_text(&sum.left, depth - 1),
        _ => false,
    }
}

/// A call with a fixed name through another name than the module's own `require`.
#[derive(Debug)]
struct Fixed {
    callee: (u32, u32),
    /// Where its argument starts.
    argument: u32,
    /// The import of `createRequire` that `createRequire(…)(…)` uses.
    maker: Option<SymbolId>,
    specifier: String,
    through: Through,
}

#[derive(Debug)]
struct Template {
    call: (u32, u32),
    argument: (u32, u32),
    reached: Reached,
    package: Option<String>,
    /// `None` for an `import()`.
    require: Option<TemplateRequire>,
}

#[derive(Debug)]
struct TemplateRequire {
    callee: (u32, u32),
    /// The `require` that CommonJS gives the module.
    of_the_module: bool,
    through: Through,
}

const SCRIPTS_AND_JSON: &[&str] = &["js", "cjs", "mjs", "json", "ts", "cts", "mts", "tsx"];

/// What `require` adds to a name that is no file, in its order.
const ENDINGS: &[&str] = &[".js", ".json", "/index.js", "/index.json"];

/// How a call reaches the module's `require`.
#[derive(Debug, Clone, Copy, Default)]
struct Through {
    /// The variable called; `None` for `createRequire(…)(…)` and for the `require`
    /// that CommonJS gives a module.
    variable: Option<SymbolId>,
    /// The variable the name `require` means at the call, which has to be renamed
    /// before a plain `require` written there is the bundler's.
    shadow: Option<SymbolId>,
}

/// A variable holding what `createRequire` returned.
#[derive(Debug)]
struct Binding {
    /// Named `require`, so the bundler's own is out of reach until it is renamed.
    shadows: bool,
    /// The scan refuses a fixed name called through it.
    refused: bool,
    /// The `createRequire(…)` it holds, and the import of `createRequire` that uses.
    init: (u32, u32),
    maker: Option<SymbolId>,
    /// Every use, and last the declaration, with the text for its new name.
    names: Vec<Edit>,
}

#[derive(Debug, Default)]
struct Found {
    templates: Vec<Template>,
    fixed: Vec<Fixed>,
    wrappers: Vec<Wrapper>,
    bindings: BTreeMap<SymbolId, Binding>,
    /// Each name the module imports `createRequire` by: where, and how often it is used.
    makers: BTreeMap<SymbolId, ((u32, u32), usize)>,
    importer: String,
}

type Edit = ((u32, u32), String);

impl Found {
    /// Whether the scan refuses this call as written.
    fn is_refused(&self, call: &Fixed) -> bool {
        call.through
            .variable
            .is_some_and(|symbol| self.bindings[&symbol].refused)
    }

    /// The edits, and whether one of them follows a call that builds as written.
    fn edits(
        &self,
        source: &str,
        answers: &BTreeMap<String, Answer>,
        scope: Scope,
    ) -> (Vec<Edit>, bool) {
        let mut edits = Vec::new();
        let mut optional = false;
        let mut used = BTreeSet::new();
        let mut followed = BTreeSet::new();
        for call in &self.fixed {
            let required = self.is_refused(call);
            if !required && scope == Scope::Refused {
                continue;
            }
            match answers.get(&call.specifier) {
                Some(Answer::Bundled) => {
                    edits.push((call.callee, "require".to_string()));
                    followed.insert(call.callee);
                    optional |= !required;
                    used.extend(call.through.variable);
                    used.extend(call.through.shadow);
                }
                Some(Answer::Shipped) if required => used.extend(call.through.variable),
                _ => {}
            }
        }
        for template in &self.templates {
            let (load, miss) = match &template.require {
                None => (
                    "import",
                    // Node's code and message. Nothing is looked up where the program runs.
                    format!(
                        "Promise.reject(Object.assign(new Error(\"Cannot find module '\"+n+{}),\
                         {{code:\"ERR_MODULE_NOT_FOUND\"}}))",
                        js_string(&format!("' imported from {}", self.importer))
                    ),
                ),
                Some(call) => {
                    if scope == Scope::Refused {
                        continue;
                    }
                    optional = true;
                    used.extend(call.through.variable);
                    used.extend(call.through.shadow);
                    let shadows = call.through.variable.is_some()
                        && call.through.variable == call.through.shadow;
                    let own = if shadows {
                        OWN_REQUIRE
                    } else {
                        &source[call.callee.0 as usize..call.callee.1 as usize]
                    };
                    ("require", format!("{own}(n)"))
                }
            };
            let table: String = template
                .reached
                .files
                .keys()
                .map(|file| {
                    let file = js_string(file);
                    format!("{file}:()=>{{return {load}({file})}},")
                })
                .collect();
            let endings: String = template
                .reached
                .endings
                .iter()
                .map(|ending| format!("??g(n+\"{ending}\")"))
                .collect();
            // A name spelled another way, such as `./locales/./en.js`, is the same file,
            // so a miss compares both as URLs under a base deep enough for any `..`.
            edits.push((
                (template.call.0, template.argument.0),
                format!(
                    "((f,n)=>{{const u=s=>new URL(s,\"file:///\"+\"-/\".repeat(99)).href,\
                     g=n=>Object.hasOwn(f,n)?n:Object.keys(f).find(k=>u(k)===u(n)),\
                     k=g(n){endings};\
                     return k?f[k]():{miss}}})({{{table}}},"
                ),
            ));
            edits.push(((template.argument.1, template.call.1), ")".to_string()));
        }
        for call in &self.fixed {
            // Under its new name, a call that leads nowhere is still the scan's to refuse.
            // One that was never refused, or that finds its package beside the bundle, must
            // not look like it.
            let renamed = call
                .through
                .variable
                .is_some_and(|symbol| used.contains(&symbol) && self.bindings[&symbol].shadows);
            if renamed
                && !followed.contains(&call.callee)
                && (answers.contains_key(&call.specifier) || !self.is_refused(call))
            {
                edits.push((
                    (call.callee.0, call.argument),
                    format!("{OWN_REQUIRE}.call(void 0,"),
                ));
            }
        }
        for symbol in used {
            let binding = &self.bindings[&symbol];
            if binding.shadows {
                for (span, name) in &binding.names {
                    // The callee of a call followed above already has its text.
                    if !edits
                        .iter()
                        .any(|((start, end), _)| *start <= span.0 && span.1 <= *end)
                    {
                        edits.push((*span, name.clone()));
                    }
                }
            }
        }
        edits.extend(self.leftovers(source, &followed));
        (edits, optional)
    }

    /// Take out each `createRequire(…)` whose every use was followed, and then the import
    /// of `createRequire` if nothing else needs it. A module that keeps either counts as
    /// one that can load anything by name, which costs the program its single-executable
    /// shape.
    fn leftovers(&self, source: &str, followed: &BTreeSet<(u32, u32)>) -> Vec<Edit> {
        let mut edits = Vec::new();
        let mut spent: BTreeMap<SymbolId, usize> = BTreeMap::new();
        for call in &self.fixed {
            if followed.contains(&call.callee)
                && let Some(maker) = call.maker
            {
                *spent.entry(maker).or_default() += 1;
            }
        }
        for binding in self.bindings.values() {
            let uses = &binding.names[..binding.names.len() - 1];
            if !uses.is_empty() && uses.iter().all(|(span, _)| followed.contains(span)) {
                edits.push((binding.init, "void 0".to_string()));
                if let Some(maker) = binding.maker {
                    *spent.entry(maker).or_default() += 1;
                }
            }
        }
        for (maker, spent) in spent {
            let Some(((start, end), uses)) = self.makers.get(&maker) else {
                continue;
            };
            let after = source[*end as usize..].trim_start();
            let end = match after.chars().next() {
                Some(',') => source.len() - after.len() + 1,
                Some('}') => *end as usize,
                _ => continue,
            };
            if spent == *uses {
                edits.push(((*start, end as u32), String::new()));
            }
        }
        edits
    }
}

fn apply(source: &str, edits: Vec<Edit>) -> anyhow::Result<MagicString<'static>> {
    let mut magic = MagicString::new(source.to_owned());
    for ((start, end), text) in edits {
        magic
            .update(start, end, text)
            .map_err(|why| anyhow::anyhow!("rewriting an import: {why}"))?;
    }
    Ok(magic)
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).expect("a string serializes")
}

impl KnownImports {
    /// Note each `require` that stays as written. In a module that sits in another folder
    /// than the entry it also has to look from there, where `--include` puts the files, and
    /// not from the bundle.
    fn leave(&self, id: &str, source: &str, found: &Found) -> Vec<Edit> {
        let path = Path::new(clean_url(id));
        let dir = path.parent().unwrap_or(path);
        let mut edits = Vec::new();
        let mut left = Vec::new();
        for template in &found.templates {
            let Some(call) = &template.require else {
                continue;
            };
            let files = template.reached.files.values();
            left.push(Left {
                line: source[..template.call.0 as usize].matches('\n').count() + 1,
                folder: normalize(&template.reached.folder),
                files: files
                    .filter(|file| file.is_file())
                    .map(|file| normalize(file))
                    .collect(),
                package: template.package.clone(),
            });
            if call.of_the_module && dir != self.root {
                edits.push((
                    call.callee,
                    "require(\"node:module\").createRequire(__filename)".to_string(),
                ));
            }
        }
        if !left.is_empty()
            && let Ok(mut all) = self.left.lock()
        {
            all.insert(id.to_string(), left);
        }
        edits
    }

    /// Take out what only looked as if it could be loaded.
    async fn keep_what_resolves(
        &self,
        ctx: &SharedTransformPluginContext,
        importer: &str,
        found: &mut Found,
    ) {
        for template in &mut found.templates {
            if !template.reached.candidates {
                continue;
            }
            let import_kind = match template.require {
                Some(_) => ImportKind::Require,
                None => ImportKind::DynamicImport,
            };
            let mut kept = Files::new();
            for (name, file) in std::mem::take(&mut template.reached.files) {
                let options = PluginContextResolveOptions {
                    import_kind,
                    ..Default::default()
                };
                if let Ok(Ok(_)) = ctx.resolve(&name, Some(importer), Some(options)).await {
                    kept.insert(name, file);
                }
            }
            template.reached.files = kept;
        }
        found
            .templates
            .retain(|template| !template.reached.files.is_empty());
    }

    /// Whether every name a wrapper is called with leads somewhere. A name that doesn't is
    /// refused as the computed `import()` it is written as.
    async fn reaches_all(
        &self,
        ctx: &SharedTransformPluginContext,
        importer: &str,
        wrapper: &Wrapper,
    ) -> bool {
        for (_, specifier) in &wrapper.calls {
            let known = nub_phantom_core::builtins::is_builtin(specifier)
                || self
                    .external
                    .iter()
                    .any(|package| is_package_specifier(specifier, package));
            let options = PluginContextResolveOptions {
                import_kind: ImportKind::DynamicImport,
                ..Default::default()
            };
            if !known
                && !matches!(
                    ctx.resolve(specifier, Some(importer), Some(options)).await,
                    Ok(Ok(_))
                )
            {
                return false;
            }
        }
        true
    }

    fn find(&self, path: &str, source: &str) -> Found {
        if source.contains(OWN_REQUIRE) {
            return Found::default();
        }
        let Some(parsed) = Parsed::read(path, source) else {
            return Found::default();
        };
        let (program, scoping) = (parsed.program(), parsed.names());

        let mut makers = Makers::imported(program, scoping, path, source);
        makers.visit_program(program);
        let mut calls = Calls {
            makers,
            path: Path::new(path),
            imports_kept: dynamic_import_allowed(&self.allow_dynamic, &self.working_dir, path),
            found: Found::default(),
        };
        calls.found.bindings = calls.makers.bindings(program);
        calls.found.makers = calls
            .makers
            .create_require
            .iter()
            .map(|(symbol, at)| {
                let uses = scoping.get_resolved_reference_ids(*symbol).len();
                (*symbol, (*at, uses))
            })
            .collect();
        calls.visit_program(program);
        let kept = calls.imports_kept;
        let mut found = calls.found;
        found.templates.retain(|template| {
            let mut names = template.reached.files.keys();
            !names.any(|name| {
                let mut external = self.external.iter();
                external.any(|package| is_package_specifier(name, package))
            })
        });
        if !kept {
            found.wrappers = Wrappers::find(program, scoping);
        }
        let slashed = slash_path(Path::new(path));
        found.importer = match slashed.rfind("/node_modules/") {
            Some(at) => slashed[at + 1..].to_string(),
            None => pathdiff::diff_paths(path, &self.root)
                .map(|path| slash_path(&path))
                .unwrap_or_default(),
        };
        found
    }
}

#[derive(Clone, Copy)]
struct Made {
    declared: (u32, u32),
    init: (u32, u32),
    maker: Option<SymbolId>,
}

/// The names a module has for `createRequire`, and the variables it made with it.
pub(super) struct Makers<'s> {
    scoping: &'s Scoping,
    /// The folder the module is in, and what its variables hold. For a module that names
    /// `createRequire`.
    places: Option<(&'s Path, Paths<'s, 's>)>,
    /// Node loads the module as CommonJS, so it is given a `require`.
    pub(super) commonjs: bool,
    /// Each name for it, and where it is named.
    create_require: BTreeMap<SymbolId, (u32, u32)>,
    module: BTreeSet<SymbolId>,
    /// Each variable: where it is declared, and what it holds.
    made: BTreeMap<SymbolId, Made>,
    /// Variables that only ever hold the `require` CommonJS gives a module.
    aliases: BTreeSet<SymbolId>,
    /// Functions that do nothing but return it.
    returning: BTreeSet<SymbolId>,
    /// Variables that hold what a call returned, and the function called.
    returned: Vec<(SymbolId, SymbolId)>,
    /// Variables declared with no value.
    unset: BTreeSet<SymbolId>,
}

impl<'s> Makers<'s> {
    pub(super) fn imported(
        program: &Program<'_>,
        scoping: &'s Scoping,
        path: &'s str,
        source: &str,
    ) -> Self {
        let commonjs = node_classifies_as_commonjs(path, ModuleSyntax::of(program), false);
        let around = Around {
            commonjs,
            settled: true,
            ..Around::default()
        };
        let module = Path::new(path);
        let folder = module.parent().filter(|_| source.contains("createRequire"));
        let mut makers = Self {
            scoping,
            places: folder.map(|it| (it, Paths::read(program, module, scoping, around))),
            commonjs,
            create_require: BTreeMap::new(),
            module: BTreeSet::new(),
            made: BTreeMap::new(),
            aliases: BTreeSet::new(),
            returning: BTreeSet::new(),
            returned: Vec::new(),
            unset: BTreeSet::new(),
        };
        for statement in &program.body {
            let Statement::ImportDeclaration(import) = statement else {
                continue;
            };
            if !is_module_builtin(&import.source.value) {
                continue;
            }
            for specifier in import.specifiers.iter().flatten() {
                let Some(symbol) = specifier.local().symbol_id.get() else {
                    continue;
                };
                match specifier {
                    ImportDeclarationSpecifier::ImportSpecifier(named)
                        if named.imported.name() == "createRequire" =>
                    {
                        makers
                            .create_require
                            .insert(symbol, (named.span.start, named.span.end));
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(named)
                        if named.imported.name() != "default" => {}
                    _ => {
                        makers.module.insert(symbol);
                    }
                }
            }
        }
        makers
    }

    pub(super) fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }

    /// `require("node:module")`, or a variable holding it.
    fn is_module(&self, expr: &Expression<'_>) -> bool {
        match expr.get_inner_expression() {
            Expression::Identifier(id) => self
                .symbol(id)
                .is_some_and(|symbol| self.module.contains(&symbol)),
            Expression::CallExpression(call) => {
                matches!(&call.callee, Expression::Identifier(id)
                    if id.name == "require" && self.symbol(id).is_none())
                    && call
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .is_some_and(|name| {
                            static_specifier(name).is_some_and(|name| is_module_builtin(&name))
                        })
            }
            _ => false,
        }
    }

    /// The name `createRequire(…)` calls it by, when that is a name of its own.
    fn maker(&self, expr: &Expression<'_>) -> Option<SymbolId> {
        let Expression::CallExpression(call) = made_on_the_spot(expr) else {
            return None;
        };
        let Expression::Identifier(id) = call.callee.get_inner_expression() else {
            return None;
        };
        self.symbol(id)
            .filter(|symbol| self.create_require.contains_key(symbol))
    }

    /// The `require` that CommonJS gives a module, by its own name.
    fn is_plain_require(&self, expr: &Expression<'_>) -> bool {
        self.commonjs
            && matches!(expr.get_inner_expression(), Expression::Identifier(id)
                if id.name == "require" && self.symbol(id).is_none())
    }

    /// Whether the module assigns to it, so that another name for it stands for what it was.
    fn is_replaced(&self) -> bool {
        let unbound = self.scoping.root_unresolved_references();
        unbound.get("require").is_some_and(|uses| {
            uses.iter()
                .any(|&reference| self.scoping.get_reference(reference).is_write())
        })
    }

    /// A function that does nothing but return the `require` CommonJS gives the module.
    fn only_returns_require(&self, function: &Expression<'_>) -> bool {
        match function.get_inner_expression() {
            Expression::FunctionExpression(it) => self.is_returning(it),
            Expression::ArrowFunctionExpression(it) => {
                let result = it.get_expression().or_else(|| only_return(&it.body));
                !it.r#async && result.is_some_and(|result| self.is_plain_require(result))
            }
            _ => false,
        }
    }

    fn is_returning(&self, function: &Function<'_>) -> bool {
        !function.r#async
            && !function.generator
            && function
                .body
                .as_deref()
                .and_then(only_return)
                .is_some_and(|result| self.is_plain_require(result))
    }

    /// The function that `expr` is a call of, when that has a name.
    fn called(&self, expr: &Expression<'_>) -> Option<SymbolId> {
        match expr.get_inner_expression() {
            Expression::CallExpression(call) if !call.optional => {
                match call.callee.get_inner_expression() {
                    Expression::Identifier(id) => self.symbol(id),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Whether `symbol` means what it is declared as wherever it is used.
    fn is_settled(&self, symbol: SymbolId) -> bool {
        !self.scoping.symbol_is_mutated(symbol)
            && self.scoping.symbol_redeclarations(symbol).is_empty()
    }

    /// `load()`, where `load` does nothing but return `require`.
    fn returns_require(&self, expr: &Expression<'_>) -> bool {
        self.called(expr)
            .is_some_and(|function| self.returning.contains(&function))
    }

    /// A `require` that a function in the module is given: `function (require, exports) {`.
    pub(super) fn is_given_require(&self, expr: &Expression<'_>) -> bool {
        matches!(expr.get_inner_expression(), Expression::Identifier(id)
        if id.name == "require" && self.symbol(id).is_some_and(|symbol| {
            self.scoping.symbol_scope_id(symbol) != self.scoping.root_scope_id()
        }))
    }

    /// This module's `require`, by its own name, held in a variable, or made on the spot.
    pub(super) fn is_require(&self, expr: &Expression<'_>) -> bool {
        self.is_plain_require(expr)
            || self.makes_require(expr)
            || self.returns_require(expr)
            || matches!(expr.get_inner_expression(), Expression::Identifier(id)
            if id.name == OWN_REQUIRE
                || self.symbol(id).is_some_and(|symbol| {
                    self.aliases.contains(&symbol) || self.made.contains_key(&symbol)
                }))
    }

    /// `createRequire(<this module's own location>)`.
    fn makes_require(&self, expr: &Expression<'_>) -> bool {
        let Expression::CallExpression(call) = made_on_the_spot(expr) else {
            return false;
        };
        let named = match called_as(call) {
            Expression::Identifier(id) => self
                .symbol(id)
                .is_some_and(|symbol| self.create_require.contains_key(&symbol)),
            // Of whatever holds `node:module`, which each compiler wraps in its own way.
            Expression::StaticMemberExpression(member) => member.property.name == "createRequire",
            _ => false,
        };
        let [place] = call.arguments.as_slice() else {
            return false;
        };
        named && place.as_expression().is_some_and(|it| self.is_here(it))
    }

    /// Whether `createRequire(place)` finds what the module's own `require` does. That goes by
    /// the folder alone.
    fn is_here(&self, place: &Expression<'_>) -> bool {
        // An ES module has none, except for TypeScript that compiles to CommonJS.
        if matches!(place.get_inner_expression(), Expression::Identifier(id)
            if id.name == "__filename" && self.symbol(id).is_none())
        {
            return true;
        }
        let Some((folder, paths)) = &self.places else {
            return false;
        };
        matches!(paths.of(place).as_slice(), [known]
            if known.required_from().as_deref() == Some(*folder))
    }

    /// Everything known about each variable that a call can be followed through. One
    /// the module exports or assigns again is not.
    fn bindings(&self, program: &Program<'_>) -> BTreeMap<SymbolId, Binding> {
        let mut names = Names {
            makers: self,
            uses: BTreeMap::new(),
            exported: BTreeSet::new(),
        };
        names.visit_program(program);
        let Names {
            mut uses, exported, ..
        } = names;
        self.made
            .iter()
            .filter(|(symbol, _)| {
                !exported.contains(symbol) && !self.scoping.symbol_is_mutated(**symbol)
            })
            .map(|(symbol, made)| {
                let shadows = self.scoping.symbol_name(*symbol) == "require";
                let mut names = uses.remove(symbol).unwrap_or_default();
                names.push((made.declared, OWN_REQUIRE.to_string()));
                let binding = Binding {
                    shadows,
                    refused: shadows
                        && self.scoping.symbol_scope_id(*symbol) == self.scoping.root_scope_id(),
                    init: made.init,
                    maker: made.maker,
                    names,
                };
                (*symbol, binding)
            })
            .collect()
    }
}

/// What `call` calls, which a compiled import wraps: `(0, node_module_1.createRequire)(…)`.
fn called_as<'b, 'a>(call: &'b CallExpression<'a>) -> &'b Expression<'a> {
    match call.callee.get_inner_expression() {
        Expression::SequenceExpression(sequence) => sequence
            .expressions
            .last()
            .map_or(&call.callee, Expression::get_inner_expression),
        callee => callee,
    }
}

/// `value` in `(() => value)()`, which is how Rolldown writes one that may go unused.
fn made_on_the_spot<'b, 'a>(expr: &'b Expression<'a>) -> &'b Expression<'a> {
    let expr = expr.get_inner_expression();
    if let Expression::CallExpression(call) = expr
        && call.arguments.is_empty()
        && let Expression::ArrowFunctionExpression(it) = call.callee.get_inner_expression()
        && !it.r#async
        && it.params.is_empty()
        && let Some(value) = it.get_expression().or_else(|| only_return(&it.body))
    {
        return value.get_inner_expression();
    }
    expr
}

fn is_module_builtin(name: &str) -> bool {
    matches!(name, "module" | "node:module")
}

impl<'a> Visit<'a> for Makers<'_> {
    fn visit_program(&mut self, it: &Program<'a>) {
        walk::walk_program(self, it);
        // A function can be called above where it is written.
        for (variable, function) in std::mem::take(&mut self.returned) {
            if self.returning.contains(&function) {
                self.aliases.insert(variable);
            }
        }
        if self.is_replaced() {
            self.aliases.clear();
            self.returning.clear();
        }
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        if it.is_declaration()
            && self.is_returning(it)
            && let Some(symbol) = it.id.as_ref().and_then(|id| id.symbol_id.get())
            && self.is_settled(symbol)
        {
            self.returning.insert(symbol);
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if it.operator == AssignmentOperator::Assign
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left
            && let Some(symbol) = self.symbol(id)
            && self.unset.contains(&symbol)
            && self.is_plain_require(&it.right)
            && self
                .scoping
                .get_resolved_references(symbol)
                .filter(|reference| reference.is_write())
                .count()
                == 1
        {
            self.aliases.insert(symbol);
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let (None, BindingPattern::BindingIdentifier(id)) = (&it.init, &it.id) {
            self.unset.extend(id.symbol_id.get());
        }
        if let Some(init) = &it.init {
            match &it.id {
                BindingPattern::BindingIdentifier(id) => {
                    if let Some(symbol) = id.symbol_id.get() {
                        if self.is_plain_require(init) {
                            if !self.scoping.symbol_is_mutated(symbol) {
                                self.aliases.insert(symbol);
                            }
                        } else if self.is_module(init) {
                            self.module.insert(symbol);
                        } else if self.makes_require(init) {
                            let held = init.span();
                            let made = Made {
                                declared: (id.span.start, id.span.end),
                                init: (held.start, held.end),
                                maker: self.maker(init),
                            };
                            self.made.insert(symbol, made);
                        } else if self.is_settled(symbol) {
                            if self.only_returns_require(init) {
                                self.returning.insert(symbol);
                            }
                            let function = self.called(init);
                            self.returned
                                .extend(function.map(|function| (symbol, function)));
                        }
                    }
                }
                BindingPattern::ObjectPattern(pattern) if self.is_module(init) => {
                    for property in &pattern.properties {
                        if !property.computed
                            && property.key.is_specific_static_name("createRequire")
                            && let BindingPattern::BindingIdentifier(id) = &property.value
                            && let Some(symbol) = id.symbol_id.get()
                        {
                            self.create_require
                                .insert(symbol, (property.span.start, property.span.end));
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_variable_declarator(self, it);
    }
}

/// Every use of the variables in [`Makers::made`], with what to write there instead.
struct Names<'m, 's> {
    makers: &'m Makers<'s>,
    uses: BTreeMap<SymbolId, Vec<Edit>>,
    exported: BTreeSet<SymbolId>,
}

impl Names<'_, '_> {
    fn made(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.makers
            .symbol(id)
            .filter(|symbol| self.makers.made.contains_key(symbol))
    }
}

impl<'a> Visit<'a> for Names<'_, '_> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if let Some(symbol) = self.made(it) {
            self.uses
                .entry(symbol)
                .or_default()
                .push(((it.span.start, it.span.end), OWN_REQUIRE.to_string()));
        }
    }

    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if it.shorthand
            && let Expression::Identifier(id) = &it.value
            && let Some(symbol) = self.made(id)
        {
            self.uses.entry(symbol).or_default().push((
                (it.span.start, it.span.end),
                format!("{}: {OWN_REQUIRE}", id.name),
            ));
            return;
        }
        walk::walk_object_property(self, it);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if let Some(Declaration::VariableDeclaration(declaration)) = &it.declaration {
            for declarator in &declaration.declarations {
                if let BindingPattern::BindingIdentifier(id) = &declarator.id {
                    self.exported.extend(id.symbol_id.get());
                }
            }
        }
        for specifier in &it.specifiers {
            if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &specifier.local {
                self.exported.extend(self.made(id));
            }
        }
        walk::walk_export_named_declaration(self, it);
    }
}

struct Calls<'p, 's> {
    makers: Makers<'s>,
    path: &'p Path,
    /// `--allow-dynamic-import` names this module.
    imports_kept: bool,
    found: Found,
}

impl Calls<'_, '_> {
    /// How this call reaches the module's `require`, and whether that is the one
    /// CommonJS gives it. `None` when it calls anything else.
    fn through(&self, call: &CallExpression<'_>) -> Option<(Through, bool)> {
        if call.optional {
            return None;
        }
        let mut own = false;
        let (variable, scope) = match call.callee.get_inner_expression() {
            Expression::Identifier(id) => {
                let reference = self.makers.scoping.get_reference(id.reference_id.get()?);
                match reference.symbol_id() {
                    None if self.makers.is_plain_require(&call.callee) => {
                        return Some((Through::default(), true));
                    }
                    None => return None,
                    Some(symbol) if self.makers.aliases.contains(&symbol) => {
                        own = true;
                        (None, reference.scope_id())
                    }
                    Some(symbol) => {
                        self.found.bindings.get(&symbol)?;
                        (Some(symbol), reference.scope_id())
                    }
                }
            }
            callee if self.makers.makes_require(callee) || self.makers.returns_require(callee) => {
                own = self.makers.returns_require(callee);
                let Expression::CallExpression(maker) = callee else {
                    return None;
                };
                let mut at = called_as(maker);
                let id = loop {
                    at = match at {
                        Expression::Identifier(id) => break id,
                        Expression::StaticMemberExpression(member) => {
                            member.object.get_inner_expression()
                        }
                        _ => return None,
                    }
                };
                let reference = self.makers.scoping.get_reference(id.reference_id.get()?);
                (None, reference.scope_id())
            }
            _ => return None,
        };
        let shadow = self.makers.scoping.find_binding(scope, "require".into());
        if shadow.is_some_and(|symbol| !self.found.bindings.contains_key(&symbol)) {
            return None;
        }
        Some((Through { variable, shadow }, own))
    }
}

impl<'a> Visit<'a> for Calls<'_, '_> {
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if let Expression::ImportExpression(import) = expr
            && !self.imports_kept
            && import.phase.is_none()
            && let Some(pattern) = Pattern::of(&import.source, false)
            && let Some(reached) = pattern.reached(self.path)
            && import
                .options
                .as_ref()
                .is_none_or(|options| pattern.extension() == "json" && says_json(options))
        {
            let argument = import.source.span();
            self.found.templates.push(Template {
                call: (import.span.start, import.span.end),
                argument: (argument.start, argument.end),
                reached,
                package: pattern.package,
                require: None,
            });
        }
        walk::walk_expression(self, expr);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(argument) = call.arguments.first().and_then(Argument::as_expression)
            && let Some((through, own)) = self.through(call)
        {
            let callee = call.callee.span();
            let callee = (callee.start, callee.end);
            if let Some(specifier) = static_specifier(argument) {
                if !self.makers.is_plain_require(&call.callee)
                    && !nub_phantom_core::builtins::is_builtin(&specifier)
                {
                    self.found.fixed.push(Fixed {
                        callee,
                        argument: argument.span().start,
                        maker: self.makers.maker(&call.callee),
                        specifier,
                        through,
                    });
                }
            } else if let Some(pattern) = Pattern::of(argument, true)
                && let Some(reached) = pattern.reached(self.path)
            {
                let argument = argument.span();
                self.found.templates.push(Template {
                    call: (call.span.start, call.span.end),
                    argument: (argument.start, argument.end),
                    reached,
                    package: pattern.package,
                    require: Some(TemplateRequire {
                        callee,
                        of_the_module: own,
                        through,
                    }),
                });
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// `{ with: { type: "json" } }`, which is what the bundler does with a `.json` anyway.
pub(super) fn says_json(options: &Expression<'_>) -> bool {
    fn only<'b, 'a>(expr: &'b Expression<'a>, name: &str) -> Option<&'b Expression<'a>> {
        let Expression::ObjectExpression(object) = expr.get_inner_expression() else {
            return None;
        };
        let [ObjectPropertyKind::ObjectProperty(property)] = object.properties.as_slice() else {
            return None;
        };
        (!property.computed && property.key.is_specific_static_name(name))
            .then_some(&property.value)
    }
    only(options, "with")
        .and_then(|attributes| only(attributes, "type"))
        .and_then(static_specifier)
        .is_some_and(|kind| kind == "json")
}
