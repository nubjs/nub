//! Imports that are not written as a plain `import` or `require` of a fixed name, and
//! whose files the build can still tell.
//!
//! Two forms, both of which Node runs and the bundler leaves alone:
//!
//! - `import(`./locales/${lang}.js`)`, and `require` of the same. The folder and the
//!   extension are fixed, so every file the value can name is on disk now. The call
//!   becomes a lookup in a table with one literal import per file.
//! - `createRequire(import.meta.url)("./data.json")`, directly or through a variable.
//!   The name is fixed; only the function calling it is a value. The call becomes a
//!   plain `require`, which the bundler follows.
//!
//! Rolldown has a transform for the first as a Vite plugin, in a crate it does not
//! publish. The matching here follows esbuild's: see [`Pattern`].
//!
//! THIS NEVER FAILS A BUILD THAT WORKED WITHOUT IT. A computed `require`, and a
//! `createRequire` under a name other than `require`, already build and are resolved
//! where the program runs. Following them brings files into the bundle that may not
//! parse or may import something that is not installed. When a build that followed one
//! fails, [`super::bundle`] runs again with [`Scope::Refused`], which leaves those as
//! written and keeps to the forms that are refused otherwise.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, BindingPattern, CallExpression, Declaration, ExportNamedDeclaration, Expression,
    IdentifierReference, ImportDeclarationSpecifier, ObjectProperty, ObjectPropertyKind, Program,
    Statement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContextResolveOptions, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;
use string_wizard::{Hires, MagicString, SourceMapOptions};

use super::bundle::{
    argument_is_one_static_string, dynamic_import_allowed, is_package_specifier,
    node_classifies_as_commonjs, slash_path, static_specifier,
};

/// Which calls to follow. See the module comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    /// Only what the build refuses when it is left as written.
    Refused,
}

/// What a `require` binding made by `createRequire` is renamed to, so that the plain
/// `require` written beside it is the bundler's.
///
/// The scan for unresolved imports knows this name too, and refuses a call through it
/// that leads nowhere.
pub(super) const OWN_REQUIRE: &str = "__nubOwnRequire";

#[derive(Debug)]
pub struct KnownImports {
    pub scope: Scope,
    /// `--allow-dynamic-import`, which keeps the sites it names as written.
    pub allow_dynamic: Vec<String>,
    pub working_dir: PathBuf,
    /// `--external`: looked up where the program runs, so never followed.
    pub external: Vec<String>,
    /// What an importer's path is given relative to in an error message.
    pub root: PathBuf,
    /// Nub's own runtime, whose `createRequire` calls name files the payload carries.
    pub runtime_dir: Option<PathBuf>,
    /// Whether a call was followed that would also have built as written.
    pub followed_optional: AtomicBool,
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
        let found = self.find(id, args.code);
        if found.templates.is_empty() && found.fixed.is_empty() {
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
        let (edits, optional) = found.edits(args.code, &answers, self.scope);
        if edits.is_empty() {
            return Ok(None);
        }
        if optional {
            self.followed_optional.store(true, Ordering::Relaxed);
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

/// The cheap reject: most modules hold neither form, and this pass parses.
fn may_apply(code: &str) -> bool {
    code.contains("createRequire")
        || (code.contains("./")
            && ["require(", "import("].iter().any(|call| {
                code.match_indices(call)
                    .any(|(at, _)| !argument_is_one_static_string(&code[at + call.len()..]))
            }))
}

/// A relative specifier with at least one value in it, such as `./locales/${lang}.js`.
///
/// What it must have, and why:
///
/// - It starts with `./` or `../`. Anything else names a package or an absolute path.
/// - It names a folder, or the start of a file name, before the first value. `./${x}.js`
///   would take in every script beside the module, the module included.
/// - It ends in a fixed file extension. Without one the folder's other files match too,
///   and an `import()` needs the extension anyway. `.node` does not count: a folder of
///   addons is one per platform, and only one of them can ship.
///
/// A value that follows a `/` may hold a `/` of its own, so files in subfolders match.
/// Leaving them out would build a program that fails on a file that was there. Any other
/// value stays within one name. `node_modules`, names starting with a dot, linked
/// directories and `.d.ts` files never match.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    /// The fixed text around the values: always one more entry than there are values.
    text: Vec<String>,
}

impl Pattern {
    fn of(expr: &Expression<'_>) -> Option<Self> {
        let mut text = vec![String::new()];
        flatten(expr, &mut text, 32)?;
        let (first, last) = (text.first()?, text.last()?);
        if text.len() < 2
            || !(first.starts_with("./") || first.starts_with("../"))
            // Characters an `import()` reads as part of a URL rather than of a name.
            || text.iter().any(|t| t.contains(['?', '#', '%', '\\']))
        {
            return None;
        }
        let (folder, name) = first.rsplit_once('/')?;
        if name.is_empty()
            && folder
                .split('/')
                .all(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        let (_, extension) = last.rsplit('/').next()?.rsplit_once('.')?;
        (!extension.is_empty()
            && extension != "node"
            && extension.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(Self { text })
    }

    fn extension(&self) -> &str {
        self.text
            .last()
            .and_then(|last| last.rsplit_once('.'))
            .map_or("", |(_, extension)| extension)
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

    /// Every specifier this can evaluate to that names a file beside `importer`.
    fn specifiers(&self, importer: &Path) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let (Some(dir), Some((folder, _))) = (importer.parent(), self.text[0].rsplit_once('/'))
        else {
            return found;
        };
        self.walk(&dir.join(folder), folder, &mut found);
        found
    }

    fn walk(&self, dir: &Path, at: &str, found: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let at = format!("{at}/{name}");
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if self.reaches_subfolders() {
                    self.walk(&entry.path(), &at, found);
                }
            } else if entry.path().is_file() {
                found.extend(written_as(&at).into_iter().filter(|at| self.matches(at)));
            }
        }
    }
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
            if stem.ends_with(".d") {
                return Vec::new();
            }
            names.extend(outputs.iter().map(|output| format!("{stem}{output}")));
            break;
        }
    }
    names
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

fn starts_with_text(expr: &Expression<'_>, depth: u32) -> bool {
    match expr.get_inner_expression() {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
        Expression::BinaryExpression(sum) if depth > 0 => starts_with_text(&sum.left, depth - 1),
        _ => false,
    }
}

/// A call through `createRequire` with a fixed name.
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
    files: BTreeSet<String>,
    /// `None` for an `import()`.
    require: Option<TemplateRequire>,
}

