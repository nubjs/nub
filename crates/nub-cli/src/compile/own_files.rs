//! Packages that look for files of their own by a path the bundler can't follow.
//!
//! `require("./rules/" + name)` where [`super::known_imports`] can't tell the files,
//! `require.resolve("./loader")`, or `readFileSync(join(__dirname, "words.json"))`. Under
//! Node the file is beside the module that asks, and a bundle has nothing there. So the
//! package ships as files, where the path leads to what it does under Node.
//!
//! Only a path that says it is the package's own counts, and only when it leads to
//! something the package ships. A name that can be anything is mostly a plugin loader the
//! program never uses, such as the one Express has for view engines. It is noted all the
//! same, for a package that lists what it could load that way: see
//! `NativeAddons::picked_by_name`.
//!
//! Asked of the modules that reached the output, after the bundle is made: see
//! `NativeAddons::plan_survivors`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    NewExpression, TryStatement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{SemanticBuilder, SymbolId};
use oxc_span::SourceType;
use rolldown::plugin::{
    HookTransformArgs, HookTransformReturn, HookUsage, Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::absent::owning_package;
use super::assets::normalize;
use super::bundle::{canonicalize, slash_path, static_specifier};
use super::known_imports::{Makers, computes_a_name, hands_on_require};
use super::unbundlable::{Reason, builds_a_path, first_asset};

/// Behind every plugin that turns such a call into something the bundler follows, so
/// that what this sees is what is left.
#[derive(Debug, Default)]
pub struct OwnFiles {
    /// Per module, what it looks for, relative to its package.
    found: Mutex<BTreeMap<String, String>>,
    /// The modules that `require` a name their source doesn't tell.
    by_name: Mutex<BTreeSet<String>>,
    /// The modules that build a path from where they are, whatever it leads to.
    builds: Mutex<BTreeSet<String>>,
}

impl OwnFiles {
    /// The packages whose modules in `shipped` look for files: name, real directory, why.
    pub fn among<'m>(
        &self,
        shipped: impl Iterator<Item = &'m str>,
    ) -> Vec<(String, PathBuf, Reason)> {
        let (Ok(found), Ok(builds)) = (self.found.lock(), self.builds.lock()) else {
            return Vec::new();
        };
        let mut assets: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        shipped
            .filter_map(|module| {
                let file = found.get(module);
                if file.is_none() && !builds.contains(module) {
                    return None;
                }
                let (name, root) = owning_package(module)?;
                let code = slash_path(Path::new(clean_url(module)).strip_prefix(&root).ok()?);
                let root = canonicalize(&root).ok()?;
                let reason = if let Some(file) = file {
                    let file = file.clone();
                    Reason::OwnFile { code, file }
                } else {
                    // `classify` asks the same of what the package's entry points lead to,
                    // and an import can name another file.
                    let asset = assets
                        .entry(root.clone())
                        .or_insert_with(|| first_asset(&root));
                    let asset = asset.clone()?;
                    Reason::ComputedAssetRead { code, asset }
                };
                Some((name, root, reason))
            })
            .collect()
    }

    /// The packages with a module in `shipped` that loads another by a name that can be
    /// anything: name and real directory, with all of their modules in `shipped`.
    pub fn loading_by_name<'m>(
        &self,
        shipped: impl Iterator<Item = &'m str> + Clone,
    ) -> BTreeMap<(String, PathBuf), Vec<&'m str>> {
        let mut packages = BTreeMap::new();
        let Ok(by_name) = self.by_name.lock() else {
            return packages;
        };
        for module in shipped.clone().filter(|module| by_name.contains(*module)) {
            packages.extend(owning_package(module).map(|package| (package, Vec::new())));
        }
        if !packages.is_empty() {
            for module in shipped {
                if let Some(package) = owning_package(module)
                    && let Some(modules) = packages.get_mut(&package)
                {
                    modules.push(module);
                }
            }
        }
        packages
    }
}

impl Plugin for OwnFiles {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:own-files")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        if matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        ) && may_apply(args.code)
            && let Some((_, root)) = owning_package(args.id)
            && let Some(looks) = looks(&root, Path::new(clean_url(args.id)), args.code)
            && let (Ok(mut found), Ok(mut by_name), Ok(mut builds)) =
                (self.found.lock(), self.by_name.lock(), self.builds.lock())
        {
            let id = || args.id.to_string();
            found.extend(looks.own_file.map(|file| (id(), file)));
            by_name.extend(looks.by_name.then(id));
            builds.extend(builds_a_path(args.code).then(id));
        }
        Ok(None)
    }
}

