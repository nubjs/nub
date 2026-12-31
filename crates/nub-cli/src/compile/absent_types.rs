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

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use oxc_ast::ast::{ImportDeclarationSpecifier, Statement, TSTypeName};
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
            new |= use_of.is_some() && known.insert(absent);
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
        let edits = edits.flat_map(|it| match it {
            Use::Types(_, edits) => edits,
            Use::PassedOn(edit) => vec![edit],
        });
        Some(apply_source_inserts(source, edits.collect()))
    }
}

/// The line that goes with an import the bundler refused, when only a type is meant by it.
pub(super) fn hint(refused: &BuildDiagnostic) -> Option<String> {
    let absent = Absent::of(refused)?;
    let use_of = absent.read(|parsed, source| absent.find(parsed, source))?;
    let advice =
        "is only used as a type here. Import it with `import type`, or through a namespace import.";
    let Use::Types(name, _) = use_of else {
        return None;
    };
    Some(format!("`{name}` {advice}"))
}

/// What a file does with a name that isn't there.
enum Use {
    /// Its types name it, and nothing else does: the name, and what takes it out of them.
    Types(String, Vec<SourceEdit>),
    /// `export { Order } from "./orders.service"`: what makes it a type there. Who
    /// asks this file for the name is told that it isn't there.
    PassedOn(SourceEdit),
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
                let mut edits = type_uses(parsed, names, source, local.symbol_id())?;
                // With no name left TypeScript drops the statement, and the module still runs.
                let from = &source[it.source.span.start as usize..it.source.span.end as usize];
                let at = it.span.start as usize;
                edits.push(SourceEdit::insert(at, format!("import {from};")));
                Some(Use::Types(local.name.to_string(), edits))
            }
            Statement::ExportNamedDeclaration(it) if it.source.is_some() => {
                let mut passed = it.specifiers.iter();
                let one = passed.find(|it| is_this(&it.local.name(), it.local.span()))?;
                let at = one.span.start as usize;
                Some(Use::PassedOn(SourceEdit::insert(at, "type ".into())))
            }
            _ => None,
        })
    }
}

/// `Object` for each type that names `symbol`, when that is all it is used for.
fn type_uses(
    parsed: &Parsed,
    names: &Scoping,
    source: &str,
    symbol: SymbolId,
) -> Option<Vec<SourceEdit>> {
    if names
        .get_resolved_references(symbol)
        .any(|it| it.is_value())
    {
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
    (!edits.is_empty()).then_some(edits)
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
