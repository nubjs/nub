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
//! Also `require.resolve("plugin")` or `import.meta.resolve("fonts/a.woff")`: what comes
//! back is where another package is, so that one has to be somewhere. A package that asks
//! ships as files, with what it depends on. For the project's own code, which can't, the
//! package it asks for does.
//!
//! Asked of the modules that reached the output, after the bundle is made: see
//! `NativeAddons::plan_survivors`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, BindingPattern, CallExpression, Expression, ExpressionStatement, ImportDeclaration,
    NewExpression, ObjectProperty, PropertyKey, TryStatement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::SymbolId;
use oxc_span::{GetSpan, SourceType};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, PluginContextResolveOptions, SharedTransformPluginContext,
};
use rolldown_common::{ImportKind, ModuleType};
use rolldown_utils::url::clean_url;
use string_wizard::{Hires, MagicString, SourceMapOptions};

use super::absent::{installed, owning_package};
use super::bundle::{
    canonicalize, line_col, node_classifies_as_commonjs, slash_path, snippet, static_specifier,
};
use super::closure::{is_bare, package_of};
use super::handed_require::Handed;
use super::known_imports::{Makers, OWN_REQUIRE, computes_a_name, hands_on_require};
use super::own_path::{Around, Known, Names};
use super::parsed::Parsed;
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
    /// The modules that look for a `package.json` other than their own, and whether it can be
    /// the one of another package. See [`Looks::manifest`].
    manifests: Mutex<BTreeMap<String, bool>>,
    /// Per module, where it asks for the path of an installed package.
    asks: Mutex<BTreeMap<String, Vec<Ask>>>,
}

