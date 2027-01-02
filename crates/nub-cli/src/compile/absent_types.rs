//! Types that a file imports beside the values of a module.
//!
//! ```ts
//! import { Order, OrdersService } from "./orders.service"; // `Order` is an interface
//! create(@Body() order: Order) {}
//! ```
//!
//! TypeScript drops an import that only stands for a type. Under `emitDecoratorMetadata` the
//! type of a decorated parameter is written into the program, so there it needs to know
//! whether the name is an interface, which one file alone doesn't tell. The bundler and
//! `nub <file>` read one file at a time and both keep the import.
//!
//! What a missing name does then depends on how the file runs. In a TypeScript file that
//! compiles to CommonJS it is `undefined`, and the metadata says `Object`. In an ES module it
//! ends the program. The bundler refuses it in both. So for the first the bundle runs again,
//! with the names the bundler didn't find written as `Object`, and for the second the build
//! says what to change. A name that is also used as a value is refused in both, since that is
//! a mistake.
//!
//! A file can also pass the name on, as `export { Order } from "./orders.service"` does. It
//! becomes `export { type Order }`, and the module still runs. Only a reader who takes the
//! whole namespace of that file sees a difference, and wouldn't be told of a misspelled name.
//! So the other module has to have a type of that name.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use oxc_ast::ast::{
    ExportDefaultDeclarationKind, ImportDeclarationSpecifier, Statement, TSTypeName,
};
use oxc_ast_visit::Visit;
use oxc_semantic::{Scoping, SymbolId};
use oxc_span::{GetSpan, Span};
use rolldown::plugin::{
    HookTransformArgs, HookTransformOutput, HookTransformOutputMap, HookTransformReturn, HookUsage,
    Plugin, SharedTransformPluginContext,
};
use rolldown_error::{BatchedBuildDiagnostic, BuildDiagnostic, DiagnosticOptions, EventKind};
use rolldown_utils::url::clean_url;

use super::bundle::{SourceEdit, apply_source_inserts, blanked, emits_commonjs};
use super::parsed::Parsed;

/// A name that `file` takes from a module without it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Absent {
    file: String,
    line: usize,
    name: String,
    /// The module without it.
    from: String,
}

/// What one run of the bundler found, for the next.
#[derive(Debug, Clone, Default)]
pub struct AbsentTypes(Arc<Mutex<BTreeSet<Absent>>>);

