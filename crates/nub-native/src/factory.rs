//! An ES module as a function that can run more than once.
//!
//! V8 compiles a `SourceTextModule` for one instance, so a second instance of the same
//! file is parsed, compiled and optimized again. `npm/module-graph` compiles each file
//! once as a factory function instead and calls that same closure for every instance:
//! they share bytecode, type feedback and optimized code, and each call's locals are
//! that instance's module state.
//!
//! The emit is a set of text edits on the source, never a reprint, so every line keeps
//! its number and all but an edited line's tail keeps its columns:
//!
//! ```text
//! import d, { f } from "x"; export let n = 0; export const inc = () => n++;
//!
//! function*($m){let d,f;$m.set=…;$m.get=…;const $mu=…;yield;
//!                           let n = 0;$m.L&&$m.L(0); const inc = () => $mu(0,n++);$m.L&&$m.L(1);
//! }
//! ```
//!
//! - The body is a generator that stops once before the module's first statement. By
//!   then its function declarations exist, as V8's own module compilation has it, so an
//!   import cycle can call them. A module with top-level `await` is an async function
//!   instead, called when it is the module's turn: its first statements must run before
//!   the next module's, and `$m.go()` there fills its imports.
//! - An import binds a local of the same name, so no reference is rewritten. The linker
//!   fills it through `$m.set(index, value)` once the exporting module has run.
//! - `$m.get(index)` reads an exported local, and throws while it is in its temporal
//!   dead zone.
//! - `$m.L` is null unless something must see an export before its module has finished
//!   (an import cycle) or after (a binding the module writes again). So an exported
//!   counter costs one null check per write.
//!
//! What differs from a native module: an import read before its module initialized it is
//! `undefined` instead of a `ReferenceError`, and assigning to an import succeeds.

use napi_derive::napi;
use rustc_hash::FxHashMap;

use oxc::{
    allocator::Allocator,
    ast::ast::*,
    ast_visit::{Visit, walk},
    diagnostics::OxcDiagnostic,
    parser::{ParseOptions, Parser},
    semantic::{Scoping, SemanticBuilder, SymbolFlags, SymbolId},
    span::{GetSpan, SourceType, Span},
    syntax::scope::ScopeFlags,
};
use oxc_napi::OxcError;

/// A module this one loads, in the order the source first names it.
#[napi(object)]
#[derive(Clone, PartialEq)]
pub struct ModuleRequest {
    pub specifier: String,
    /// The import attribute `type`.
    pub r#type: Option<String>,
}

/// The import `$m.set(index, …)` fills, `index` being its place in the list.
#[napi(object)]
pub struct FactoryImport {
    pub request: u32,
    /// Absent for `import * as ns`.
    pub name: Option<String>,
}

/// The local `$m.get(index)` reads, `index` being its place in the list.
#[napi(object)]
#[derive(Clone)]
pub struct FactoryLocal {
    /// A function declaration, which exists before the module's first statement.
    pub hoisted: bool,
    /// Written again after its declaration, so importers keep listening.
    pub live: bool,
}

/// An export: a local of this module, or a name of another one (`import_name` absent
/// for that module's namespace).
#[napi(object)]
pub struct FactoryExport {
    pub name: String,
    pub local: Option<u32>,
    pub request: Option<u32>,
    pub import_name: Option<String>,
}

#[napi(object)]
#[derive(Default)]
pub struct ModuleFactory {
    /// The factory's source: a function expression.
    pub code: String,
    /// UTF-16 length of what precedes the module's own first character.
    pub prologue_length: u32,
    /// Top-level `await`: the factory is an async function, not a generator.
    pub is_async: bool,
    pub requests: Vec<ModuleRequest>,
    pub imports: Vec<FactoryImport>,
    pub locals: Vec<FactoryLocal>,
    pub exports: Vec<FactoryExport>,
    /// The requests of the module's `export * from`.
    pub stars: Vec<u32>,
    pub errors: Vec<OxcError>,
}