impl OwnFiles {
    /// The packages whose modules in `shipped` look for files: name, real directory, why.
    pub fn among<'m>(
        &self,
        shipped: impl Iterator<Item = &'m str>,
    ) -> Vec<(String, PathBuf, Reason)> {
        let (Ok(found), Ok(builds), Ok(asks)) =
            (self.found.lock(), self.builds.lock(), self.asks.lock())
        else {
            return Vec::new();
        };
        let mut assets: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        shipped
            .filter_map(|module| {
                let file = found.get(module);
                // One in a function may never be reached, and the package then runs from
                // the bundle as it is.
                let mut asked = asks.get(module).into_iter().flatten();
                let asked = asked.find(|ask| ask.first && !ask.guarded);
                if file.is_none() && asked.is_none() && !builds.contains(module) {
                    return None;
                }
                let (name, root) = owning_package(module)?;
                let code = slash_path(Path::new(clean_url(module)).strip_prefix(&root).ok()?);
                let root = canonicalize(&root).ok()?;
                let reason = if let Some(file) = file {
                    let file = file.clone();
                    Reason::OwnFile { code, file }
                } else if let Some(asked) = asked {
                    let asked = asked.specifier.clone();
                    Reason::AsksWhere { code, asked }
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

    /// Each installed package whose path a module of the project's own in `shipped` asks for,
    /// as the module and the specifier it gives.
    pub fn asked_by_the_project<'m>(
        &self,
        shipped: impl Iterator<Item = &'m str>,
    ) -> Vec<(String, String)> {
        let Ok(asks) = self.asks.lock() else {
            return Vec::new();
        };
        shipped
            .filter(|module| owning_package(module).is_none())
            .flat_map(|module| {
                let asked = asks.get(module).into_iter().flatten();
                asked
                    .filter(|ask| !ask.guarded)
                    .map(|ask| (clean_url(module).to_string(), ask.specifier.clone()))
            })
            .collect()
    }

    /// Where the modules in `shipped` ask for the path of an installed package, and the
    /// bundle doesn't answer.
    pub fn open<'m>(&self, shipped: impl Iterator<Item = &'m str>) -> Vec<(String, Ask)> {
        let Ok(asks) = self.asks.lock() else {
            return Vec::new();
        };
        shipped
            .flat_map(|module| {
                let asked = asks.get(module).into_iter().flatten();
                asked
                    .filter(|ask| !ask.answered)
                    .map(|ask| (clean_url(module).to_string(), ask.clone()))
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
    pub fn seeks_a_manifest(&self, shipped: &BTreeSet<&str>) -> Option<SeeksManifest> {
        let manifests = self.manifests.lock().ok()?;
        let seekers = manifests.iter();
        let (module, maybe) = seekers
            .filter(|(module, _)| shipped.contains(module.as_str()))
            .min_by_key(|(_, maybe)| **maybe)?;
        Some(SeeksManifest {
            package: owning_package(module)?.0,
            maybe: *maybe,
        })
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
        ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        if !matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        ) {
            return Ok(None);
        }
        let package = owning_package(args.id);
        let module = Path::new(clean_url(args.id));
        let mut magic = MagicString::new(args.code);
        if let Some(handed) = Handed::find(clean_url(args.id), args.code) {
            let mut found = BTreeSet::new();
            for name in &handed.asked {
                let options = PluginContextResolveOptions {
                    import_kind: ImportKind::Require,
                    ..Default::default()
                };
                if let Ok(Ok(_)) = ctx.resolve(name, Some(args.id), Some(options)).await {
                    found.insert(name.clone());
                }
            }
            if handed.replaced || !found.is_empty() {
                handed.write(&found, &mut magic)?;
            }
        }
        if may_apply(args.code)
            && let Some(root) = package
                .as_ref()
                .map_or(module.parent(), |(_, root)| Some(root))
            && let Some(mut looks) = looks(root, module, args.code)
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
                manifests.extend(looks.manifest.map(|maybe| (id(), maybe)));
                for ask in &mut looks.asks {
                    let package = package_of(&ask.specifier);
                    ask.answered = ask.guarded && ask.unused && looks.loads.contains(package);
                }
                answer(&looks.asks, &mut magic);
            }
            if let Ok(mut asks) = self.asks.lock() {
                asks.insert(id(), looks.asks);
            }
        }
        Ok(magic.has_changed().then(|| {
            let map = magic.source_map(SourceMapOptions {
                hires: Hires::Boundary,
                include_content: true,
                source: args.id.to_string().into(),
            });
            HookTransformOutput {
                code: Some(magic.to_string()),
                map: HookTransformOutputMap::from(map),
                ..Default::default()
            }
        }))
    }
}

/// Have a lookup that only asks whether a package is there find one that the module goes on
/// to load.
///
/// `try { require.resolve("picomatch"); … } catch {}` fails in the bundle, which has the
/// package and no directory for it. Nothing uses the path, so any will do. One that the
/// module doesn't load by its name may not be in the program, and stays unfound.
fn answer(asks: &[Ask], magic: &mut MagicString<'_>) {
    for ask in asks.iter().filter(|ask| ask.answered) {
        magic.prepend_right(ask.argument, "\"node:module\"||");
    }
}

/// Whether `source`, a file of an installed package, asks for the path of another one.
pub fn asks_where(module: &Path, source: &str) -> bool {
    let Some((own, root)) = owning_package(&module.to_string_lossy()) else {
        return false;
    };
    may_ask_where(source)
        && looks(&root, module, source).is_some_and(|looks| {
            looks
                .asks
                .iter()
                .any(|ask| package_of(&ask.specifier) != own)
        })
}

/// Whether `source` loads another module by a name that can be anything, with `require` or
/// with `import()`.
pub fn loads_any_name(package: &Path, module: &Path, source: &str) -> bool {
    computes_a_name(source, &["require(", "import("])
        && looks(package, module, source).is_some_and(|looks| looks.by_name || looks.imports)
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
        || may_ask_where(code)
        || may_hide_an_import(code)
        || hands_on_require(code)
        || (code.contains("./") && is_among_the_given(code, "require"))
        || (code.contains("./") && (code.contains(".resolve(") || code.contains("createRequire")))
        || ["__dirname", "__filename", "import.meta", "package.json"]
            .iter()
            .any(|own| code.contains(own))
}

/// Whether `code` may have a `require.resolve("package")`.
fn may_ask_where(code: &str) -> bool {
    code.match_indices(".resolve(").any(|(at, call)| {
        let given = code[at + call.len()..].trim_start();
        let named = given.strip_prefix(['"', '\'', '`']);
        named.is_some_and(|name| name.starts_with(|c: char| c == '@' || c.is_alphanumeric()))
            && !code[..at].ends_with("Promise")
    })
}

/// Whether a call or a function in `code` has `name` in its parentheses.
pub(super) fn is_among_the_given(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(at, _)| {
        code[..at].trim_end().ends_with(['(', ','])
            && code[at + name.len()..].trim_start().starts_with([',', ')'])
    })
}