impl AbsentTypes {
    /// Whether `err` names some that the next run can do without.
    pub(super) fn learn(&self, err: &BatchedBuildDiagnostic, tsconfig: Option<&Path>) -> bool {
        let mut known = self.0.lock().unwrap();
        let mut new = false;
        for absent in err.iter().filter_map(Absent::of) {
            let use_of = absent.read(|parsed, source| {
                emits_commonjs(&absent.file, parsed.program(), tsconfig)
                    .then(|| absent.find(parsed, source))
                    .flatten()
            });
            let is_type = use_of.is_some_and(|it| {
                let from = &absent.from;
                it.passed.is_empty()
                    || has_type(from, &absent.name, false, &known, &mut BTreeSet::new())
            });
            new |= is_type && known.insert(absent);
        }
        new
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    fn rewrite(&self, file: &str, source: &str) -> Option<String> {
        let known = self.0.lock().unwrap();
        let mut here = known.iter().filter(|it| it.file == file).peekable();
        here.peek()?;
        let parsed = Parsed::read(file, source)?;
        let edits = here.filter_map(|it| it.find(&parsed, source));
        let edits = edits.flat_map(|it| it.edits).collect();
        Some(apply_source_inserts(source, edits))
    }
}

/// The line that goes with an import the bundler refused, when only a type is meant by it.
pub(super) fn hint(refused: &BuildDiagnostic) -> Option<String> {
    let absent = Absent::of(refused)?;
    let use_of = absent.read(|parsed, source| absent.find(parsed, source))?;
    let advice =
        "is only used as a type here. Import it with `import type`, or through a namespace import.";
    let name = use_of.passed.is_empty().then_some(use_of.name)?;
    Some(format!("`{name}` {advice}"))
}

/// Where a file has a name that isn't there, and no use of it is one of its value.
#[derive(Default)]
struct Use {
    /// What the file calls it.
    name: String,
    /// What takes it out of the types, and makes it one where the file exports it.
    edits: Vec<SourceEdit>,
    /// What the file exports it as. Who asks for that is told that it isn't there.
    passed: Vec<String>,
}

/// Whether `file` exports a type as `name`, or may do so. After an `export type * from` it,
/// `of_types`, a class is one too.
fn has_type(
    file: &str,
    name: &str,
    of_types: bool,
    known: &BTreeSet<Absent>,
    seen: &mut BTreeSet<String>,
) -> bool {
    if !seen.insert(file.to_string()) {
        return false;
    }
    let source = std::fs::read_to_string(file).unwrap_or_default();
    let Some(parsed) = Parsed::read(file, &source) else {
        return false;
    };
    let program = parsed.program();
    if !program.source_type.is_typescript() {
        return false;
    }
    let is_type = |local: &str| {
        let names = parsed.names();
        let symbol = names.get_root_binding(local.into());
        symbol.is_some_and(|it| {
            let flags = names.symbol_flags(it);
            of_types || flags.is_type() || flags.is_ambient() || flags.is_namespace_module()
        })
    };
    let here = known.iter().filter(|it| it.file == file);
    let passed = here.filter_map(|it| it.find(&parsed, &source));
    if passed.flat_map(|it| it.passed).any(|it| it == name) {
        return true;
    }
    program.body.iter().any(|it| match it {
        Statement::ExportNamedDeclaration(it) => {
            let declared = it.declaration.as_ref().and_then(|it| it.id());
            let local = it.source.is_none();
            declared.is_some_and(|it| it.name == name && is_type(&it.name))
                || it.specifiers.iter().any(|one| {
                    one.exported.name() == name
                        && (of_types
                            || it.export_kind.is_type()
                            || one.export_kind.is_type()
                            || local && is_type(&one.local.name()))
                })
        }
        Statement::ExportDefaultDeclaration(it) if name == "default" => match &it.declaration {
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => true,
            ExportDefaultDeclarationKind::Identifier(it) => is_type(&it.name),
            _ => false,
        },
        Statement::ExportAllDeclaration(it) if it.exported.is_some() => {
            (of_types || it.export_kind.is_type())
                && it.exported.as_ref().is_some_and(|it| it.name() == name)
        }
        Statement::ExportAllDeclaration(it) if name != "default" => {
            let next = resolved(file, &it.source.value);
            let of_types = of_types || it.export_kind.is_type();
            next.is_none_or(|next| has_type(&next, name, of_types, known, seen))
        }
        _ => false,
    })
}

/// The file that `file` means by `specifier`, where that takes no setting of the project.
fn resolved(file: &str, specifier: &str) -> Option<String> {
    let list = |all: &[&str]| all.iter().map(|it| it.to_string()).collect::<Vec<_>>();
    let resolver = oxc_resolver::Resolver::new(oxc_resolver::ResolveOptions {
        extensions: list(&[".ts", ".tsx", ".mts", ".cts", ".js"]),
        extension_alias: vec![
            (".js".into(), list(&[".ts", ".tsx", ".js"])),
            (".mjs".into(), list(&[".mts", ".mjs"])),
            (".cjs".into(), list(&[".cts", ".cjs"])),
        ],
        ..Default::default()
    });
    let found = resolver
        .resolve(Path::new(file).parent()?, specifier)
        .ok()?;
    found.path().to_str().map(str::to_string)
}

impl Absent {
    fn of(refused: &BuildDiagnostic) -> Option<Self> {
        if !matches!(refused.kind(), EventKind::MissingExportError) {
            return None;
        }
        let options = DiagnosticOptions::default();
        // The name has no accessor of its own.
        let message = refused.to_message_with(&options);
        let (name, _) = message
            .strip_prefix('"')?
            .split_once("\" is not exported by ")?;
        let at = refused
            .to_diagnostic_with(&options)
            .get_primary_location()?;
        Some(Self {
            file: clean_url(&refused.id()?).to_string(),
            line: at.1,
            name: name.to_string(),
            from: clean_url(&refused.exporter()?).to_string(),
        })
    }