/// Compile a JavaScript ES module (TypeScript and JSX already lowered) to its factory.
#[allow(clippy::needless_pass_by_value, clippy::allow_attributes)]
#[napi(catch_unwind)]
pub fn module_factory(filename: String, source_text: String) -> ModuleFactory {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, &source_text, SourceType::mjs()).parse();
    // V8 accepts some code oxc's grammar rejects, so what oxc recovered from is V8's to
    // judge when it compiles the factory.
    if ret.panicked {
        return failed(&filename, &source_text, ret.diagnostics.into_vec());
    }
    let scoping = SemanticBuilder::new()
        .build(&ret.program)
        .semantic
        .into_scoping();
    let mut pass = Factory::new(&source_text, &scoping);
    pass.run(&ret.program);
    if !pass.errors.is_empty() {
        let errors = std::mem::take(&mut pass.errors);
        return failed(&filename, &source_text, errors);
    }
    pass.finish()
}

#[napi(object)]
pub struct CommonJsImports {
    pub code: String,
    /// The free identifier each `import(…)` now calls.
    pub name: String,
}

/// A CommonJS module's `import()` calls, renamed to a function the caller supplies: the
/// compiled code is shared, so V8's own hook can't tell which instance is calling.
/// `None` when the file has none.
#[allow(clippy::needless_pass_by_value, clippy::allow_attributes)]
#[napi(catch_unwind)]
pub fn commonjs_imports(source_text: String) -> Option<CommonJsImports> {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, &source_text, SourceType::cjs())
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..ParseOptions::default()
        })
        .parse();
    // V8 reports the syntax error when it compiles the file.
    if ret.panicked {
        return None;
    }
    let name = format!("{}i", unused_name(&source_text));
    let mut finder = DynamicImports {
        name: &name,
        edits: Edits::default(),
    };
    finder.visit_program(&ret.program);
    if finder.edits.0.is_empty() {
        return None;
    }
    let mut code = String::with_capacity(source_text.len());
    finder.edits.apply(&source_text, &mut code);
    Some(CommonJsImports { code, name })
}

fn failed(filename: &str, source_text: &str, errors: Vec<OxcDiagnostic>) -> ModuleFactory {
    ModuleFactory {
        errors: OxcError::from_diagnostics(filename, source_text, errors),
        ..Default::default()
    }
}

/// `$m`, or `$m0`, `$m1`, … when the source already spells it.
fn unused_name(source: &str) -> String {
    let taken = |name: &str| source.contains(name);
    if !taken("$m") {
        return "$m".to_string();
    }
    (0..)
        .map(|n| format!("$m{n}_"))
        .find(|name| !taken(name))
        .unwrap_or_default()
}

/// Where an edit goes when several fall on one offset: what closes the text before it,
/// then what follows a finished statement, then what opens the text after it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    CloseCall,
    CloseExpression,
    AfterStatement,
    CloseBlock,
    OpenBlock,
    OpenCall,
    Replace,
}

struct Edit {
    span: Span,
    place: Place,
    text: String,
}

#[derive(Default)]
struct Edits(Vec<Edit>);

impl Edits {
    fn insert(&mut self, at: u32, place: Place, text: impl Into<String>) {
        self.0.push(Edit {
            span: Span::new(at, at),
            place,
            text: text.into(),
        });
    }