/// Whether `source` holds `name` as a value, which it can hand to a `require` that takes
/// any. The name in a plain `require` or `import` is no such value: the bundler follows it.
pub fn holds_as_a_value(module: &Path, source: &str, name: &str) -> bool {
    struct Values<'n> {
        name: &'n str,
        found: bool,
    }
    impl<'a> Visit<'a> for Values<'_> {
        fn visit_expression(&mut self, it: &Expression<'a>) {
            match it {
                Expression::ImportExpression(_) => {}
                Expression::CallExpression(call)
                    if call
                        .common_js_require()
                        .is_some_and(|required| required.value == self.name) => {}
                _ => {
                    self.found |= static_specifier(it).is_some_and(|value| value == self.name);
                    walk::walk_expression(self, it);
                }
            }
        }
    }
    if !source.contains(name) {
        return false;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let mut values = Values { name, found: false };
    values.visit_program(&Parser::new(&allocator, source, source_type).parse().program);
    values.found
}

/// The cheap reject: most modules hold none of these, and this pass parses.
fn may_apply(code: &str) -> bool {
    computes_a_name(code, &["require("])
        || hands_on_require(code)
        || (code.contains("./") && (code.contains(".resolve(") || code.contains("createRequire")))
        || ["__dirname", "__filename", "import.meta"]
            .iter()
            .any(|own| code.contains(own))
}

/// What a module loads that the bundler leaves alone.
#[derive(Default)]
struct Looks {
    /// The first thing in its own package, relative to that.
    own_file: Option<String>,
    /// Something whose name can be anything.
    by_name: bool,
}

fn looks(package: &Path, module: &Path, source: &str) -> Option<Looks> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
    let mut makers = Makers::imported(&parsed.program, semantic.scoping(), module.to_str()?);
    makers.visit_program(&parsed.program);
    let mut names = Names {
        makers: &makers,
        module,
        held: BTreeMap::new(),
    };
    names.visit_program(&parsed.program);
    let mut calls = Calls {
        names,
        package,
        trying: 0,
        looks: Looks::default(),
    };
    calls.visit_program(&parsed.program);
    Some(calls.looks)
}

/// As much of a string as the source tells.
#[derive(Clone)]
struct Known {
    /// Where the module is, when the string starts from there.
    from: Option<PathBuf>,
    text: String,
    /// Whether `text` is the rest of it.
    whole: bool,
}

impl Known {
    fn text(text: &str) -> Self {
        Self {
            from: None,
            text: text.to_string(),
            whole: true,
        }
    }

    fn place(from: &Path) -> Self {
        Self {
            from: Some(from.to_path_buf()),
            ..Self::text("")
        }
    }

    fn then(mut self, next: Option<Self>) -> Self {
        match next {
            Some(next) if self.whole && self.from.is_none() && self.text.is_empty() => next,
            Some(next) if self.whole && next.from.is_none() => {
                self.text.push_str(&next.text);
                self.whole = next.whole;
                self
            }
            _ => {
                self.whole = false;
                self
            }
        }
    }

    /// The folder it leads into, and the start of a name in there.
    fn split(&self) -> Option<(PathBuf, String)> {
        let from = self.from.as_deref()?;
        let Some((folder, name)) = self.text.rsplit_once('/') else {
            let name = from.file_name()?.to_str()?;
            return Some((from.parent()?.to_path_buf(), format!("{name}{}", self.text)));
        };
        let folder = format!("{}{folder}", from.to_str()?);
        Some((normalize(Path::new(&folder)), name.to_string()))
    }

    /// The whole path.
    fn path(&self) -> Option<PathBuf> {
        let (folder, name) = self.split()?;
        self.whole.then(|| normalize(&folder.join(name)))
    }
}

/// Calls that hand back the path they are given, in this form or another.
const SAME_PATH: &[&str] = &[
    "String",
    "decodeURI",
    "decodeURIComponent",
    "fileURLToPath",
    "normalize",
    "pathToFileURL",
    "realpathSync",
];

