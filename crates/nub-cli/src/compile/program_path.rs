//! Keep "is this file the program?" true for the entry and false for every other module.
//!
//! An ES module asks by comparing its own location with `process.argv[1]`, in as many
//! spellings as there are programs: `import.meta.url === pathToFileURL(process.argv[1]).href`,
//! `fileURLToPath(import.meta.url) === realpathSync(process.argv[1])`, or a helper that is
//! handed `import.meta.url`. Bundling breaks both answers, and neither says so:
//!
//! - In a single executable `argv[1]` is the executable, while a chunk's location is a
//!   virtual path. The entry's check fails, so the program does nothing and exits 0.
//! - In the extracted shape `argv[1]` is the entry's chunk, and every module in that chunk
//!   reports the chunk's location. A bundled CLI's check passes, so it runs beside the
//!   program that imported it.
//!
//! So the location a module asks with is corrected at run time, only in those two cases:
//! the entry is the program, whichever chunk holds it, and another module in the program's
//! chunk is a file of its own beside it. The comparison is left alone, whatever its
//! spelling. `import.meta.dirname` and `__dirname` keep the chunk's directory, and so does
//! an `import.meta.url` that something is resolved against, because that is where shipped
//! files and workers are.
//!
//! `require.main === module` and `import.meta.main` need no path and are settled in
//! [`super::bundle`].

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, CallExpression, Expression, IdentifierReference, MetaProperty, NewExpression,
    ObjectProperty, StaticMemberExpression, UnaryExpression, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, Semantic};
use oxc_span::{GetSpan, SourceType, Span};
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookResolveIdArgs, HookResolveIdOutput,
    HookResolveIdReturn, HookTransformArgs, HookTransformOutput, HookTransformOutputMap,
    HookTransformReturn, HookUsage, Plugin, PluginContext, SharedLoadPluginContext,
    SharedTransformPluginContext,
};
use rolldown_common::ModuleType;
use rolldown_utils::url::clean_url;

use super::bundle::{
    SourceEdit, apply_source_inserts, node_classifies_as_commonjs, splice_point, take,
};
use super::own_path::called;
use super::scope;

/// What a module is to the program, which decides the location it asks with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Entry,
    Module,
    /// A worker or a forked module, whose `argv[1]` is its own chunk, and Nub's runtime.
    Exempt,
}

pub trait Roles: std::fmt::Debug + Send + Sync {
    fn role(&self, id: &str) -> Role;
}

#[derive(Debug)]
pub struct ProgramPath<R> {
    pub roles: Arc<R>,
    /// The file the extracted shape starts, which only imports the entry's chunk when a
    /// worker loads the entry too.
    pub started: String,
}

const ID: &str = "\0nub-program-path";

/// `name` is the module's own file name, and `started` is [`ProgramPath::started`] for the
/// entry and absent for any other module.
const SOURCE: &str = r#"const { getBuiltin } = process[Symbol.for("nub.compile.bootstrap")];
const { fileURLToPath, pathToFileURL } = getBuiltin("node:url");
const { basename, dirname, join } = getBuiltin("node:path");
export const path = (file, name, started) => {
  const program = process.argv[1];
  if (started && program === process.execPath) return program;
  // Node 18 has no `import.meta.filename`.
  if (file === undefined) return file;
  if (started) return program === join(dirname(file), started) ? program : file;
  if (file !== program) return file;
  return join(dirname(file), basename(file) === name ? `_${name}` : name);
};
export const url = (href, name, started) => {
  const file = fileURLToPath(href);
  const own = path(file, name, started);
  return own === file ? href : pathToFileURL(own).href;
};
export const meta = (own, name, started) => ({
  __proto__: null,
  ...own,
  filename: path(own.filename, name, started),
  url: url(own.url, name, started),
});
"#;