    /// Replace `span` with `text`, padded so that what follows keeps its column.
    fn replace(&mut self, source: &str, span: Span, text: &str) {
        let old = &source[span.start as usize..span.end as usize];
        let mut new = String::with_capacity(old.len().max(text.len()));
        new.push_str(text);
        let mut skip = text.encode_utf16().count();
        for c in old.chars() {
            if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                new.push(c);
                continue;
            }
            for _ in 0..c.len_utf16() {
                if skip > 0 {
                    skip -= 1;
                } else {
                    new.push(' ');
                }
            }
        }
        self.0.push(Edit {
            span,
            place: Place::Replace,
            text: new,
        });
    }

    fn blank(&mut self, source: &str, span: Span) {
        self.replace(source, span, "");
    }

    /// Blank a whole statement, keeping it one: with nothing left, a line above that has
    /// no semicolon would run on into a line below that starts with `(` or `[`.
    fn blank_statement(&mut self, source: &str, span: Span) {
        self.replace(source, span, ";");
    }

    fn apply(&mut self, source: &str, out: &mut String) {
        self.0.sort_by_key(|edit| (edit.span.start, edit.place));
        let mut at = 0;
        for edit in &self.0 {
            out.push_str(&source[at..edit.span.start as usize]);
            out.push_str(&edit.text);
            at = edit.span.end as usize;
        }
        out.push_str(&source[at..]);
    }
}

struct DynamicImports<'n> {
    name: &'n str,
    edits: Edits,
}

impl<'a> Visit<'a> for DynamicImports<'_> {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if it.phase.is_none() {
            // The keyword is six characters, as long as `$mi` padded.
            let mut text = self.name.to_string();
            while text.len() < "import".len() {
                text.push(' ');
            }
            self.edits.0.push(Edit {
                span: Span::new(it.span.start, it.span.start + 6),
                place: Place::Replace,
                text,
            });
        }
        walk::walk_import_expression(self, it);
    }
}

struct Factory<'s> {
    source: &'s str,
    scoping: &'s Scoping,
    name: String,
    edits: Edits,
    errors: Vec<OxcDiagnostic>,

    requests: Vec<ModuleRequest>,
    imports: Vec<FactoryImport>,
    import_names: Vec<String>,
    import_index: FxHashMap<SymbolId, usize>,

    locals: Vec<FactoryLocal>,
    /// What `$m.get` returns for each local.
    local_names: Vec<String>,
    local_index: FxHashMap<SymbolId, u32>,
    exports: Vec<FactoryExport>,
    stars: Vec<u32>,

    function_depth: u32,
    is_async: bool,
    writes: bool,
    dynamic_import: bool,
    anonymous_function: bool,
    /// Top-level declarations, which report through a statement after them.
    reported: Vec<Span>,
}

impl<'s> Factory<'s> {
    fn new(source: &'s str, scoping: &'s Scoping) -> Self {
        Self {
            source,
            scoping,
            name: unused_name(source),
            edits: Edits::default(),
            errors: Vec::new(),
            requests: Vec::new(),
            imports: Vec::new(),
            import_names: Vec::new(),
            import_index: FxHashMap::default(),
            locals: Vec::new(),
            local_names: Vec::new(),
            local_index: FxHashMap::default(),
            exports: Vec::new(),
            stars: Vec::new(),
            function_depth: 0,
            is_async: false,
            writes: false,
            dynamic_import: false,
            anonymous_function: false,
            reported: Vec::new(),
        }
    }

    fn run(&mut self, program: &Program<'_>) {
        if let Some(hashbang) = &program.hashbang {
            self.edits.blank(self.source, hashbang.span);
        }
        // Imports first: `export { x }` may name one declared further down.
        for stmt in &program.body {
            match stmt {
                Statement::ImportDeclaration(decl) => self.import(decl),
                Statement::ExportNamedDeclaration(decl) => {
                    if let Some(source) = &decl.source {
                        self.request(source, decl.with_clause.as_deref());
                    }
                }
                Statement::ExportAllDeclaration(decl) => {
                    self.request(&decl.source, decl.with_clause.as_deref());
                }
                _ => {}
            }
        }
        for stmt in &program.body {
            self.export(stmt);
        }
        for stmt in &program.body {
            self.report_declaration(stmt);
        }
        self.visit_program(program);
    }