    fn read<T>(&self, look: impl FnOnce(&Parsed, &str) -> Option<T>) -> Option<T> {
        let source = std::fs::read_to_string(&self.file).ok()?;
        look(&*Parsed::read(&self.file, &source)?, &source)
    }

    fn find(&self, parsed: &Parsed, source: &str) -> Option<Use> {
        if !parsed.syntax().program.source_type.is_typescript() {
            return None;
        }
        // Gives the names their ids.
        let names = parsed.names();
        // Another pass can have moved it along its line.
        let is_this = |name: &str, span: Span| {
            name == self.name
                && source[..span.start as usize].matches('\n').count() + 1 == self.line
        };
        parsed.program().body.iter().find_map(|it| match it {
            Statement::ImportDeclaration(it) if !it.import_kind.is_type() => {
                let mut taken = it.specifiers.iter().flatten();
                let local = taken.find_map(|it| match it {
                    ImportDeclarationSpecifier::ImportSpecifier(it) => {
                        is_this(&it.imported.name(), it.span).then_some(&it.local)
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(it) => {
                        is_this("default", it.span).then_some(&it.local)
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => None,
                })?;
                let mut found = uses(parsed, names, source, local.symbol_id())?;
                found.name = local.name.to_string();
                found
                    .edits
                    .push(still_runs(source, it.span, it.source.span));
                Some(found)
            }
            Statement::ExportNamedDeclaration(it) if !it.export_kind.is_type() => {
                let from = it.source.as_ref()?;
                let mut passed = it.specifiers.iter();
                let one = passed.find(|it| is_this(&it.local.name(), it.local.span()))?;
                Some(Use {
                    name: self.name.clone(),
                    edits: vec![as_type(one.span), still_runs(source, it.span, from.span)],
                    passed: vec![one.exported.name().to_string()],
                })
            }
            _ => None,
        })
    }
}

/// The module that `statement` is about, for the case that no name is left in it. TypeScript
/// drops it then, and the module still runs.
fn still_runs(source: &str, statement: Span, from: Span) -> SourceEdit {
    let from = &source[from.start as usize..from.end as usize];
    SourceEdit::insert(statement.start as usize, format!("import {from};"))
}

/// `export { Order }` with a type in it.
fn as_type(specifier: Span) -> SourceEdit {
    SourceEdit::insert(specifier.start as usize, "type ".into())
}

/// `Object` for each type that names `symbol`, when that is all it is used for.
fn uses(parsed: &Parsed, names: &Scoping, source: &str, symbol: SymbolId) -> Option<Use> {
    let mut references = names.get_resolved_references(symbol);
    if references.any(|it| it.is_value()) {
        return None;
    }
    let mut types = Types {
        names,
        symbol,
        found: Vec::new(),
    };
    types.visit_program(parsed.program());
    let edits = types.found.into_iter().map(|span| {
        let mut edit = blanked(source, span);
        edit.text.insert_str(0, "Object");
        edit
    });
    let edits: Vec<_> = edits.collect();
    (!edits.is_empty()).then(|| Use {
        edits,
        ..Use::default()
    })
}

struct Types<'p> {
    names: &'p Scoping,
    symbol: SymbolId,
    found: Vec<Span>,
}

impl<'a> Visit<'a> for Types<'_> {
    fn visit_ts_type_name(&mut self, it: &TSTypeName<'a>) {
        let mut first = it;
        while let TSTypeName::QualifiedName(name) = first {
            first = &name.left;
        }
        let TSTypeName::IdentifierReference(name) = first else {
            return;
        };
        let to = name
            .reference_id
            .get()
            .map(|id| self.names.get_reference(id));
        if to.is_some_and(|it| it.symbol_id() == Some(self.symbol)) {
            self.found.push(it.span());
        }
    }
}

impl Plugin for AbsentTypes {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed("nub:absent-types")
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Transform
    }

    fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> impl std::future::Future<Output = HookTransformReturn> + Send {
        let code = self.rewrite(clean_url(args.id), args.code);
        async move {
            Ok(code.map(|code| HookTransformOutput {
                code: Some(code),
                // No line moves.
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }))
        }
    }
}