fn is_a_manifest(it: &Expression<'_>) -> bool {
    static_specifier(it).is_some_and(|text| text == "package.json")
}

fn speaks_of_installed_packages(code: &str) -> bool {
    let code = code.to_ascii_lowercase();
    code.contains("node_modules") || code.contains("nodemodules")
}

/// A package that looks for the program's `package.json` when it runs.
#[derive(Debug, Clone)]
pub struct SeeksManifest {
    pub package: String,
    /// It can be another package's that it looks for.
    pub maybe: bool,
}

/// What a module loads that the bundler leaves alone.
#[derive(Default)]
struct Looks {
    /// The first thing in its own package, relative to that.
    own_file: Option<String>,
    /// Something whose name can be anything.
    by_name: bool,
    /// The same with `import()`.
    imports: bool,
    /// A `package.json`, and not by a path from where the module is. `true` when it can be
    /// the one of another package: the module speaks of `node_modules` too, as TypeScript and
    /// `resolve` do, and doesn't search for the file by its name, as in
    /// `findUp("package.json")`.
    manifest: Option<bool>,
    asks: Vec<Ask>,
    /// The packages it loads by name, which the bundler follows.
    loads: BTreeSet<String>,
}

/// One call that asks for the path of an installed package.
#[derive(Debug, Clone)]
pub struct Ask {
    pub specifier: String,
    pub line: usize,
    /// As it is written.
    pub call: String,
    /// Where the specifier starts.
    argument: u32,
    /// In a `try` block.
    guarded: bool,
    /// Not in a function, so the module can't load without it.
    first: bool,
    /// A statement of its own.
    unused: bool,
    /// The bundle says yes to it.
    answered: bool,
}