impl<R: Roles + 'static> Plugin for ProgramPath<R> {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:program-path")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::ResolveId | HookUsage::Load | HookUsage::Transform
    }

    fn resolve_id(
        &self,
        _ctx: &PluginContext,
        args: &HookResolveIdArgs<'_>,
    ) -> impl std::future::Future<Output = HookResolveIdReturn> + Send {
        let ours = args.specifier == ID;
        async move { Ok(ours.then(|| HookResolveIdOutput::from_id(ID))) }
    }

    fn load(
        &self,
        _ctx: SharedLoadPluginContext,
        args: &HookLoadArgs<'_>,
    ) -> impl std::future::Future<Output = HookLoadReturn> + Send {
        let ours = args.id == ID;
        async move {
            Ok(ours.then(|| HookLoadOutput {
                code: SOURCE.into(),
                module_type: Some(ModuleType::Js),
                ..Default::default()
            }))
        }
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let script = matches!(
            args.module_type,
            ModuleType::Js | ModuleType::Jsx | ModuleType::Ts | ModuleType::Tsx
        ) && !args.id.starts_with('\0');
        let code = script
            .then(|| {
                let role = self.roles.role(args.id);
                own_location(clean_url(args.id), args.code, role, &self.started)
            })
            .flatten();
        async move {
            Ok(code.map(|code| HookTransformOutput {
                code: Some(code),
                // Nothing moves to another line.
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
        }
    }
}

/// The source with its location corrected wherever it can be compared with the
/// program's, or `None` when it never asks.
fn own_location(path: &str, source: &str, role: Role, started: &str) -> Option<String> {
    let names_program = names_the_program(source);
    if role == Role::Exempt
        || !(source.contains("import.meta") || names_program && source.contains("__filename"))
    {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked || !parsed.diagnostics.is_empty() {
        return None;
    }
    let names = names_program.then(|| scope::names(&parsed.program));
    let mut scan = Scan {
        names_program,
        scoping: names.as_ref().map(|names| names.scoping()),
        ..Scan::default()
    };
    scan.visit_program(&parsed.program);
    // `__filename` is the location of a CommonJS file.
    if !scan.module {
        let filenames = std::mem::take(&mut scan.filenames);
        scan.asks
            .extend(filenames.into_iter().map(|span| (span, "path")));
    }
    // The declaration below calls `require`, and an `import` in its place would make an ES
    // module of the file.
    let own_require = |names: &Semantic<'_>| scope::declares_one_of(names.scoping(), &["require"]);
    if scan.asks.is_empty() || (!scan.module && names.as_ref().is_some_and(own_require)) {
        return None;
    }

    let name = Path::new(path).file_name()?.to_string_lossy();
    let mut about = serde_json::to_string(&name).ok()?;
    if role == Role::Entry {
        about = format!("{about}, {}", serde_json::to_string(started).ok()?);
    }
    let mut used = std::collections::BTreeSet::new();
    let mut edits: Vec<SourceEdit> = Vec::new();
    for (span, export) in scan.asks {
        used.insert(export);
        let (start, end) = (span.start as usize, span.end as usize);
        edits.push(SourceEdit {
            at: start,
            replacing: end - start,
            text: format!("__nub_own_{export}__({}, {about})", &source[start..end]),
        });
    }
    let used: Vec<_> = used
        .into_iter()
        .map(|export| (export, format!("__nub_own_{export}__")))
        .collect();
    let used: Vec<_> = used
        .iter()
        .map(|(name, own)| (*name, own.as_str()))
        .collect();
    let mut declaration = take(ID, &used, scan.module);
    // `require.main.filename === __filename` has to compare like with like.
    if !scan.module
        && role == Role::Entry
        && node_classifies_as_commonjs(path, ModuleSyntax::of(&parsed.program), false)
    {
        declaration.push_str(&format!(
            "module.filename = __nub_own_path__(__filename, {about});"
        ));
    }
    edits.push(SourceEdit::insert(
        splice_point(&parsed.program, source),
        declaration,
    ));
    Some(apply_source_inserts(source, edits))
}

/// Whether a module reads the program's path itself.
pub(super) fn names_the_program(source: &str) -> bool {
    source.contains("argv")
        && [
            "argv[1]",
            "argv?.[1]",
            "argv.at(1)",
            "] = process.argv",
            "]=process.argv",
        ]
        .iter()
        .any(|spelling| source.contains(spelling))
}

/// Functions that make a path of a location, or open it. A location handed to any other
/// function is one asked about: `isMain(import.meta.url)`.
fn takes_a_location(name: &str) -> bool {
    matches!(
        name,
        "fileURLToPath"
            | "basename"
            | "dirname"
            | "extname"
            | "join"
            | "normalize"
            | "parse"
            | "relative"
            | "resolve"
            | "createRequire"
            | "register"
            | "fork"
            | "log"
    ) || name.starts_with("read")
}

fn is_import_meta(it: &MetaProperty<'_>) -> bool {
    it.meta.name == "import" && it.property.name == "meta"
}

/// `import.meta.<name>`.
pub(super) fn own_member<'a>(expression: &'a Expression<'_>) -> Option<(&'a str, Span)> {
    let Expression::StaticMemberExpression(member) = expression.get_inner_expression() else {
        return None;
    };
    matches!(&member.object, Expression::MetaProperty(it) if is_import_meta(it))
        .then(|| (member.property.name.as_str(), member.span))
}

#[derive(Default)]
struct Scan<'s> {
    names_program: bool,
    /// The names of a module that names the program.
    scoping: Option<&'s Scoping>,
    /// Whether the file is written as an ES module.
    module: bool,
    /// Each location to correct, and the export of [`SOURCE`] that does it.
    asks: Vec<(Span, &'static str)>,
    /// Each `__filename` that is not a name of the module's own.
    filenames: Vec<Span>,
}

impl Scan<'_> {
    fn ask(&mut self, name: &str, span: Span) {
        match name {
            "url" => self.asks.push((span, "url")),
            "filename" => self.asks.push((span, "path")),
            _ => {}
        }
    }
}

impl<'a> Visit<'a> for Scan<'_> {
    fn visit_statement(&mut self, it: &oxc_ast::ast::Statement<'a>) {
        self.module |= it.is_module_declaration();
        walk::walk_statement(self, it);
    }

    // The base of a `new URL("./x", import.meta.url)` is where the bundle's files are, and
    // `new Worker(…)` loads what it is given.
    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        let name = called(&it.callee);
        self.visit_expression(&it.callee);
        let names_program = self.names_program;
        self.names_program &= name != Some("Worker");
        for (at, argument) in it.arguments.iter().enumerate() {
            if at > 0 && name == Some("URL") {
                self.module |= argument.as_expression().and_then(own_member).is_some();
            } else {
                self.visit_argument(argument);
            }
        }
        self.names_program = names_program;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let name = called(&it.callee);
        let asked = name.is_none_or(|name| !takes_a_location(name));
        self.visit_expression(&it.callee);
        for argument in &it.arguments {
            let Some(expression) = argument.as_expression() else {
                self.visit_argument(argument);
                continue;
            };
            match expression.get_inner_expression() {
                Expression::MetaProperty(meta) if is_import_meta(meta) => {
                    self.module = true;
                    self.asks.push((meta.span, "meta"));
                }
                _ if name == Some("createRequire") && own_member(expression).is_some() => {
                    self.module = true;
                }
                _ => match own_member(expression) {
                    Some((name, span)) if asked => {
                        self.module = true;
                        self.ask(name, span);
                    }
                    _ => self.visit_argument(argument),
                },
            }
        }
    }

    // `const { url } = import.meta`
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if self.names_program
            && matches!(it.id, BindingPattern::ObjectPattern(_))
            && let Some(Expression::MetaProperty(meta)) = &it.init
            && is_import_meta(meta)
        {
            self.module = true;
            self.asks.push((meta.span, "meta"));
            return;
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if matches!(&it.object, Expression::MetaProperty(meta) if is_import_meta(meta)) {
            self.module = true;
            if self.names_program {
                self.ask(it.property.name.as_str(), it.span());
            }
            return;
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_meta_property(&mut self, it: &MetaProperty<'a>) {
        self.module |= is_import_meta(it);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        let free = |scoping: &Scoping| scope::is_free(scoping, it);
        if self.names_program && it.name == "__filename" && self.scoping.is_some_and(free) {
            self.filenames.push(it.span);
        }
    }

    // Neither place takes a call: `{ __filename }` and `typeof __filename`.
    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if !it.shorthand {
            walk::walk_object_property(self, it);
        }
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if !it.operator.is_typeof() {
            walk::walk_unary_expression(self, it);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compiler writes `(0, url_1.fileURLToPath)(…)` for `fileURLToPath(…)`.
    #[test]
    fn a_location_made_a_path_is_not_asked_about_however_the_call_is_written() {
        let asks = |source: &str| own_location("/app/a.mjs", source, Role::Entry, "a.mjs");
        assert!(asks("isMain(import.meta.url)").is_some());
        assert_eq!(asks("fileURLToPath(import.meta.url)"), None);
        assert_eq!(asks("(0, url_1.fileURLToPath)(import.meta.url)"), None);
    }

    /// Next to the file's own, a function can have a `__filename` too.
    #[test]
    fn a_filename_is_the_files_own_where_nothing_else_has_the_name() {
        let source = "const log = (__filename) => print(__filename);\n\
                      if (process.argv[1] === __filename) log('main');\n";
        let code = own_location("/app/a.cjs", source, Role::Module, "a.cjs").unwrap();
        assert!(code.contains("print(__filename)"), "{code}");
        assert!(code.contains("=== __nub_own_path__(__filename"), "{code}");
    }
}
