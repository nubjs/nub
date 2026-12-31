//! Packages that look for files of their own by a path the bundler can't follow.
//!
//! `require("./rules/" + name)` where [`super::known_imports`] can't tell the files,
//! `require.resolve("./loader")`, or `readFileSync(join(__dirname, "words.json"))`. Under
//! Node the file is beside the module that asks, and a bundle has nothing there. So the
//! package ships as files, where the path leads to what it does under Node.
//!
//! Also `require("./parts")` in a function that is given its `require`, as in a UMD file.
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
    Argument, BindingPattern, CallExpression, Expression, NewExpression, TryStatement,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::SymbolId;
use oxc_span::SourceType;
use rolldown::plugin::{
    HookTransformArgs, HookTransformReturn, HookUsage, Plugin, SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::absent::owning_package;
use super::bundle::{canonicalize, slash_path, static_specifier};
use super::known_imports::{Makers, computes_a_name, hands_on_require};
use super::own_path::{Around, Known, Names};
use super::scope;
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
    /// The modules that look for a `package.json` other than their own.
    manifests: Mutex<BTreeSet<String>>,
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

    /// A file that lies beside one of the entry package's modules in `shipped` and is not
    /// one of them, when that module holds its name and asks where it is itself. Which of
    /// its strings it adds to that place can take more than reading the module: TypeScript
    /// picks the libraries it loads from a table.
    ///
    /// Only for `package`, the one that holds the program's entry. In any other this is too
    /// little to go by, and there it costs the bundle a package.
    pub fn named_beside(shipped: &BTreeSet<String>, package: &Path) -> Option<Reason> {
        let own = shipped
            .iter()
            .map(|id| Path::new(clean_url(id)))
            .filter(|module| module.starts_with(package));
        for module in own {
            let source = std::fs::read_to_string(module).unwrap_or_default();
            let asks = ["__dirname", "__filename", "import.meta"];
            if !asks.iter().any(|own| source.contains(own)) {
                continue;
            }
            let mut names: Vec<String> = std::fs::read_dir(module.parent()?)
                .ok()?
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .filter(|entry| !shipped.contains(&*entry.path().to_string_lossy()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name != "package.json" && source.contains(name.as_str()))
                .collect();
            names.sort();
            let named = names
                .into_iter()
                .find(|name| holds_as_a_value(module, &source, name));
            if let Some(name) = named {
                let within = |path: &Path| path.strip_prefix(package).ok().map(slash_path);
                return Some(Reason::OwnFile {
                    code: within(module)?,
                    file: within(&module.with_file_name(name))?,
                });
            }
        }
        None
    }

    /// A package with a module in `shipped` that looks for a `package.json` other than its
    /// own.
    pub fn seeks_a_manifest(&self, shipped: &BTreeSet<&str>) -> Option<String> {
        let manifests = self.manifests.lock().ok()?;
        let seeker = manifests
            .iter()
            .find(|module| shipped.contains(module.as_str()))?;
        Some(owning_package(seeker)?.0)
    }

    /// Whether a module in `shipped` loads another by a name that can be anything.
    pub fn loads_by_name<'m>(&self, mut shipped: impl Iterator<Item = &'m str>) -> bool {
        let by_name = self.by_name.lock();
        by_name.is_ok_and(|by_name| shipped.any(|module| by_name.contains(module)))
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
            && let package = owning_package(args.id)
            && let module = Path::new(clean_url(args.id))
            && let Some(root) = package
                .as_ref()
                .map_or(module.parent(), |(_, root)| Some(root))
            && let Some(looks) = looks(root, module, args.code)
            && let (Ok(mut found), Ok(mut by_name), Ok(mut builds), Ok(mut manifests)) = (
                self.found.lock(),
                self.by_name.lock(),
                self.builds.lock(),
                self.manifests.lock(),
            )
        {
            let id = || args.id.to_string();
            by_name.extend(looks.by_name.then(id));
            // The program's own files are for [`super::own_folder`] to find.
            if package.is_some() {
                found.extend(looks.own_file.map(|file| (id(), file)));
                builds.extend(builds_a_path(args.code).then(id));
                manifests.extend(looks.manifest.then(id));
            }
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

/// Whether `code` may make a function that imports what it is given out of a string, as
/// `new Function("name", "return import(name)")` does. It is written to keep the `import()`
/// away from a compiler to CommonJS, and it is kept from the bundler too.
pub fn may_hide_an_import(code: &str) -> bool {
    code.contains("Function(") && code.contains("return import(")
}

/// The cheap reject: most modules hold none of these, and this pass parses.
fn may_apply(code: &str) -> bool {
    computes_a_name(code, &["require("])
        || may_hide_an_import(code)
        || hands_on_require(code)
        || (code.contains("./") && is_among_the_given(code, "require"))
        || (code.contains("./") && (code.contains(".resolve(") || code.contains("createRequire")))
        || ["__dirname", "__filename", "import.meta", "package.json"]
            .iter()
            .any(|own| code.contains(own))
}

/// Whether a call or a function in `code` has `name` in its parentheses.
fn is_among_the_given(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(at, _)| {
        code[..at].trim_end().ends_with(['(', ','])
            && code[at + name.len()..].trim_start().starts_with([',', ')'])
    })
}

/// What a module loads that the bundler leaves alone.
#[derive(Default)]
struct Looks {
    /// The first thing in its own package, relative to that.
    own_file: Option<String>,
    /// Something whose name can be anything.
    by_name: bool,
    /// A `package.json`, and not by a path from where the module is.
    manifest: bool,
}

fn looks(package: &Path, module: &Path, source: &str) -> Option<Looks> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = scope::names(&parsed.program);
    let mut makers = Makers::imported(&parsed.program, semantic.scoping(), module.to_str()?);
    makers.visit_program(&parsed.program);
    let names = |calls| {
        let around = Around {
            commonjs: makers.commonjs,
            calls,
            ..Around::default()
        };
        Names::read(&parsed.program, module, semantic.scoping(), around)
    };
    let mut calls = Calls {
        makers: &makers,
        names: names(false),
        module,
        package,
        only_loads: false,
        hidden: BTreeSet::new(),
        trying: 0,
        placed: 0,
        looks: Looks::default(),
    };
    calls.visit_program(&parsed.program);
    // The name can be a parameter: `const load = (name) => require(name)`, with
    // `load("./rules/" + rule)` elsewhere in the module.
    if calls.looks.by_name && calls.looks.own_file.is_none() {
        calls.names = names(true);
        calls.only_loads = true;
        calls.visit_program(&parsed.program);
    }
    Some(calls.looks)
}

struct Calls<'p, 'm, 's> {
    makers: &'m Makers<'s>,
    names: Names<'m, 's>,
    module: &'p Path,
    package: &'p Path,
    /// Whether only what `require` itself gets counts. A function that resolves the name it
    /// is given does so for its caller, and mostly tries `./name` as one of several places.
    only_loads: bool,
    /// The functions that [`may_hide_an_import`] speaks of.
    hidden: BTreeSet<SymbolId>,
    /// How many `try` blocks the walk is in.
    trying: usize,
    /// How many paths from where the module is the walk is in.
    placed: usize,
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
            // `import.meta.url + x` is another name than the module's, and leads nowhere.
            None => known
                .split()
                .filter(|(folder, name)| folder.join(name) != self.module)?,
        };
        let within = folder.strip_prefix(self.package).ok()?;
        let around = |path: &Path| self.module.starts_with(path);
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
    fn beside(&self, name: &Known) -> Option<Known> {
        name.is_relative().then(|| {
            Known::place(self.module.parent().unwrap_or(self.package))
                .then_text("/")
                .then(name)
        })
    }

    fn call(&mut self, callee: &Expression<'_>, arguments: &[Argument<'_>]) {
        let Some(argument) = arguments.first().and_then(Argument::as_expression) else {
            return;
        };
        let makers = self.makers;
        let known = self.names.of(argument);
        let hidden = matches!(callee.get_inner_expression(), Expression::Identifier(id)
            if makers.symbol(id).is_some_and(|symbol| self.hidden.contains(&symbol)));
        let resolves = !self.only_loads
            && matches!(callee.get_inner_expression(),
            Expression::StaticMemberExpression(member) if member.property.name == "resolve"
                && (makers.is_require(&member.object)
                    || matches!(&member.object, Expression::MetaProperty(meta) if meta.meta.name == "import")));
        let fixed = static_specifier(argument).is_some();
        let requires = !fixed && makers.is_require(callee);
        let given = fixed && makers.is_given_require(callee);
        if arguments.len() == 1 && (resolves || requires || given || hidden) {
            let own = known
                .into_iter()
                .filter_map(|known| match known.is_placed() {
                    true => Some(known),
                    false => self.beside(&known),
                });
            let own: Vec<_> = own.collect();
            self.looks.by_name |= requires && own.is_empty();
            for own in own {
                self.look(&own, true);
            }
            return;
        }
        if self.only_loads {
            return;
        }
        for path in known.iter().filter_map(Known::path) {
            let own = match self.names.called(callee) {
                Some("fork" | "Worker") => path == self.module,
                Some("readdir" | "readdirSync" | "opendir" | "opendirSync") => {
                    self.module.starts_with(&path) && path.starts_with(self.package)
                }
                _ => false,
            };
            if own && let Ok(within) = path.strip_prefix(self.package) {
                let all = if path == self.module { "" } else { "*" };
                let file = slash_path(&within.join(all));
                self.looks.own_file.get_or_insert(file);
            }
        }
    }
}