fn looks(package: &Path, module: &Path, source: &str) -> Option<Looks> {
    let parsed = Parsed::read(module, source)?;
    let (program, scoping) = (parsed.program(), parsed.names());
    let path = module.to_str()?;
    let commonjs = node_classifies_as_commonjs(path, ModuleSyntax::of(program), false);
    let mut makers = Makers::imported(program, scoping, commonjs);
    if source.contains("createRequire") {
        makers.read_places(program, path);
    }
    makers.visit_program(program);
    let names = |calls| {
        let around = Around {
            commonjs: makers.commonjs,
            calls,
            ..Around::default()
        };
        Names::read(program, module, scoping, around)
    };
    let mut calls = Calls {
        makers: &makers,
        names: names(false),
        module,
        package,
        only_loads: false,
        source,
        hidden: BTreeSet::new(),
        trying: 0,
        within: 0,
        at_once: BTreeSet::new(),
        placed: 0,
        looks: Looks::default(),
    };
    calls.visit_program(program);
    // The name can be a parameter: `const load = (name) => require(name)`, with
    // `load("./rules/" + rule)` elsewhere in the module.
    if calls.looks.by_name && calls.looks.own_file.is_none() {
        calls.names = names(true);
        calls.only_loads = true;
        calls.visit_program(program);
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
    source: &'p str,
    /// The functions that [`may_hide_an_import`] speaks of.
    hidden: BTreeSet<SymbolId>,
    /// How many `try` blocks the walk is in.
    trying: usize,
    /// How many functions the walk is in that wait to be called.
    within: usize,
    /// Where those start that don't.
    at_once: BTreeSet<u32>,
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

    /// Whether `callee` is `require.resolve` or `import.meta.resolve`.
    fn resolves(&self, callee: &Expression<'_>) -> bool {
        !self.only_loads
            && matches!(callee.get_inner_expression(),
            Expression::StaticMemberExpression(member) if member.property.name == "resolve"
                && (self.makers.is_require(&member.object)
                    || matches!(&member.object, Expression::MetaProperty(meta) if meta.meta.name == "import")))
    }

    fn ask(&self, call: &CallExpression<'_>, unused: bool) -> Option<Ask> {
        // A second argument names another place to look from.
        let [argument] = call.arguments.as_slice() else {
            return None;
        };
        let argument = argument.as_expression()?;
        let specifier = static_specifier(argument).filter(|name| is_bare(name))?;
        let module = self.module.to_string_lossy();
        (self.resolves(&call.callee)
            && !nub_phantom_core::builtins::is_builtin(&specifier)
            && installed(&module, package_of(&specifier)))
        .then(|| Ask {
            specifier,
            line: line_col(self.source, call.span.start as usize).0,
            call: snippet(
                self.source,
                call.span.start as usize,
                call.span.end as usize,
            )
            .replace(OWN_REQUIRE, "require"),
            argument: argument.span().start,
            guarded: self.trying > 0,
            first: self.within == 0,
            unused,
            answered: false,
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
        let resolves = self.resolves(callee);
        let name = static_specifier(argument);
        let fixed = name.is_some();
        if let Some(name) = name.filter(|name| is_bare(name) && makers.is_require(callee)) {
            self.looks.loads.insert(package_of(&name).to_string());
        }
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

    /// Whether what is in `kind` runs later than its module.
    fn waits(&self, kind: AstKind<'_>) -> bool {
        match kind {
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                !self.at_once.contains(&kind.span().start)
            }
            _ => false,
        }
    }
}

impl<'a> Visit<'a> for Calls<'_, '_, '_> {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let package = package_of(&it.source.value).to_string();
        self.looks.loads.insert(package);
    }

    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.only_loads {
            return walk::walk_expression(self, it);
        }
        if let Expression::ImportExpression(import) = it {
            if let Some(name) = static_specifier(&import.source) {
                self.looks.loads.insert(package_of(&name).to_string());
            } else {
                let mut known = self.names.of(&import.source).into_iter();
                self.looks.imports |= !known.any(|it| it.is_placed() || it.is_relative());
            }
        }
        let mut placed = false;
        if !matches!(it, Expression::Identifier(_)) {
            for known in self.names.of(it).iter().filter(|known| known.is_placed()) {
                self.look(known, false);
                placed = true;
            }
        }
        if self.placed == 0 && is_a_manifest(it) {
            let source = self.source;
            let maybe = || speaks_of_installed_packages(source);
            self.looks.manifest.get_or_insert_with(maybe);
        }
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

    fn enter_node(&mut self, kind: AstKind<'a>) {
        self.within += usize::from(self.waits(kind));
    }

    fn leave_node(&mut self, kind: AstKind<'a>) {
        self.within -= usize::from(self.waits(kind));
    }

    /// A package that webpack bundled keeps each module in a function, by its path.
    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if matches!(&it.key, PropertyKey::StringLiteral(key) if key.value.starts_with("./")) {
            self.at_once.extend(starts_a_function(&it.value));
        }
        walk::walk_object_property(self, it);
    }

    fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
        if let Expression::CallExpression(call) = &it.expression
            && let Some(ask) = self.ask(call, true)
        {
            self.looks.asks.push(ask);
            return;
        }
        walk::walk_expression_statement(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.at_once.extend(called_on_the_spot(it));
        self.looks.asks.extend(self.ask(it, false));
        self.call(&it.callee, &it.arguments);
        let first = it.arguments.first().and_then(Argument::as_expression);
        if self.placed == 0 && first.is_some_and(is_a_manifest) {
            self.looks.manifest = Some(false);
        }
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

/// Where the function starts that `call` makes and calls: `(function () {})()`, or with
/// `.call(this)`.
pub fn called_on_the_spot(call: &CallExpression<'_>) -> Option<u32> {
    match call.callee.get_inner_expression() {
        Expression::StaticMemberExpression(member)
            if matches!(member.property.name.as_str(), "call" | "apply") =>
        {
            starts_a_function(&member.object)
        }
        callee => starts_a_function(callee),
    }
}

fn starts_a_function(expression: &Expression<'_>) -> Option<u32> {
    match expression.get_inner_expression() {
        Expression::FunctionExpression(function) => Some(function.span.start),
        Expression::ArrowFunctionExpression(function) => Some(function.span.start),
        _ => None,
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
            ("findUp('package.json', { cwd })", Some(false)),
            (
                "name === 'node_modules'; findUp('package.json', { cwd })",
                Some(false),
            ),
            ("for (;;) read(path.join(dir, 'package.json'))", Some(false)),
            (
                "read(path.join(dir, 'node_modules', name, 'package.json'))",
                Some(true),
            ),
            ("read(path.join(__dirname, '..', 'package.json'))", None),
            ("require('../package.json')", None),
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