    fn request(&mut self, source: &StringLiteral<'_>, with: Option<&WithClause<'_>>) -> u32 {
        let ty = with.and_then(|with| {
            with.with_entries.iter().find_map(|entry| {
                let key = match &entry.key {
                    ImportAttributeKey::Identifier(key) => key.name.as_str(),
                    ImportAttributeKey::StringLiteral(key) => key.value.as_str(),
                };
                (key == "type").then(|| entry.value.value.to_string())
            })
        });
        let request = ModuleRequest {
            specifier: source.value.to_string(),
            r#type: ty,
        };
        let index = self.requests.iter().position(|r| *r == request);
        index.unwrap_or_else(|| {
            self.requests.push(request);
            self.requests.len() - 1
        }) as u32
    }

    fn import(&mut self, decl: &ImportDeclaration<'_>) {
        if decl.phase.is_some() {
            self.unsupported_phase(decl.span);
        }
        let request = self.request(&decl.source, decl.with_clause.as_deref());
        for specifier in decl.specifiers.iter().flatten() {
            let (local, name) = match specifier {
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    (&s.local, Some(s.imported.name().to_string()))
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    (&s.local, Some("default".to_string()))
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, None),
            };
            self.import_index
                .insert(local.symbol_id(), self.imports.len());
            self.imports.push(FactoryImport { request, name });
            self.import_names.push(local.name.to_string());
        }
        self.edits.blank_statement(self.source, decl.span);
    }

    fn unsupported_phase(&mut self, span: Span) {
        self.errors.push(
            OxcDiagnostic::error("Import phases are not supported in a module graph")
                .with_label(span),
        );
    }

    fn local(&mut self, symbol: SymbolId) -> u32 {
        if let Some(&index) = self.local_index.get(&symbol) {
            return index;
        }
        let flags = self.scoping.symbol_flags(symbol);
        let index = self.locals.len() as u32;
        self.locals.push(FactoryLocal {
            hoisted: flags.contains(SymbolFlags::Function),
            live: self.scoping.symbol_is_mutated(symbol)
                || !self.scoping.symbol_redeclarations(symbol).is_empty(),
        });
        self.local_names
            .push(self.scoping.symbol_name(symbol).to_string());
        self.local_index.insert(symbol, index);
        index
    }

    fn export_local(&mut self, name: String, local: u32) {
        self.exports.push(FactoryExport {
            name,
            local: Some(local),
            request: None,
            import_name: None,
        });
    }

    fn export(&mut self, stmt: &Statement<'_>) {
        match stmt {
            Statement::ExportAllDeclaration(decl) => {
                let request = self.request(&decl.source, decl.with_clause.as_deref());
                match &decl.exported {
                    Some(name) => self.exports.push(FactoryExport {
                        name: name.name().to_string(),
                        local: None,
                        request: Some(request),
                        import_name: None,
                    }),
                    None => self.stars.push(request),
                }
                self.edits.blank_statement(self.source, decl.span);
            }
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(declaration) = &decl.declaration {
                    for id in declared(declaration) {
                        let local = self.local(id.0);
                        self.export_local(id.1, local);
                    }
                    self.edits.blank(
                        self.source,
                        Span::new(decl.span.start, declaration.span().start),
                    );
                    return;
                }
                let request = decl
                    .source
                    .as_ref()
                    .map(|source| self.request(source, decl.with_clause.as_deref()));
                for specifier in &decl.specifiers {
                    let name = specifier.exported.name().to_string();
                    if let Some(request) = request {
                        self.exports.push(FactoryExport {
                            name,
                            local: None,
                            request: Some(request),
                            import_name: Some(specifier.local.name().to_string()),
                        });
                        continue;
                    }
                    let symbol = match &specifier.local {
                        ModuleExportName::IdentifierReference(id) => {
                            self.scoping.get_reference(id.reference_id()).symbol_id()
                        }
                        _ => None,
                    };
                    let Some(symbol) = symbol else {
                        self.errors.push(
                            OxcDiagnostic::error(format!(
                                "Export '{}' is not defined in module",
                                specifier.local.name()
                            ))
                            .with_label(specifier.span),
                        );
                        continue;
                    };
                    if let Some(&import) = self.import_index.get(&symbol) {
                        let import = &self.imports[import];
                        self.exports.push(FactoryExport {
                            name,
                            local: None,
                            request: Some(import.request),
                            import_name: import.name.clone(),
                        });
                    } else {
                        let local = self.local(symbol);
                        self.export_local(name, local);
                    }
                }
                self.edits.blank_statement(self.source, decl.span);
            }
            Statement::ExportDefaultDeclaration(decl) => self.export_default(decl),
            _ => {}
        }
    }

    fn export_default(&mut self, decl: &ExportDefaultDeclaration<'_>) {
        let start = decl.span.start;
        let named = match &decl.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.as_ref(),
            ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
            _ => None,
        };
        if let Some(id) = named {
            let local = self.local(id.symbol_id());
            self.export_local("default".to_string(), local);
            self.edits
                .blank(self.source, Span::new(start, decl.declaration.span().start));
            // A function declaration exists before anything can ask.
            if matches!(
                decl.declaration,
                ExportDefaultDeclarationKind::ClassDeclaration(_)
            ) {
                self.report_after(decl.span.end, &[local]);
            }
            return;
        }
        let name = format!("{}d", self.name);
        let local = self.locals.len() as u32;
        self.export_local("default".to_string(), local);
        self.local_names.push(name.clone());
        let head = Span::new(start, decl.declaration.span().start);
        if let ExportDefaultDeclarationKind::FunctionDeclaration(f) = &decl.declaration {
            self.locals.push(FactoryLocal {
                hoisted: true,
                live: false,
            });
            self.anonymous_function = true;
            self.edits.blank(self.source, head);
            self.edits
                .insert(f.params.span.start, Place::OpenCall, format!(" {name}"));
            return;
        }
        self.locals.push(FactoryLocal {
            hoisted: false,
            live: false,
        });
        let end = decl.declaration.span().end;
        // As the value of a `default` property, an anonymous function or class is named
        // `default`, as the module's own default export is.
        let anonymous = match &decl.declaration {
            ExportDefaultDeclarationKind::ClassDeclaration(_) => true,
            other => other
                .as_expression()
                .is_some_and(|e| is_anonymous(e.without_parentheses())),
        };
        if anonymous {
            self.edits
                .replace(self.source, head, &format!("const {name}={{default:"));
            self.edits.insert(end, Place::CloseExpression, "}.default");
        } else {
            self.edits
                .replace(self.source, head, &format!("const {name}="));
        }
        self.report_after(decl.span.end, &[local]);
    }

    /// Tell whoever is waiting that these locals now hold their values.
    fn report_after(&mut self, at: u32, locals: &[u32]) {
        if locals.is_empty() {
            return;
        }
        let m = &self.name;
        let list = locals.iter().map(u32::to_string).collect::<Vec<_>>();
        self.edits.insert(
            at,
            Place::AfterStatement,
            format!(";{m}.L&&{m}.L({});", list.join(",")),
        );
    }

    fn report_declaration(&mut self, stmt: &Statement<'_>) {
        let declaration = match stmt {
            Statement::ExportNamedDeclaration(decl) => decl.declaration.as_ref(),
            _ => stmt.as_declaration(),
        };
        let Some(declaration) = declaration else {
            return;
        };
        match declaration {
            Declaration::VariableDeclaration(_) => self.reported.push(declaration.span()),
            Declaration::ClassDeclaration(_) => {}
            // Hoisted: it exists before anything can ask.
            _ => return,
        }
        let locals = self.exported(declared(declaration).into_iter().map(|id| id.0));
        self.report_after(stmt.span().end, &locals);
    }

    fn exported(&self, symbols: impl IntoIterator<Item = SymbolId>) -> Vec<u32> {
        let mut locals = symbols
            .into_iter()
            .filter_map(|symbol| self.local_index.get(&symbol).copied())
            .collect::<Vec<_>>();
        locals.sort_unstable();
        locals.dedup();
        locals
    }

    fn written(&self, target: impl FnOnce(&mut Written<'_>)) -> Vec<u32> {
        let mut written = Written {
            scoping: self.scoping,
            symbols: Vec::new(),
        };
        target(&mut written);
        self.exported(written.symbols)
    }

    /// Wrap the expression that writes `locals` in the calls that report them.
    fn report_write(&mut self, span: Span, locals: &[u32]) {
        for local in locals {
            self.writes = true;
            self.edits.insert(
                span.start,
                Place::OpenCall,
                format!("{}u({local},", self.name),
            );
            self.edits.insert(span.end, Place::CloseCall, ")");
        }
    }

    /// A `for … in`/`of` head writes its target before each run of the body.
    fn report_loop(&mut self, left: &ForStatementLeft<'_>, body: &Statement<'_>) {
        let locals = match left {
            ForStatementLeft::VariableDeclaration(decl) => {
                self.reported.push(decl.span);
                self.exported(bound(decl).into_iter().map(|id| id.0))
            }
            left => self.written(|w| w.visit_for_statement_left(left)),
        };
        if locals.is_empty() {
            return;
        }
        self.writes = true;
        let calls = locals
            .iter()
            .map(|local| format!("{}u({local});", self.name))
            .collect::<String>();
        let span = body.span();
        if matches!(body, Statement::BlockStatement(_)) {
            self.edits.insert(span.start + 1, Place::OpenBlock, calls);
        } else {
            self.edits
                .insert(span.start, Place::OpenBlock, format!("{{{calls}"));
            self.edits.insert(span.end, Place::CloseBlock, "}");
        }
    }

    fn finish(mut self) -> ModuleFactory {
        let m = &self.name;
        let mut code = String::with_capacity(self.source.len() + 512);
        code.push_str(if self.is_async {
            "async function("
        } else {
            "function*("
        });
        code.push_str(m);
        code.push_str("){");
        if !self.import_names.is_empty() {
            code.push_str(&format!("let {};", self.import_names.join(",")));
            code.push_str(&format!("{m}.set=({m}k,{m}v)=>{{switch({m}k){{"));
            for (index, name) in self.import_names.iter().enumerate() {
                code.push_str(&format!("case {index}:{name}={m}v;break;"));
            }
            code.push_str("}};");
        }
        if !self.local_names.is_empty() {
            code.push_str(&format!("{m}.get={m}k=>{{switch({m}k){{"));
            for (index, name) in self.local_names.iter().enumerate() {
                code.push_str(&format!("case {index}:return {name};"));
            }
            code.push_str("}};");
        }
        if self.writes {
            code.push_str(&format!(
                "const {m}u=({m}k,{m}v)=>({m}.L!==null&&{m}.L({m}k),{m}v);"
            ));
        }
        if self.dynamic_import {
            code.push_str(&format!("const {m}i=({m}k,{m}v)=>{m}.import({m}k,{m}v);"));
        }
        if self.anonymous_function {
            code.push_str(&format!(
                "Object.defineProperty({m}d,\"name\",{{value:\"default\",configurable:true}});"
            ));
        }
        if self.is_async {
            code.push_str(&format!("{m}.go();"));
        } else {
            code.push_str("yield;");
        }
        let prologue_length = code.encode_utf16().count() as u32;
        self.edits.apply(self.source, &mut code);
        code.push_str("\n}");
        ModuleFactory {
            code,
            prologue_length,
            is_async: self.is_async,
            requests: self.requests,
            imports: self.imports,
            locals: self.locals,
            exports: self.exports,
            stars: self.stars,
            errors: Vec::new(),
        }
    }
}