/// What a variable is first given, for those that hold a name or the start of one.
struct Names<'m, 's> {
    makers: &'m Makers<'s>,
    module: &'m Path,
    held: BTreeMap<SymbolId, Known>,
}

impl Names<'_, '_> {
    fn of(&self, expr: &Expression<'_>, depth: u32) -> Option<Known> {
        let depth = depth.checked_sub(1)?;
        let of = |expr: &Expression<'_>| self.of(expr, depth);
        let argument =
            |arguments: &[Argument<'_>], at: usize| arguments.get(at)?.as_expression().and_then(of);
        let dir = self.module.parent()?;
        match expr.get_inner_expression() {
            Expression::StringLiteral(text) => Some(Known::text(&text.value)),
            Expression::TemplateLiteral(template) => {
                let mut known = Known::text("");
                for (at, quasi) in template.quasis.iter().enumerate() {
                    known = known.then(Some(Known::text(quasi.value.cooked.as_ref()?)));
                    if let Some(value) = template.expressions.get(at) {
                        known = known.then(of(value));
                    }
                }
                Some(known)
            }
            Expression::BinaryExpression(sum) if sum.operator.as_str() == "+" => {
                Some(of(&sum.left)?.then(of(&sum.right)))
            }
            Expression::ConditionalExpression(either) => {
                of(&either.consequent).or_else(|| of(&either.alternate))
            }
            Expression::LogicalExpression(both) if both.operator.is_and() => of(&both.right),
            Expression::LogicalExpression(either) => of(&either.left).or_else(|| of(&either.right)),
            Expression::Identifier(id) => match self.makers.symbol(id) {
                Some(symbol) => self.held.get(&symbol).cloned(),
                None if !self.makers.commonjs => None,
                None if id.name == "__dirname" => Some(Known::place(dir)),
                None => (id.name == "__filename").then(|| Known::place(self.module)),
            },
            Expression::StaticMemberExpression(member) => {
                let own = matches!(&member.object, Expression::MetaProperty(meta) if meta.meta.name == "import");
                match member.property.name.as_str() {
                    "dirname" if own => Some(Known::place(dir)),
                    "url" | "filename" if own => Some(Known::place(self.module)),
                    "href" | "pathname" if !own => {
                        of(&member.object).filter(|url| url.from.is_some())
                    }
                    _ => None,
                }
            }
            Expression::NewExpression(new) if called(&new.callee) == Some("URL") => {
                let base = argument(&new.arguments, 1)?;
                let folder = if base.text.ends_with('/') {
                    base.path()?
                } else {
                    base.path()?.parent()?.to_path_buf()
                };
                let name = argument(&new.arguments, 0).filter(|name| name.from.is_none());
                Some(
                    Known::place(&folder)
                        .then(Some(Known::text("/")))
                        .then(name),
                )
            }
            Expression::CallExpression(call) => {
                let first = || argument(&call.arguments, 0).filter(|known| known.from.is_some());
                match called(&call.callee)? {
                    "join" | "resolve" => {
                        call.arguments
                            .iter()
                            .skip(1)
                            .try_fold(first()?, |path, next| {
                                let next = next.as_expression().and_then(of);
                                // `resolve` starts over at an absolute path.
                                let absolute =
                                    next.as_ref().is_some_and(|next| next.text.starts_with('/'));
                                (!absolute).then(|| path.then(Some(Known::text("/"))).then(next))
                            })
                    }
                    "dirname" => Some(Known::place(first()?.path()?.parent()?)),
                    "toString" => match call.callee.get_inner_expression() {
                        Expression::StaticMemberExpression(member) => of(&member.object),
                        _ => None,
                    },
                    name if SAME_PATH.contains(&name) => first(),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn hold(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>) {
        if let Some(symbol) = symbol
            && let Some(known) = self.of(value, DEPTH)
        {
            self.held.entry(symbol).or_insert(known);
        }
    }
}

const DEPTH: u32 = 32;

/// The last name of what is called: `join` for `join`, `path.join` and `(0, path.join)`.
fn called<'e>(callee: &'e Expression<'_>) -> Option<&'e str> {
    match callee.get_inner_expression() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(member) => Some(member.property.name.as_str()),
        Expression::SequenceExpression(sequence) => called(sequence.expressions.last()?),
        _ => None,
    }
}

impl<'a> Visit<'a> for Names<'_, '_> {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&it.id, &it.init) {
            self.hold(id.symbol_id.get(), init);
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            self.hold(self.makers.symbol(id), &it.right);
        }
        walk::walk_assignment_expression(self, it);
    }
}

struct Calls<'p, 'm, 's> {
    names: Names<'m, 's>,
    package: &'p Path,
    /// How many `try` blocks the walk is in.
    trying: usize,
    looks: Looks,
}

impl Calls<'_, '_, '_> {
    /// Note that the module looks for what `known` leads to, when the package ships it.
    ///
    /// `loaded` says that `require` gets the name. It tries endings, and even
    /// `require("./" + name)` can only mean the files beside the module, where a path
    /// that is no more than the module's own folder is mostly there to be printed or
    /// compared.
    fn look(&mut self, known: &Known, loaded: bool) {
        if self.looks.own_file.is_none() {
            self.looks.own_file = self.shipped(known, loaded);
        }
    }