impl<'a> Visit<'a> for Calls<'_, '_, '_> {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.only_loads {
            return walk::walk_expression(self, it);
        }
        let mut placed = false;
        if !matches!(it, Expression::Identifier(_)) {
            for known in self.names.of(it).iter().filter(|known| known.is_placed()) {
                self.look(known, false);
                placed = true;
            }
        }
        self.looks.manifest |=
            self.placed == 0 && static_specifier(it).is_some_and(|text| text == "package.json");
        self.placed += usize::from(placed);
        walk::walk_expression(self, it);
        self.placed -= usize::from(placed);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        let made = match &it.init {
            Some(Expression::NewExpression(made)) => Some((&made.callee, &made.arguments)),
            Some(Expression::CallExpression(made)) => Some((&made.callee, &made.arguments)),
            _ => None,
        };
        if let Some((Expression::Identifier(maker), arguments)) = made
            && maker.name == "Function"
            && let Some(body) = arguments.last().and_then(Argument::as_expression)
            && static_specifier(body).is_some_and(|body| body.contains("return import("))
            && let BindingPattern::BindingIdentifier(name) = &it.id
        {
            self.hidden.extend(name.symbol_id.get());
        }
        walk::walk_variable_declarator(self, it);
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
    fn a_manifest_is_the_packages_own_when_the_path_starts_from_the_module() {
        let package = Path::new("/packages/dep");
        for (source, seeks) in [
            ("findUp('package.json', { cwd })", true),
            ("for (;;) read(path.join(dir, 'package.json'))", true),
            ("read(path.join(__dirname, '..', 'package.json'))", false),
            ("require('../package.json')", false),
        ] {
            let looks = looks(package, &package.join("lib/index.js"), source).unwrap();
            assert_eq!(looks.manifest, seeks, "{source}");
        }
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
                "const load = get(); function get() { return require; } load('./' + name)",
                Some("lib/*"),
            ),
            (
                "const get = () => require; get()('./' + name)",
                Some("lib/*"),
            ),
            (
                "let get = () => require; get = other; get()('./' + name)",
                None,
            ),
            (
                "const { l } = lists; load('./l' + l); function load(name) { return require(name); }",
                Some("lib/l*"),
            ),
            (
                "const load = (ok, name) => { let at; try { at = require.resolve(`${name}.cjs`); }\n\
                 catch { at = name; } return require(at); }; load(true, `../rules/${x}`)",
                Some("rules/*"),
            ),
            (
                "const load = (name) => require(name); load(x); other('../rules/' + x)",
                None,
            ),
            (
                "const load = (name) => require(find(name)); find('../rules/' + x);\n\
                 function find(name) { return cache[name] || require.resolve(name); }",
                None,
            ),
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
            (
                "readFileSync(new URL('w%6Frds.json', new URL('../data/.', import.meta.url)))",
                Some("data/words.json"),
            ),
            ("path.join(__dirname, '/../data')", Some("data")),
            // Under another name.
            (
                "import { join as j, dirname as d } from 'path';\n\
                 import { fileURLToPath as f } from 'url';\n\
                 readFileSync(j(d(f(import.meta.url)), '../data/words.json'))",
                Some("data/words.json"),
            ),
            (
                "const { resolve: re } = require('path'); re(__dirname, '../data')",
                Some("data"),
            ),
            (
                "const j = require('path').join; j(__dirname, '../data')",
                Some("data"),
            ),
            // Any of the values it can have.
            (
                "path.join(__dirname, dev ? 'missing' : '../data')",
                Some("data"),
            ),
            (
                "let at = 'missing'; if (built) at = '../data'; path.join(__dirname, at)",
                Some("data"),
            ),
            ("let at = __dirname; at += '/../data';", None),
            (
                "let at = __dirname; at += '/../data'; readFileSync(at + '/words.json')",
                Some("data/words.json"),
            ),
            (
                "function start() { at = root; }\n\
                 const root = path.dirname(__dirname);\n\
                 readFileSync(at + '/data/words.json'); var at;",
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
            ("let at = __filename; at = at.slice(5); at + name", None),
            ("path.join(__dirname, 'words.json')", None),
            ("path.join(process.cwd(), 'data')", None),
            ("path.resolve(__dirname, '/', '../data')", None),
            ("path.join(__dirname, '../node_modules/x')", None),
            (
                "(function (make) { make(require, exports); })(\
                 function (require, exports) { exports.load = require('./loader'); });",
                Some("lib/loader.js"),
            ),
            ("define(function (require) { require('./missing'); })", None),
            ("define(function (require) { require('loader'); })", None),
            // Through a function made from a string.
            (
                "const load = new Function('name', 'return import(name)'); load('./loader.js')",
                Some("lib/loader.js"),
            ),
            (
                "const load = new Function('n', 'return n'); load('./loader.js')",
                None,
            ),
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