#[derive(Debug)]
struct TemplateRequire {
    callee: (u32, u32),
    through: Through,
}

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
    names: Vec<((u32, u32), String)>,
}

#[derive(Debug, Default)]
struct Found {
    templates: Vec<Template>,
    fixed: Vec<Fixed>,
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
                .files
                .iter()
                .map(|file| {
                    let file = js_string(file);
                    format!("{file}:()=>{{return {load}({file})}},")
                })
                .collect();
            // A name spelled another way, such as `./locales/./en.js`, is the same file,
            // so a miss compares both as URLs under a base deep enough for any `..`.
            edits.push((
                (template.call.0, template.argument.0),
                format!(
                    "((f,n)=>{{const u=s=>new URL(s,\"file:///\"+\"-/\".repeat(99)).href,\
                     k=Object.hasOwn(f,n)?n:Object.keys(f).find(k=>u(k)===u(n));\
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
    fn find(&self, path: &str, source: &str) -> Found {
        let allocator = Allocator::default();
        let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
        let parsed = Parser::new(&allocator, source, source_type).parse();
        if parsed.panicked || source.contains(OWN_REQUIRE) {
            return Found::default();
        }
        let program = &parsed.program;
        let semantic = SemanticBuilder::new().build(program).semantic;
        let scoping = semantic.scoping();

        let mut makers = Makers::imported(program, scoping);
        makers.visit_program(program);
        let mut calls = Calls {
            makers,
            path: Path::new(path),
            commonjs: node_classifies_as_commonjs(path, ModuleSyntax::of(program)),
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
        let mut found = calls.found;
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
struct Makers<'s> {
    scoping: &'s Scoping,
    /// Each name for it, and where it is named.
    create_require: BTreeMap<SymbolId, (u32, u32)>,
    module: BTreeSet<SymbolId>,
    /// Each variable: where it is declared, and what it holds.
    made: BTreeMap<SymbolId, Made>,
}

impl<'s> Makers<'s> {
    fn imported(program: &Program<'_>, scoping: &'s Scoping) -> Self {
        let mut makers = Self {
            scoping,
            create_require: BTreeMap::new(),
            module: BTreeSet::new(),
            made: BTreeMap::new(),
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

    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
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
        let Expression::CallExpression(call) = expr.get_inner_expression() else {
            return None;
        };
        let Expression::Identifier(id) = call.callee.get_inner_expression() else {
            return None;
        };
        self.symbol(id)
            .filter(|symbol| self.create_require.contains_key(symbol))
    }

    /// `createRequire(<this module's own location>)`.
    fn makes_require(&self, expr: &Expression<'_>) -> bool {
        let Expression::CallExpression(call) = expr.get_inner_expression() else {
            return false;
        };
        let named = match call.callee.get_inner_expression() {
            Expression::Identifier(id) => self
                .symbol(id)
                .is_some_and(|symbol| self.create_require.contains_key(&symbol)),
            Expression::StaticMemberExpression(member) => {
                member.property.name == "createRequire" && self.is_module(&member.object)
            }
            _ => false,
        };
        named
            && call.arguments.len() == 1
            && match call.arguments[0]
                .as_expression()
                .map(Expression::get_inner_expression)
            {
                Some(Expression::Identifier(id)) => {
                    id.name == "__filename" && self.symbol(id).is_none()
                }
                Some(Expression::StaticMemberExpression(member)) => {
                    matches!(member.property.name.as_str(), "url" | "filename")
                        && matches!(&member.object, Expression::MetaProperty(meta)
                            if meta.meta.name == "import")
                }
                _ => false,
            }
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

fn is_module_builtin(name: &str) -> bool {
    matches!(name, "module" | "node:module")
}

impl<'a> Visit<'a> for Makers<'_> {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let Some(init) = &it.init {
            match &it.id {
                BindingPattern::BindingIdentifier(id) => {
                    if let Some(symbol) = id.symbol_id.get() {
                        if self.is_module(init) {
                            self.module.insert(symbol);
                        } else if self.makes_require(init) {
                            let held = init.span();
                            let made = Made {
                                declared: (id.span.start, id.span.end),
                                init: (held.start, held.end),
                                maker: self.maker(init),
                            };
                            self.made.insert(symbol, made);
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
    commonjs: bool,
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
        let (variable, scope) = match call.callee.get_inner_expression() {
            Expression::Identifier(id) => {
                let reference = self.makers.scoping.get_reference(id.reference_id.get()?);
                match reference.symbol_id() {
                    None if id.name == "require" && self.commonjs => {
                        return Some((Through::default(), true));
                    }
                    None => return None,
                    Some(symbol) => {
                        self.found.bindings.get(&symbol)?;
                        (Some(symbol), reference.scope_id())
                    }
                }
            }
            callee if self.makers.makes_require(callee) => {
                let Expression::CallExpression(maker) = callee else {
                    return None;
                };
                let id = match maker.callee.get_inner_expression() {
                    Expression::Identifier(id) => id,
                    Expression::StaticMemberExpression(member) => match &member.object {
                        Expression::Identifier(id) => id,
                        _ => return None,
                    },
                    _ => return None,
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
        Some((Through { variable, shadow }, false))
    }
}

impl<'a> Visit<'a> for Calls<'_, '_> {
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        if let Expression::ImportExpression(import) = expr
            && !self.imports_kept
            && import.phase.is_none()
            && let Some(pattern) = Pattern::of(&import.source)
            && import
                .options
                .as_ref()
                .is_none_or(|options| pattern.extension() == "json" && says_json(options))
        {
            let files = pattern.specifiers(self.path);
            if !files.is_empty() {
                let argument = import.source.span();
                self.found.templates.push(Template {
                    call: (import.span.start, import.span.end),
                    argument: (argument.start, argument.end),
                    files,
                    require: None,
                });
            }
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
                if !own && !nub_phantom_core::builtins::is_builtin(&specifier) {
                    self.found.fixed.push(Fixed {
                        callee,
                        argument: argument.span().start,
                        maker: self.makers.maker(&call.callee),
                        specifier,
                        through,
                    });
                }
            } else if let Some(pattern) = Pattern::of(argument) {
                let files = pattern.specifiers(self.path);
                if !files.is_empty() {
                    let argument = argument.span();
                    self.found.templates.push(Template {
                        call: (call.span.start, call.span.end),
                        argument: (argument.start, argument.end),
                        files,
                        require: Some(TemplateRequire { callee, through }),
                    });
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

/// `{ with: { type: "json" } }`, which is what the bundler does with a `.json` anyway.
fn says_json(options: &Expression<'_>) -> bool {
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