    fn shipped(&self, known: &Known, loaded: bool) -> Option<String> {
        let whole = known.path();
        let (folder, name) = match &whole {
            Some(path) => (
                path.parent()?.to_path_buf(),
                path.file_name()?.to_str()?.to_string(),
            ),
            None => known.split()?,
        };
        let within = folder.strip_prefix(self.package).ok()?;
        let around = |path: &Path| self.names.module.starts_with(path);
        let only_itself = match &whole {
            Some(path) => around(path),
            None => name.is_empty() && around(&folder),
        };
        let elsewhere = within
            .components()
            .any(|part| part.as_os_str() == "node_modules");
        if elsewhere || (only_itself && !loaded) {
            return None;
        }
        let names: BTreeSet<String> = std::fs::read_dir(&folder)
            .ok()?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        let found = if whole.is_some() {
            ["", ".js", ".json", ".cjs", ".mjs", ".node"]
                .iter()
                .take(if loaded { 6 } else { 1 })
                .map(|ending| format!("{name}{ending}"))
                .find(|name| names.contains(name))?
        } else {
            names.iter().find(|entry| entry.starts_with(&name))?;
            format!("{name}*")
        };
        let found = slash_path(&within.join(found));
        // A package that can do without its version number reads it this way.
        (found != "package.json" || self.trying == 0).then_some(found)
    }

    /// `./x`, which is beside the module for whatever finds a name as `require` does.
    fn beside(&self, name: Known) -> Option<Known> {
        let relative =
            name.from.is_none() && (name.text.starts_with("./") || name.text.starts_with("../"));
        relative.then(|| {
            Known::place(self.names.module.parent().unwrap_or(self.package))
                .then(Some(Known::text("/")))
                .then(Some(name))
        })
    }

    fn call(&mut self, callee: &Expression<'_>, arguments: &[Argument<'_>]) {
        let Some(argument) = arguments.first().and_then(Argument::as_expression) else {
            return;
        };
        let makers = self.names.makers;
        let known = self.names.of(argument, DEPTH);
        let resolves = matches!(callee.get_inner_expression(),
            Expression::StaticMemberExpression(member) if member.property.name == "resolve"
                && (makers.is_require(&member.object)
                    || matches!(&member.object, Expression::MetaProperty(meta) if meta.meta.name == "import")));
        let requires = static_specifier(argument).is_none() && makers.is_require(callee);
        if arguments.len() == 1 && (resolves || requires) {
            let own = known.and_then(|known| match known.from {
                Some(_) => Some(known),
                None => self.beside(known),
            });
            match own {
                Some(own) => self.look(&own, true),
                None => self.looks.by_name |= requires,
            }
            return;
        }
        let Some(path) = known.and_then(|known| known.path()) else {
            return;
        };
        let own = match called(callee) {
            Some("fork" | "Worker") => path == self.names.module,
            Some("readdir" | "readdirSync" | "opendir" | "opendirSync") => {
                self.names.module.starts_with(&path) && path.starts_with(self.package)
            }
            _ => false,
        };
        if own && let Ok(within) = path.strip_prefix(self.package) {
            let all = if path == self.names.module { "" } else { "*" };
            let file = slash_path(&within.join(all));
            self.looks.own_file.get_or_insert(file);
        }
    }
}

