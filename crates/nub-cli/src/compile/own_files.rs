//! Packages that load files of their own by a path the bundler can't follow.
//!
//! `require("./rules/" + name)` where [`super::known_imports`] can't tell the files, or
//! `require.resolve("./loader")`. Node looks beside the module that asks, and a bundle has
//! nothing there. So the package ships as files, where the path leads to what it does
//! under Node.
//!
//! Only a path that says it is the package's own counts: it starts with `./` or `../`, in
//! the call or in the variable the call uses, and leads to something the package ships.
//! A name that can be anything is mostly a plugin loader the program never uses, such as
//! the one Express has for view engines. It is noted all the same, for a package that lists
//! what it could load that way: see `NativeAddons::picked_by_name`.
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
    VariableDeclarator,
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
use super::bundle::{slash_path, static_specifier};
use super::known_imports::{Makers, computes_a_name, flatten, hands_on_require};
use super::unbundlable::Reason;

/// Behind every plugin that turns such a call into something the bundler follows, so
/// that what this sees is what is left.
#[derive(Debug, Default)]
pub struct OwnFiles {
    /// Per module, what it looks for, relative to its package.
    found: Mutex<BTreeMap<String, String>>,
    /// The modules that `require` a name their source doesn't tell.
    by_name: Mutex<BTreeSet<String>>,
}

impl OwnFiles {
    /// The packages whose modules in `shipped` look for files: name, real directory, why.
    pub fn among<'m>(
        &self,
        shipped: impl Iterator<Item = &'m str>,
    ) -> Vec<(String, PathBuf, Reason)> {
        let Ok(found) = self.found.lock() else {
            return Vec::new();
        };
        shipped
            .filter_map(|module| {
                let file = found.get(module)?;
                let (name, root) = owning_package(module)?;
                let code = Path::new(clean_url(module)).strip_prefix(&root).ok()?;
                let reason = Reason::OwnFile {
                    code: slash_path(code),
                    file: file.clone(),
                };
                Some((name, std::fs::canonicalize(&root).ok()?, reason))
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
            && let (Ok(mut found), Ok(mut by_name)) = (self.found.lock(), self.by_name.lock())
        {
            found.extend(looks.own_file.map(|file| (args.id.to_string(), file)));
            by_name.extend(looks.by_name.then(|| args.id.to_string()));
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
    let mut starts = Starts {
        makers: &makers,
        held: BTreeMap::new(),
    };
    starts.visit_program(&parsed.program);
    let mut calls = Calls {
        starts,
        package,
        dir: module.parent()?,
        looks: Looks::default(),
    };
    calls.visit_program(&parsed.program);
    Some(calls.looks)
}

/// The fixed text a name starts with, and whether that is all of it.
type Start = (String, bool);

/// The variables that hold the start of a relative name.
struct Starts<'m, 's> {
    makers: &'m Makers<'s>,
    held: BTreeMap<SymbolId, Start>,
}

impl Starts<'_, '_> {
    fn of(&self, expr: &Expression<'_>) -> Option<Start> {
        match expr.get_inner_expression() {
            Expression::Identifier(id) => self.held.get(&self.makers.symbol(id)?).cloned(),
            Expression::ConditionalExpression(either) => self
                .of(&either.consequent)
                .or_else(|| self.of(&either.alternate)),
            Expression::LogicalExpression(either) => {
                self.of(&either.left).or_else(|| self.of(&either.right))
            }
            expr => {
                let mut text = vec![String::new()];
                flatten(expr, &mut text, 32)?;
                let whole = text.len() == 1;
                let start = text.swap_remove(0);
                (start.starts_with("./") || start.starts_with("../")).then_some((start, whole))
            }
        }
    }

    fn hold(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>) {
        if let Some(symbol) = symbol
            && let Some(start) = self.of(value)
        {
            self.held.entry(symbol).or_insert(start);
        }
    }
}

impl<'a> Visit<'a> for Starts<'_, '_> {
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
    starts: Starts<'m, 's>,
    package: &'p Path,
    dir: &'p Path,
    looks: Looks,
}

/// What one call loads or looks up without the bundler following it.
enum Asks {
    Relative(Start),
    AnyName,
}

impl Calls<'_, '_, '_> {
    fn asks_for(&self, call: &CallExpression<'_>) -> Option<Asks> {
        let [argument] = call.arguments.as_slice() else {
            return None;
        };
        let name = Argument::as_expression(argument)?;
        let makers = self.starts.makers;
        let start = || self.starts.of(name).map(Asks::Relative);
        match call.callee.get_inner_expression() {
            Expression::StaticMemberExpression(member) if member.property.name == "resolve" => {
                let resolves = matches!(&member.object, Expression::MetaProperty(meta) if meta.meta.name == "import")
                    || makers.is_require(&member.object);
                resolves.then(start).flatten()
            }
            callee => (static_specifier(name).is_none() && makers.is_require(callee))
                .then(|| start().unwrap_or(Asks::AnyName)),
        }
    }

    /// What `start` leads to, when the package ships it.
    fn shipped(&self, (text, whole): Start) -> Option<String> {
        let (folder, name) = text.rsplit_once('/')?;
        let folder = normalize(&self.dir.join(folder));
        let within = folder.strip_prefix(self.package).ok()?;
        if within
            .components()
            .any(|part| part.as_os_str() == "node_modules")
        {
            return None;
        }
        let names: BTreeSet<String> = std::fs::read_dir(&folder)
            .ok()?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        let found = if whole {
            ["", ".js", ".json", ".cjs", ".mjs", ".node"]
                .iter()
                .map(|ending| format!("{name}{ending}"))
                .find(|name| names.contains(name))?
        } else {
            names.iter().find(|entry| entry.starts_with(name))?;
            format!("{name}*")
        };
        Some(slash_path(&within.join(found)))
    }
}

impl<'a> Visit<'a> for Calls<'_, '_, '_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        match self.asks_for(call) {
            Some(Asks::Relative(start)) if self.looks.own_file.is_none() => {
                self.looks.own_file = self.shipped(start);
            }
            Some(Asks::AnyName) => self.looks.by_name = true,
            _ => {}
        }
        walk::walk_call_expression(self, call);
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
        let package = std::fs::canonicalize(dir.path()).unwrap();
        for file in ["lib/index.js", "lib/loader.js", "rules/semi.js"] {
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