impl<'a> Visit<'a> for Factory<'_> {
    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.function_depth += 1;
        walk::walk_function(self, it, flags);
        self.function_depth -= 1;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.function_depth += 1;
        walk::walk_arrow_function_expression(self, it);
        self.function_depth -= 1;
    }

    fn visit_await_expression(&mut self, it: &AwaitExpression<'a>) {
        self.is_async |= self.function_depth == 0;
        walk::walk_await_expression(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.is_async |= it.r#await && self.function_depth == 0;
        self.report_loop(&it.left, &it.body);
        walk::walk_for_of_statement(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        self.report_loop(&it.left, &it.body);
        walk::walk_for_in_statement(self, it);
    }

    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        self.is_async |= it.kind == VariableDeclarationKind::AwaitUsing && self.function_depth == 0;
        // A `var` nested in a block or a `for` head: one more declarator reports it.
        if it.kind == VariableDeclarationKind::Var && !self.reported.contains(&it.span) {
            let locals = self.exported(bound(it).into_iter().map(|id| id.0));
            for local in locals {
                self.writes = true;
                self.edits.insert(
                    it.declarations.last().map_or(it.span.end, |d| d.span.end),
                    Place::CloseExpression,
                    format!(",{m}t={m}u({local})", m = self.name),
                );
            }
        }
        walk::walk_variable_declaration(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        let locals = self.written(|w| w.visit_assignment_target(&it.left));
        self.report_write(it.span, &locals);
        walk::walk_assignment_expression(self, it);
    }

    fn visit_update_expression(&mut self, it: &UpdateExpression<'a>) {
        let locals = self.written(|w| w.visit_simple_assignment_target(&it.argument));
        self.report_write(it.span, &locals);
        walk::walk_update_expression(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if it.phase.is_some() {
            self.unsupported_phase(it.span);
        } else {
            self.dynamic_import = true;
            let keyword = Span::new(it.span.start, it.span.start + "import".len() as u32);
            self.edits
                .replace(self.source, keyword, &format!("{}i", self.name));
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_meta_property(&mut self, it: &MetaProperty<'a>) {
        if it.meta.name == "import" {
            self.edits
                .replace(self.source, it.span, &format!("{}.meta", self.name));
        }
    }
}

/// The symbols an assignment target writes.
struct Written<'s> {
    scoping: &'s Scoping,
    symbols: Vec<SymbolId>,
}

impl<'a> Visit<'a> for Written<'_> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        let reference = self.scoping.get_reference(it.reference_id());
        if reference.is_write() {
            self.symbols.extend(reference.symbol_id());
        }
    }
}

#[derive(Default)]
struct Bound(Vec<(SymbolId, String)>);

impl<'a> Visit<'a> for Bound {
    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        self.0.push((it.symbol_id(), it.name.to_string()));
    }

    // A default value can hold functions, whose own names are not this pattern's.
    fn visit_expression(&mut self, _it: &Expression<'a>) {}
}

fn bound(decl: &VariableDeclaration<'_>) -> Vec<(SymbolId, String)> {
    let mut names = Bound::default();
    for declarator in &decl.declarations {
        names.visit_binding_pattern(&declarator.id);
    }
    names.0
}

fn declared(declaration: &Declaration<'_>) -> Vec<(SymbolId, String)> {
    let id = match declaration {
        Declaration::VariableDeclaration(decl) => return bound(decl),
        Declaration::FunctionDeclaration(f) => f.id.as_ref(),
        Declaration::ClassDeclaration(c) => c.id.as_ref(),
        _ => None,
    };
    id.map(|id| (id.symbol_id(), id.name.to_string()))
        .into_iter()
        .collect()
}

fn is_anonymous(expression: &Expression<'_>) -> bool {
    match expression {
        Expression::ArrowFunctionExpression(_) => true,
        Expression::FunctionExpression(f) => f.id.is_none(),
        Expression::ClassExpression(c) => c.id.is_none(),
        _ => false,
    }
}