impl<'a> Visit<'a> for Calls<'_, '_, '_> {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if !matches!(it, Expression::Identifier(_))
            && let Some(known) = self.names.of(it, DEPTH)
            && known.from.is_some()
        {
            self.look(&known, false);
        }
        walk::walk_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.call(&it.callee, &it.arguments);
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.call(&it.callee, &it.arguments);
        walk::walk_new_expression(self, it);
    }

    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        self.trying += 1;
        self.visit_block_statement(&it.block);
        self.trying -= 1;
        if let Some(handler) = &it.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &it.finalizer {
            self.visit_block_statement(finalizer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_value_unless_a_plain_require_or_import_has_it() {
        let holds = |source: &str| holds_as_a_value(Path::new("index.js"), source, "driver");
        assert!(holds("load('driver')"));
        assert!(holds("const drivers = { a: `driver` }"));
        assert!(!holds("load('driver-x')"));
        assert!(!holds(
            "try { require('driver') } catch { import('driver') }"
        ));
        assert!(!holds("import driver from 'driver'; driver()"));
        assert!(!holds("// needs 'driver'"));
    }

    #[test]
    fn a_name_counts_when_it_leads_to_a_file_of_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let package = super::super::bundle::canonicalize_for_bundler(dir.path());
        for file in [
            "package.json",
            "lib/index.js",
            "lib/loader.js",
            "rules/semi.js",
            "data/words.json",
        ] {
            let file = package.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        for (source, expected) in [
            ("require.resolve('./loader')", Some("lib/loader.js")),
            (
                "const p = '../rules/' + name; delete require.cache[require.resolve(p)]; require(p);",
                Some("rules/*"),
            ),
            ("let p; p = `../rules/s${x}`; require(p)", Some("rules/s*")),
            ("require(ok ? `./l${x}` : other)", Some("lib/l*")),
            ("const load = require; load('./' + name)", Some("lib/*")),
            (
                "const { createRequire } = require('module');\n\
                 const load = createRequire(__filename); load.resolve('./loader.js')",
                Some("lib/loader.js"),
            ),
            // From where the module is.
            (
                "readFileSync(path.join(__dirname, '..', 'data', 'words.json'))",
                Some("data/words.json"),
            ),
            (
                "const root = (0, path_1.dirname)(__dirname); exports.data = root + '/data';",
                Some("data"),
            ),
            (
                "import { fileURLToPath } from 'node:url';\n\
                 const __dirname = path.dirname(fileURLToPath(import.meta.url));\n\
                 export const at = (l) => path.resolve(__dirname, `../data/${l}.json`);",
                Some("data/*"),
            ),
            (
                "export default readFileSync(new URL('../data/words.json', import.meta.url))",
                Some("data/words.json"),
            ),
            ("require(path.join(__dirname, name))", Some("lib/*")),
            ("readdirSync(__dirname)", Some("lib/*")),
            ("new Worker(__filename)", Some("lib/index.js")),
            (
                "readFileSync(path.join(__dirname, '../package.json'))",
                Some("package.json"),
            ),
            (
                "try { readFileSync(path.join(__dirname, '../package.json')) } catch {}",
                None,
            ),
            ("path.join(__dirname, '..')", None),
            ("path.join(__dirname, name)", None),
            ("path.join(__dirname, 'words.json')", None),
            ("path.join(process.cwd(), 'data')", None),
            ("path.join(__dirname, '../node_modules/x')", None),
            // What a bundler follows, or what is not there.
            ("require('./loader')", None),
            ("require.resolve('./missing')", None),
            ("require(`../dist/${x}`)", None),
            ("require('../../' + name)", None),
            // A name that says nothing about whose file it is.
            ("const mod = ext.slice(1); require(mod).__express", None),
            ("require('./' && name)", None),
            ("require.resolve('pkg/loader')", None),
            // Another function that happens to have the name.
            ("((require) => require('./' + name))(load)", None),
            ("path.resolve('./loader.js')", None),
        ] {
            let looks = looks(&package, &package.join("lib/index.js"), source).unwrap();
            assert_eq!(looks.own_file.as_deref(), expected, "{source}");
        }
    }
}
