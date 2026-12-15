//! `import`/`export` → CommonJS, as `tsc` emits it under `"module": "commonjs"`.
//!
//! oxc has no module transform (oxc-project/oxc#4050 is still open), and its
//! `Module::CommonJS` option only adds `"use strict"`. This pass runs after oxc's own
//! transforms, on a freshly built `Scoping`, so it sees plain JavaScript in which the
//! TypeScript pass has already dropped type-only and unused imports, exactly the
//! imports `tsc` elides.
//!
//! The emit mirrors `tsc` 5.9–7.0, verified against each, and
//! tests/ts-commonjs/corpus.json holds what an importer observes under `tsc` 5.9.3
//! for every form below:
//! - an import binds `const <module>_1 = require(…)`, wrapped in `__importDefault`
//!   or `__importStar` by the names it imports, as `tsc` picks them, when
//!   `esModuleInterop` is on; every reference becomes `<module>_1.name`, and a call
//!   `(0, <module>_1.name)(…)` so the callee is not bound to the module;
//! - `export const x = …` drops the local: every read and write of `x` becomes
//!   `exports.x`, so a test stubbing `exports.x` reaches the module's own calls;
//! - other exported locals (`export { x }`, functions, classes) keep the local and
//!   copy it to `exports` after its declaration, hoisted for a function;
//! - every write to an exported binding reaches every name it is exported as:
//!   `exports.alias = exports.x = x = v`, and after a destructuring assignment or a
//!   `for … in`/`of` head (a `var` it redeclares included), a copy of each binding it
//!   wrote;
//! - re-exports from a module are getters, `export *` is `__exportStar`, and an
//!   imported binding re-exported with `export { x }` is exported straight after its
//!   `require()`;
//! - the export names are declared up front (`exports.a = exports.b = void 0`), so a
//!   local name shadows an `export *` of the same name, as in ESM.
//!
//! Where it departs from `tsc`:
//! - `tsc` leaves an export stale after a `for … in`/`of` head writes it; this pass
//!   copies it, as ESM's live binding would.
//! - An anonymous function or class keeps the name ESM gives it: a parenthesized
//!   one in `export const`, one assigned to an exported binding later, and an
//!   anonymous default export, which is named `default`.
//! - A dynamic `import()` of an ES module, of a specifier `require()` refuses to
//!   resolve (a target only `import` names), or of a URL is a real `import()`, where
//!   `tsc`'s `require()` loads the ES module or throws.
//! - An import attribute `type` other than `json` loads the file as that type
//!   (preload-common `requireTyped`); `tsc` drops the attribute.
//! - Top-level `this` is `undefined`, as in the ES module, not `module.exports`.
//! - A helper whose name the file already uses gets a fresh one (`tsc` rejects the
//!   file). Helpers are always inlined (`importHelpers` would make the file depend on
//!   `tslib` being installed).
//! - A top-level binding named `require` or `exports` does not capture the emitted
//!   `require()` calls and `exports` writes, which reach the module wrapper's own.
//!
//! A file that uses top-level `await`, `import.meta` or an import phase never
//! reaches this pass: `tsc` refuses all of them under `"module": "commonjs"`, and Nub
//! runs such a file as an ES module instead (detect.rs).
//!
//! The pass also appends the module's export shape as a `//# nubCjsExports=` comment,
//! which the loader reads to answer an ES module importer (transform-core
//! `cjsFacadeSource`).

use oxc::{
    allocator::{Allocator, ArenaVec, TakeIn},
    ast::{AstBuilder, NONE, ast::*},
    ast_visit::VisitMut,
    diagnostics::OxcDiagnostic,
    parser::Parser,
    semantic::{Scoping, SemanticBuilder, SymbolId},
    span::{GetSpan, GetSpanMut, SPAN, SourceType, Span},
    syntax::identifier::is_identifier_name,
};
use oxc_traverse::{Ancestor, Traverse, TraverseCtx, traverse_mut};
use rustc_hash::{FxHashMap, FxHashSet};

type Ctx<'a> = TraverseCtx<'a, ()>;

/// What `tsc` reads to shape the emit. `es_module_interop` is resolved in JS, where
/// the project's TypeScript version decides the default. `clobber` maps a package
/// whose import Nub answers with a runtime global to the expression that stands in
/// for its `require()` (transform-core `CLOBBER_MAP`).
#[derive(Clone, Default)]
pub struct CjsOptions {
    pub es_module_interop: bool,
    pub verbatim_module_syntax: bool,
    pub keep_dynamic_import: bool,
    pub clobber: Vec<(String, String)>,
}

/// Facts the TypeScript pass erases, read off the parsed program before it runs: a
/// file with only type imports is still a module to `tsc` (`"use strict"`,
/// `__esModule`), `export =` suppresses the `__esModule` marker, an
/// `export import x = require(…)` is not among the names declared up front, and
/// `import {} from "x"`, which the TypeScript pass turns into `import "x"`, is
/// dropped as `tsc` drops it.
#[derive(Clone, Default)]
pub struct ModuleShape {
    is_module: bool,
    has_export_assignment: bool,
    export_import_equals: Vec<String>,
    empty_imports: Vec<u32>,
}

pub fn module_shape(program: &Program<'_>) -> ModuleShape {
    let mut shape = ModuleShape::default();
    for stmt in &program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                shape.is_module = true;
                if decl.specifiers.as_ref().is_some_and(|s| s.is_empty()) {
                    shape.empty_imports.push(decl.span.start);
                }
            }
            Statement::ExportAllDeclaration(_) | Statement::ExportDefaultDeclaration(_) => {
                shape.is_module = true;
            }
            Statement::ExportNamedDeclaration(export) => {
                shape.is_module = true;
                if let Some(Declaration::TSImportEqualsDeclaration(decl)) = &export.declaration
                    && matches!(
                        decl.module_reference,
                        TSModuleReference::ExternalModuleReference(_)
                    )
                {
                    shape.export_import_equals.push(decl.id.name.to_string());
                }
            }
            Statement::TSExportAssignment(_) => {
                shape.is_module = true;
                shape.has_export_assignment = true;
            }
            Statement::TSImportEqualsDeclaration(decl)
                if matches!(
                    decl.module_reference,
                    TSModuleReference::ExternalModuleReference(_)
                ) =>
            {
                shape.is_module = true;
            }
            _ => {}
        }
    }
    shape
}

/// Rewrite `program` to CommonJS. Returns the scoping to hand on, any errors, and
/// the `//# nubCjsExports=` comment to append to the output.
pub fn to_commonjs<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    shape: ModuleShape,
    options: CjsOptions,
) -> (Scoping, Vec<OxcDiagnostic>, String) {
    let scoping = SemanticBuilder::new()
        .build(program)
        .semantic
        .into_scoping();
    // A file with no `import` or `export` is a CommonJS script already: its
    // importers get `module.exports` as Node gives it, so it carries no manifest.
    let manifest_wanted = shape.is_module;
    let mut pass = CjsTransform::new(shape, options);
    let scoping = traverse_mut(&mut pass, allocator, program, scoping, ());
    let manifest = if manifest_wanted {
        pass.manifest()
    } else {
        String::new()
    };
    (scoping, pass.errors, manifest)
}

const CREATE_BINDING: &str = r#"var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));"#;

const SET_MODULE_DEFAULT: &str = r#"var __setModuleDefault = (this && this.__setModuleDefault) || (Object.create ? (function(o, v) {
    Object.defineProperty(o, "default", { enumerable: true, value: v });
}) : function(o, v) {
    o["default"] = v;
});"#;

const IMPORT_STAR: &str = r#"var __importStar = (this && this.__importStar) || (function () {
    var ownKeys = function(o) {
        ownKeys = Object.getOwnPropertyNames || function (o) {
            var ar = [];
            for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k)) ar[ar.length] = k;
            return ar;
        };
        return ownKeys(o);
    };
    return function (mod) {
        if (mod && mod.__esModule) return mod;
        var result = {};
        if (mod != null) for (var k = ownKeys(mod), i = 0; i < k.length; i++) if (k[i] !== "default") __createBinding(result, mod, k[i]);
        __setModuleDefault(result, mod);
        return result;
    };
})();"#;

const EXPORT_STAR: &str = r#"var __exportStar = (this && this.__exportStar) || function(m, exports) {
    for (var p in m) if (p !== "default" && !Object.prototype.hasOwnProperty.call(exports, p)) __createBinding(exports, m, p);
};"#;

const IMPORT_DEFAULT: &str = r#"var __importDefault = (this && this.__importDefault) || function (mod) {
    return (mod && mod.__esModule) ? mod : { "default": mod };
};"#;

/// `import(specifier)` is what `tsc` emits for it under `"module": "commonjs"`: a
/// `require()` a turn later, through `__importStar` under `esModuleInterop`, so it
/// reaches the copy of a package the file's static imports reach. Before anything
/// loads, preload-common `importTarget` picks what gets a real `import()` instead: a
/// URL, a specifier only an import resolves, and an ES module `require()` can't take.
/// Where the file runs from source in Node's ES module loader, every target but JSON
/// and addons is imported; one that loader runs as CommonJS comes back as `{ url }`,
/// whose namespace's `default` is `module.exports`, wrapped as `tsc` would. A parsed
/// data file comes back as `{ data }`, with a `url` where it is imported: the module's
/// `default` is the parsed value, which `DATA` hands to `__importStar` as JSON's
/// `require()` result is, or without `esModuleInterop` the module itself, `default`
/// included. `WRAP` is `__importStar` under `esModuleInterop`, else nothing;
/// `REQUIRE` is the module's `require`, so the load reaches the hooks a `require()`
/// written in the file reaches.
const IMPORT_DYNAMIC: &str = r#"var __importDynamic = function (specifier) {
    var s = `${specifier}`;
    return Promise.resolve().then(function () {
        var target = globalThis[Symbol.for("nub.importTarget")];
        var t = target ? target(REQUIRE, s) : null;
        if (t === null) return WRAP(REQUIRE(s));
        if (typeof t === "string") return import(t);
        if (t.data) {
            var data = function (m) { return DATA; };
            return t.url ? import(t.url).then(data) : data(REQUIRE(s));
        }
        return import(t.url).then(function (ns) { return WRAP(ns.default); });
    });
};"#;

/// The helpers the emit can inline, in the order `tsc` prints them.
#[derive(Clone, Copy)]
enum Helper {
    CreateBinding,
    SetModuleDefault,
    ImportStar,
    ExportStar,
    ImportDefault,
    ImportDynamic,
}

const HELPERS: [(&str, &str); 6] = [
    ("__createBinding", CREATE_BINDING),
    ("__setModuleDefault", SET_MODULE_DEFAULT),
    ("__importStar", IMPORT_STAR),
    ("__exportStar", EXPORT_STAR),
    ("__importDefault", IMPORT_DEFAULT),
    ("__importDynamic", IMPORT_DYNAMIC),
];

/// Where a write to an exported binding lands: the kept local, or `exports.x` for
/// an `export let x`, whose local is gone.
#[derive(Clone, Copy)]
enum Target<'a> {
    Local(&'a str),
    Exports(&'a str),
}

/// A binding a write touched, and the export names to copy it to afterwards.
struct ExportCopy<'a> {
    symbol: SymbolId,
    target: Target<'a>,
    names: Vec<&'a str>,
}

/// One exported local that keeps its binding: the names it is exported as.
struct LiveLocal<'a> {
    symbol: SymbolId,
    names: Vec<&'a str>,
}

struct CjsTransform<'a> {
    shape: ModuleShape,
    interop: bool,
    verbatim: bool,
    keep_dynamic_import: bool,
    /// Package → the expression its `require()` becomes (see `CjsOptions::clobber`).
    clobber: FxHashMap<String, String>,
    /// What the emit writes for the wrapper's `exports` and `require`: those names,
    /// unless the file declares its own at the top, which would capture them.
    exports_name: &'a str,
    require_name: &'a str,
    /// Declarators of an exported binding whose write the copy after their statement
    /// already covers; any other `var` declarator of it is a write that needs one.
    covered_declarators: FxHashSet<Span>,
    /// The export shape for the loader (`//# nubCjsExports=`): every name the module
    /// exports, its own `exports.x` writes and `Object.defineProperty(exports, …)`
    /// calls included, and the sources of its `export *`.
    export_names: Vec<String>,
    star_sources: Vec<String>,
    /// Every name the file already uses, plus the ones this pass generated.
    taken: FxHashSet<String>,
    counters: FxHashMap<String, u32>,
    /// Import specifier → (module binding, imported name).
    imports: FxHashMap<SymbolId, (&'a str, &'a str)>,
    namespace_imports: FxHashSet<SymbolId>,
    /// The module binding each `import` statement gets, by statement index.
    import_bindings: Vec<Option<&'a str>>,
    /// `export const x` locals, which become `exports.x` everywhere.
    exported_vars: FxHashMap<SymbolId, &'a str>,
    /// The other names an `export let x` is exported as (`export { x as alias }`).
    var_aliases: FxHashMap<SymbolId, Vec<&'a str>>,
    live: Vec<LiveLocal<'a>>,
    live_index: FxHashMap<SymbolId, usize>,
    /// The import statement that binds each imported local, by statement index.
    import_statement: FxHashMap<SymbolId, usize>,
    /// `export { x }` of an imported `x`, emitted after that import's `require()`.
    after_import: FxHashMap<usize, Vec<String>>,
    /// Temporaries a postfix update needs, declared as one `var` at the top.
    temps: Vec<&'a str>,
    /// Each helper's name in this file, once something uses it.
    helpers: [Option<&'a str>; HELPERS.len()],
    errors: Vec<OxcDiagnostic>,
}

impl<'a> CjsTransform<'a> {
    fn new(shape: ModuleShape, options: CjsOptions) -> Self {
        Self {
            shape,
            interop: options.es_module_interop,
            verbatim: options.verbatim_module_syntax,
            keep_dynamic_import: options.keep_dynamic_import,
            clobber: options.clobber.into_iter().collect(),
            exports_name: "exports",
            require_name: "require",
            covered_declarators: FxHashSet::default(),
            export_names: Vec::new(),
            star_sources: Vec::new(),
            taken: FxHashSet::default(),
            counters: FxHashMap::default(),
            imports: FxHashMap::default(),
            namespace_imports: FxHashSet::default(),
            import_bindings: Vec::new(),
            exported_vars: FxHashMap::default(),
            var_aliases: FxHashMap::default(),
            live: Vec::new(),
            live_index: FxHashMap::default(),
            import_statement: FxHashMap::default(),
            after_import: FxHashMap::default(),
            temps: Vec::new(),
            helpers: [None; HELPERS.len()],
            errors: Vec::new(),
        }
    }

    /// `tsc`'s generated name for a module binding: the specifier's last path
    /// segment with every non-word character replaced (`node:path` → `node_path`),
    /// then `_1`, `_2`, … until it collides with nothing in the file.
    fn unique(&mut self, base: &str, ast: AstBuilder<'a>) -> &'a str {
        let base = if base.is_empty() { "module" } else { base };
        let mut n = self.counters.get(base).copied().unwrap_or(0);
        loop {
            n += 1;
            let candidate = format!("{base}_{n}");
            if self.taken.insert(candidate.clone()) {
                self.counters.insert(base.to_string(), n);
                return ast.allocator.alloc_str(&candidate);
            }
        }
    }

    /// `_a`, `_b`, … as `tsc` names its temporaries, skipping names the file uses.
    fn temp(&mut self, ast: AstBuilder<'a>) -> &'a str {
        let name = (b'a'..=b'z')
            .map(|c| format!("_{}", c as char))
            .find(|name| !self.taken.contains(name));
        let name = match name {
            Some(name) => {
                self.taken.insert(name.clone());
                ast.allocator.alloc_str(&name)
            }
            None => self.unique("_tmp", ast),
        };
        self.temps.push(name);
        name
    }

    /// The helper's name, `__importStar` unless the file already uses it, and the
    /// helpers it calls.
    fn helper(&mut self, helper: Helper, ast: AstBuilder<'a>) -> &'a str {
        if let Some(name) = self.helpers[helper as usize] {
            return name;
        }
        let canonical = HELPERS[helper as usize].0;
        let name = if self.taken.insert(canonical.to_string()) {
            ast.allocator.alloc_str(canonical)
        } else {
            self.unique(canonical, ast)
        };
        self.helpers[helper as usize] = Some(name);
        match helper {
            Helper::ImportStar => {
                self.helper(Helper::CreateBinding, ast);
                self.helper(Helper::SetModuleDefault, ast);
            }
            Helper::ExportStar => {
                self.helper(Helper::CreateBinding, ast);
            }
            Helper::ImportDynamic if self.interop => {
                self.helper(Helper::ImportStar, ast);
            }
            _ => {}
        }
        name
    }

    /// The used helpers' source, each under the name `helper` gave it.
    fn helper_source(&self) -> String {
        let mut out = String::new();
        for (i, &(_, text)) in HELPERS.iter().enumerate() {
            if self.helpers[i].is_none() {
                continue;
            }
            let mut text = text.to_string();
            if i == Helper::ImportDynamic as usize {
                // The canonical name, which the renaming below then maps.
                let wrap = if self.interop {
                    HELPERS[Helper::ImportStar as usize].0
                } else {
                    ""
                };
                let data = if self.interop {
                    format!("{wrap}(m.default)")
                } else {
                    "m".to_string()
                };
                text = text
                    .replace("WRAP", wrap)
                    .replace("DATA", &data)
                    .replace("REQUIRE", self.require_name);
            }
            for (j, &(canonical, _)) in HELPERS.iter().enumerate() {
                if let Some(name) = self.helpers[j]
                    && name != canonical
                {
                    text = text.replace(canonical, name);
                }
            }
            out.push_str(&text);
            out.push('\n');
        }
        out
    }

    fn add_live(&mut self, symbol: SymbolId, name: &'a str) {
        if let Some(&i) = self.live_index.get(&symbol) {
            self.live[i].names.push(name);
        } else {
            self.live_index.insert(symbol, self.live.len());
            self.live.push(LiveLocal {
                symbol,
                names: vec![name],
            });
        }
    }

    /// The expression standing in for a package Nub answers with a runtime global,
    /// keyed by package name as the ES module resolver keys it.
    fn clobbered(&self, source: &str) -> Option<&str> {
        let bare = if source.starts_with('@') {
            source.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
        } else {
            source.split('/').next().unwrap_or(source).to_string()
        };
        self.clobber.get(&bare).map(String::as_str)
    }

    /// What a static import of `source` loads: `require(source)`, the clobbered
    /// package's stand-in, or, for an import attribute `type` other than `json`,
    /// Nub's load of the file as that type (preload-common `requireTyped`). `json`
    /// is what `require()` of a `.json` file already gives.
    fn require_text(&self, source: &str, ty: Option<&str>) -> String {
        if let Some(ty) = ty.filter(|&ty| ty != "json") {
            return format!(
                "globalThis[Symbol.for(\"nub.requireTyped\")]({}, {}, {})",
                self.require_name,
                js_string(source),
                js_string(ty)
            );
        }
        match self.clobbered(source) {
            Some(expression) => format!("({expression})"),
            None => format!("{}({})", self.require_name, js_string(source)),
        }
    }

    /// `var require_1 = arguments[1];` for each wrapper parameter the file shadows.
    fn alias_source(&self) -> String {
        let mut out = String::new();
        if self.exports_name != "exports" {
            out.push_str(&format!("var {} = arguments[0];\n", self.exports_name));
        }
        if self.require_name != "require" {
            out.push_str(&format!("var {} = arguments[1];\n", self.require_name));
        }
        out
    }

    /// The `exports` names a write to `symbol` must reach, or `None` if it is not
    /// exported: `x` and its aliases for an `export var x`, every name for a kept
    /// local.
    fn export_names_of(&self, symbol: SymbolId) -> Option<Vec<&'a str>> {
        if let Some(&name) = self.exported_vars.get(&symbol) {
            let mut names = vec![name];
            names.extend(self.var_aliases.get(&symbol).into_iter().flatten().copied());
            return Some(names);
        }
        self.live_index
            .get(&symbol)
            .map(|&i| self.live[i].names.clone())
    }

    fn note_export(&mut self, name: &str) {
        if !self.export_names.iter().any(|n| n == name) {
            self.export_names.push(name.to_string());
        }
    }

    /// The `//# nubCjsExports=` comment: the names `exports` carries and the sources
    /// of `export *`, or `export =`'s replacement of `module.exports`.
    fn manifest(&self) -> String {
        let names: Vec<String> = self.export_names.iter().map(|n| js_string(n)).collect();
        let stars: Vec<String> = self.star_sources.iter().map(|n| js_string(n)).collect();
        format!(
            "//# nubCjsExports={{\"names\":[{}],\"stars\":[{}],\"assign\":{}}}",
            names.join(","),
            stars.join(","),
            self.shape.has_export_assignment
        )
    }

    fn error(&mut self, message: &str, span: Span) {
        self.errors
            .push(OxcDiagnostic::error(message.to_string()).with_label(span));
    }
}

fn module_base_name(specifier: &str) -> String {
    let normalized = specifier.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let mut out = String::with_capacity(base.len() + 1);
    for (i, c) in base.chars().enumerate() {
        if i == 0 && c.is_ascii_digit() {
            out.push('_');
        }
        out.push(if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        });
    }
    out
}

fn reference_symbol(ident: &IdentifierReference<'_>, ctx: &Ctx<'_>) -> Option<SymbolId> {
    ident
        .reference_id
        .get()
        .and_then(|id| ctx.scoping().get_reference(id).symbol_id())
}

/// The name an `exports.x = …` or `module.exports.x = …` the file writes itself
/// gives the module: Node's CommonJS export detection finds it in `tsc`'s output,
/// so an ES module's import of it does here too.
fn assigned_export<'a>(target: &AssignmentTarget<'a>, ctx: &Ctx<'a>) -> Option<&'a str> {
    let member = target.as_member_expression()?;
    is_exports(member.object(), ctx)
        .then(|| member.static_property_name())
        .flatten()
}

/// The source of a `module.exports = require("x")` the file writes itself, which
/// Node's export detection reads as a re-export of everything `x` exports.
fn reexported<'a>(assign: &AssignmentExpression<'a>, ctx: &Ctx<'a>) -> Option<&'a str> {
    let member = assign.left.as_member_expression()?;
    if member.static_property_name() != Some("exports")
        || !is_global(member.object(), "module", ctx)
    {
        return None;
    }
    let Expression::CallExpression(call) = &assign.right else {
        return None;
    };
    let [Argument::StringLiteral(source)] = &call.arguments[..] else {
        return None;
    };
    is_global(&call.callee, "require", ctx).then(|| source.value.as_str())
}

/// The name an `Object.defineProperty(exports, "x", …)` the file writes itself gives
/// the module, when Node's CommonJS export detection reads its descriptor.
fn defined_export<'a>(call: &CallExpression<'a>, ctx: &Ctx<'a>) -> Option<&'a str> {
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return None;
    };
    if callee.property.name != "defineProperty" || !is_global(&callee.object, "Object", ctx) {
        return None;
    }
    let [
        target,
        Argument::StringLiteral(name),
        Argument::ObjectExpression(descriptor),
    ] = &call.arguments[..]
    else {
        return None;
    };
    (detected_descriptor(descriptor) && is_exports(target.as_expression()?, ctx))
        .then(|| name.value.as_str())
}

/// The descriptors Node's export detection reads (cjs-module-lexer), keys written
/// as bare names: after an optional `enumerable: true`, a `value: …` whatever
/// follows it, or a getter that ends the descriptor and only returns an identifier
/// or a named property of one. Any other getter may run code, so Node leaves its
/// name out and never calls it.
fn detected_descriptor(descriptor: &ObjectExpression<'_>) -> bool {
    let property = |i: usize| match descriptor.properties.get(i) {
        Some(ObjectPropertyKind::ObjectProperty(property))
            if !property.computed
                && !property.shorthand
                && matches!(property.kind, PropertyKind::Init) =>
        {
            Some(&**property)
        }
        _ => None,
    };
    let named = |i: usize, name: &str| {
        property(i)
            .filter(|p| matches!(&p.key, PropertyKey::StaticIdentifier(key) if key.name == name))
    };
    let enumerable = named(0, "enumerable")
        .is_some_and(|p| !p.method && matches!(&p.value, Expression::BooleanLiteral(b) if b.value));
    let at = usize::from(enumerable);
    named(at, "value").is_some_and(|value| !value.method)
        || (descriptor.properties.len() == at + 1
            && named(at, "get").is_some_and(|get| plain_getter(&get.value)))
}

/// `function () { return x; }`, or `return x.y` / `return x["y"]`, `this` for `x` too: no parameters, no
/// directive, not async or a generator.
fn plain_getter(value: &Expression<'_>) -> bool {
    let Expression::FunctionExpression(function) = value else {
        return false;
    };
    if function.r#async
        || function.generator
        || !function.params.items.is_empty()
        || function.params.rest.is_some()
    {
        return false;
    }
    let Some(body) = &function.body else {
        return false;
    };
    let [Statement::ReturnStatement(ret)] = &body.statements[..] else {
        return false;
    };
    if !body.directives.is_empty() {
        return false;
    }
    // The lexer reads `this` as one more identifier.
    let receiver = |expr: &Expression<'_>| {
        matches!(
            expr,
            Expression::Identifier(_) | Expression::ThisExpression(_)
        )
    };
    match &ret.argument {
        Some(argument) if receiver(argument) => true,
        Some(Expression::StaticMemberExpression(member)) => {
            !member.optional && receiver(&member.object)
        }
        Some(Expression::ComputedMemberExpression(member)) => {
            !member.optional
                && receiver(&member.object)
                && matches!(member.expression, Expression::StringLiteral(_))
        }
        _ => false,
    }
}

/// `exports` or `module.exports`, the wrapper's own rather than a binding the file
/// declares.
fn is_exports(expr: &Expression<'_>, ctx: &Ctx<'_>) -> bool {
    is_global(expr, "exports", ctx)
        || expr.as_member_expression().is_some_and(|member| {
            member.static_property_name() == Some("exports")
                && is_global(member.object(), "module", ctx)
        })
}

fn is_global(expr: &Expression<'_>, name: &str, ctx: &Ctx<'_>) -> bool {
    let Expression::Identifier(id) = expr else {
        return false;
    };
    id.name == name && reference_symbol(id, ctx).is_none()
}

fn binding_symbol(ident: &BindingIdentifier<'_>) -> Option<SymbolId> {
    ident.symbol_id.get()
}

fn collect_bound<'p, 'a>(
    pattern: &'p BindingPattern<'a>,
    out: &mut Vec<&'p BindingIdentifier<'a>>,
) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_bound(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_bound(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                collect_bound(elem, out);
            }
            if let Some(rest) = &arr.rest {
                collect_bound(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => collect_bound(&assign.left, out),
    }
}

/// The symbols a top-level statement declares for module scope.
fn declared_symbols(stmt: &Statement<'_>, out: &mut Vec<SymbolId>) {
    let mut ids = Vec::new();
    let from_declaration = |decl: &Declaration<'_>, ids: &mut Vec<SymbolId>| match decl {
        Declaration::VariableDeclaration(var) => {
            let mut bound = Vec::new();
            for d in &var.declarations {
                collect_bound(&d.id, &mut bound);
            }
            ids.extend(bound.iter().filter_map(|id| binding_symbol(id)));
        }
        Declaration::FunctionDeclaration(f) => {
            ids.extend(f.id.as_ref().and_then(binding_symbol));
        }
        Declaration::ClassDeclaration(c) => {
            ids.extend(c.id.as_ref().and_then(binding_symbol));
        }
        _ => {}
    };
    match stmt {
        Statement::VariableDeclaration(_)
        | Statement::FunctionDeclaration(_)
        | Statement::ClassDeclaration(_) => {
            if let Some(decl) = stmt.as_declaration() {
                from_declaration(decl, &mut ids);
            }
        }
        Statement::ExportNamedDeclaration(export) => {
            if let Some(decl) = &export.declaration {
                from_declaration(decl, &mut ids);
            }
        }
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                ids.extend(f.id.as_ref().and_then(binding_symbol));
            }
            ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                ids.extend(c.id.as_ref().and_then(binding_symbol));
            }
            _ => {}
        },
        _ => {}
    }
    out.extend(ids);
}

/// `object.name`, or `object["name"]` for a name that is not an identifier.
fn member_text(object: &str, name: &str) -> String {
    if is_identifier_name(name) {
        format!("{object}.{name}")
    } else {
        format!("{object}[{}]", js_string(name))
    }
}

fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn member_expression<'a>(
    span: Span,
    object: &'a str,
    name: &'a str,
    ast: AstBuilder<'a>,
) -> MemberExpression<'a> {
    let object = Expression::new_identifier(SPAN, object, &ast);
    if is_identifier_name(name) {
        MemberExpression::new_static_member_expression(
            span,
            object,
            IdentifierName::new(SPAN, name, &ast),
            false,
            &ast,
        )
    } else {
        let key = Expression::new_string_literal(SPAN, name, None, &ast);
        MemberExpression::new_computed_member_expression(span, object, key, false, &ast)
    }
}

/// `(0, callee)` where the reference is called, so the module is not `this`.
fn unbind_if_called<'a>(expr: Expression<'a>, ctx: &Ctx<'a>) -> Expression<'a> {
    if matches!(
        ctx.parent(),
        Ancestor::CallExpressionCallee(_) | Ancestor::TaggedTemplateExpressionTag(_)
    ) {
        let span = expr.span();
        let zero = Expression::new_numeric_literal(SPAN, 0.0, None, NumberBase::Decimal, ctx);
        Expression::new_sequence_expression(span, ArenaVec::from_array_in([zero, expr], ctx), ctx)
    } else {
        expr
    }
}

/// Points every span of a generated statement at the first byte of the code it
/// replaces. Codegen maps a node through its span, and a one-byte span sits
/// inside no comment range, so no source comment is printed twice.
struct PinSpans(Span);

impl<'a> VisitMut<'a> for PinSpans {
    fn visit_span(&mut self, span: &mut Span) {
        *span = self.0;
    }
}

/// Codegen records the one-byte slice under a pinned identifier as its original
/// name, and Node prints a mapping's name as a stack frame's function name. The
/// pass renames nothing it keeps a span for, so the output's names are dropped.
///
/// Each generated line that a mapped line at column 0 follows also gets a mapping
/// at its own end, to where that next line starts. Node's test coverage looks up a
/// range starting exactly at a line start on the line before it (its line search
/// takes the boundary as either line) and then maps that line's last mapping: the
/// `export` keyword `tsc`'s emit removes puts every exported function at column 0,
/// which made an uncovered function's coverage reach back over the lines above it.
pub fn drop_names<'m>(
    map: oxc_sourcemap::SourceMap<'m>,
    code: &str,
) -> oxc_sourcemap::SourceMap<'m> {
    let mut parts = map.into_parts();
    parts.names.clear();
    parts.token_chunks = None;
    let line_ends: Vec<u32> = code
        .split('\n')
        .map(|line| line.encode_utf16().count() as u32)
        .collect();
    let mut tokens = Vec::with_capacity(parts.tokens.len() * 2);
    let mut i = 0;
    while i < parts.tokens.len() {
        let t = &parts.tokens[i];
        let line = t.get_dst_line();
        // The tokens of this line, then a line-end token if the next mapped line
        // starts at column 0 right after it.
        let mut j = i;
        while j < parts.tokens.len() && parts.tokens[j].get_dst_line() == line {
            let t = &parts.tokens[j];
            tokens.push(oxc_sourcemap::Token::new(
                t.get_dst_line(),
                t.get_dst_col(),
                t.get_src_line(),
                t.get_src_col(),
                t.get_source_id(),
                None,
            ));
            j += 1;
        }
        if let Some(next) = parts.tokens.get(j)
            && next.get_dst_col() == 0
            && next.get_dst_line() > 0
        {
            let before = next.get_dst_line() - 1;
            let end = line_ends.get(before as usize).copied().unwrap_or(0);
            let last = tokens.last().map(|t| (t.get_dst_line(), t.get_dst_col()));
            if last.is_none_or(|(l, c)| (l, c) < (before, end)) {
                tokens.push(oxc_sourcemap::Token::new(
                    before,
                    end,
                    next.get_src_line(),
                    next.get_src_col(),
                    next.get_source_id(),
                    None,
                ));
            }
        }
        i = j;
    }
    parts.tokens = tokens.into_boxed_slice();
    oxc_sourcemap::SourceMap::from_parts(parts)
}

/// Parse a generated expression into the program's arena, pinned to `span`.
fn parse_expression<'a>(text: &str, span: Span, ast: AstBuilder<'a>) -> Expression<'a> {
    match parse_statements(&format!("({text});"), span, ast).pop() {
        Some(Statement::ExpressionStatement(statement)) => statement.unbox().expression,
        _ => unreachable!("an expression statement parses as one"),
    }
}

/// Parse generated statements into the program's arena. Their own spans would
/// index the snippet, not the source, so each is pinned to `span`, which ties the
/// generated lines to the code they came from in the source map.
fn parse_statements<'a>(
    text: &str,
    span: Span,
    ast: AstBuilder<'a>,
) -> ArenaVec<'a, Statement<'a>> {
    let text = ast.allocator.alloc_str(text);
    let ret = Parser::new(ast.allocator, text, SourceType::cjs()).parse();
    let mut program = ret.program;
    let pin = if span.is_empty() {
        SPAN
    } else {
        Span::new(span.start, span.start + 1)
    };
    PinSpans(pin).visit_program(&mut program);
    let mut body = program.body;
    if let Some(first) = body.first_mut() {
        *first.span_mut() = span;
    }
    body
}

impl<'a> Traverse<'a, ()> for CjsTransform<'a> {
    fn enter_program(&mut self, program: &mut Program<'a>, ctx: &mut Ctx<'a>) {
        let scoping = ctx.scoping();
        self.taken
            .extend(scoping.symbol_names().map(str::to_string));
        self.taken.extend(
            scoping
                .root_unresolved_references()
                .keys()
                .map(|k| k.as_str().to_string()),
        );
        self.import_bindings = vec![None; program.body.len()];

        // A top-level `require` or `exports` of the file's own would capture the emit's
        // calls and writes, so those reach the wrapper's through `arguments`, which no
        // strict-mode binding can shadow.
        if ctx.scoping().get_root_binding("require".into()).is_some() {
            self.require_name = self.unique("require", ctx.ast);
        }
        if ctx.scoping().get_root_binding("exports".into()).is_some() {
            self.exports_name = self.unique("exports", ctx.ast);
        }

        // The declarators whose write the copy after their statement already covers:
        // an `export var`'s own, and for any other binding, those of the statement
        // that first declares it (where `exit_program` puts the copy).
        let mut seen = FxHashSet::default();
        for stmt in &program.body {
            let (declaration, exported) = match stmt {
                Statement::VariableDeclaration(var) => (Some(&**var), false),
                Statement::ExportNamedDeclaration(export) => match &export.declaration {
                    Some(Declaration::VariableDeclaration(var)) => (Some(&**var), true),
                    _ => (None, false),
                },
                _ => (None, false),
            };
            for d in declaration.iter().flat_map(|var| var.declarations.iter()) {
                let mut bound = Vec::new();
                collect_bound(&d.id, &mut bound);
                for id in bound {
                    if let Some(symbol) = binding_symbol(id)
                        && (exported || !seen.contains(&symbol))
                    {
                        self.covered_declarators.insert(id.span);
                    }
                }
            }
            let mut declared = Vec::new();
            declared_symbols(stmt, &mut declared);
            seen.extend(declared);
        }

        // Imports first: `export { x }` may come before the `import` that binds `x`.
        for (i, stmt) in program.body.iter().enumerate() {
            let Statement::ImportDeclaration(decl) = stmt else {
                continue;
            };
            if let Some(phase) = decl.phase {
                let what = if matches!(phase, ImportPhase::Source) {
                    "source"
                } else {
                    "defer"
                };
                self.error(
                    &format!(
                        "`import {what}` cannot be compiled to CommonJS. This file compiles to CommonJS because its tsconfig.json sets \"module\": \"commonjs\"."
                    ),
                    decl.span,
                );
                continue;
            }
            let Some(specifiers) = &decl.specifiers else {
                continue;
            };
            if specifiers.is_empty() {
                continue;
            }
            let namespace = specifiers.iter().find_map(|s| match s {
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => Some(&ns.local),
                _ => None,
            });
            let binding: &'a str = match namespace {
                Some(local) => {
                    if let Some(symbol) = binding_symbol(local) {
                        self.namespace_imports.insert(symbol);
                        self.import_statement.insert(symbol, i);
                    }
                    local.name.as_str()
                }
                None => {
                    let base = module_base_name(decl.source.value.as_str());
                    self.unique(&base, ctx.ast)
                }
            };
            for spec in specifiers {
                let (local, imported): (&BindingIdentifier<'a>, &'a str) = match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        (&s.local, s.imported.name().as_str())
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => (&s.local, "default"),
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => continue,
                };
                if let Some(symbol) = binding_symbol(local) {
                    self.imports.insert(symbol, (binding, imported));
                    self.import_statement.insert(symbol, i);
                }
            }
            self.import_bindings[i] = Some(binding);
        }

        for stmt in &program.body {
            match stmt {
                Statement::ExportNamedDeclaration(decl) if decl.source.is_none() => {
                    if let Some(declaration) = &decl.declaration {
                        match declaration {
                            Declaration::VariableDeclaration(var) => {
                                for d in &var.declarations {
                                    if let BindingPattern::BindingIdentifier(id) = &d.id {
                                        if let Some(symbol) = binding_symbol(id) {
                                            self.exported_vars.insert(symbol, id.name.as_str());
                                        }
                                    } else {
                                        let mut bound = Vec::new();
                                        collect_bound(&d.id, &mut bound);
                                        for id in bound {
                                            if let Some(symbol) = binding_symbol(id) {
                                                self.add_live(symbol, id.name.as_str());
                                            }
                                        }
                                    }
                                }
                            }
                            Declaration::FunctionDeclaration(f) => {
                                if let Some(id) = &f.id
                                    && let Some(symbol) = binding_symbol(id)
                                {
                                    self.add_live(symbol, id.name.as_str());
                                }
                            }
                            Declaration::ClassDeclaration(c) => {
                                if let Some(id) = &c.id
                                    && let Some(symbol) = binding_symbol(id)
                                {
                                    self.add_live(symbol, id.name.as_str());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(decl) => {
                    let id = match &decl.declaration {
                        ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.as_ref(),
                        ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
                        _ => None,
                    };
                    if let Some(symbol) = id.and_then(binding_symbol) {
                        self.add_live(symbol, "default");
                    }
                }
                _ => {}
            }
        }

        // `export { x }` lists, after every declaration-site export is known.
        for stmt in &program.body {
            let Statement::ExportNamedDeclaration(decl) = stmt else {
                continue;
            };
            if decl.source.is_some() || decl.declaration.is_some() {
                continue;
            }
            for spec in &decl.specifiers {
                let ModuleExportName::IdentifierReference(local) = &spec.local else {
                    continue;
                };
                let Some(symbol) = reference_symbol(local, ctx) else {
                    continue;
                };
                let exported = spec.exported.name().as_str();
                if let Some(&at) = self.import_statement.get(&symbol) {
                    // `tsc` re-exports a named import live, a default import or a
                    // namespace by value, straight after the import binds it.
                    let line = match self.imports.get(&symbol) {
                        Some(&(binding, imported)) if imported != "default" => format!(
                            "Object.defineProperty({}, {}, {{ enumerable: true, get: function () {{ return {}; }} }});",
                            self.exports_name,
                            js_string(exported),
                            member_text(binding, imported)
                        ),
                        Some(&(binding, imported)) => format!(
                            "{} = {};",
                            member_text(self.exports_name, exported),
                            member_text(binding, imported)
                        ),
                        None => format!(
                            "{} = {};",
                            member_text(self.exports_name, exported),
                            local.name.as_str()
                        ),
                    };
                    self.after_import.entry(at).or_default().push(line);
                    continue;
                }
                if let Some(&primary) = self.exported_vars.get(&symbol) {
                    if exported != primary {
                        self.var_aliases.entry(symbol).or_default().push(exported);
                    }
                    continue;
                }
                self.add_live(symbol, exported);
            }
        }
    }

    fn enter_expression(&mut self, expr: &mut Expression<'a>, ctx: &mut Ctx<'a>) {
        let Expression::Identifier(ident) = expr else {
            return;
        };
        let Some(symbol) = reference_symbol(ident, ctx) else {
            return;
        };
        let span = ident.span;
        let member = if let Some(&(binding, imported)) = self.imports.get(&symbol) {
            member_expression(span, binding, imported, ctx.ast)
        } else if let Some(&name) = self.exported_vars.get(&symbol) {
            member_expression(span, self.exports_name, name, ctx.ast)
        } else {
            return;
        };
        *expr = unbind_if_called(Expression::from(member), ctx);
    }

    fn exit_expression(&mut self, expr: &mut Expression<'a>, ctx: &mut Ctx<'a>) {
        if let Expression::CallExpression(call) = expr
            && let Some(name) = defined_export(call, ctx)
        {
            self.note_export(name);
        }
        match expr {
            Expression::ImportExpression(import)
                if !self.keep_dynamic_import
                    && import.phase.is_none()
                    && import.options.is_none() =>
            {
                let span = import.span;
                // A package Nub answers with a runtime global is that global here too,
                // as in a static import, since `require()` can't load it.
                let stand_in = match &import.source {
                    Expression::StringLiteral(source) => self.clobbered(source.value.as_str()),
                    _ => None,
                };
                if let Some(stand_in) = stand_in {
                    let text =
                        format!("Promise.resolve().then(function () {{ return ({stand_in}); }})");
                    *expr = parse_expression(&text, span, ctx.ast);
                    return;
                }
                let helper = self.helper(Helper::ImportDynamic, ctx.ast);
                let mut arguments = ArenaVec::with_capacity_in(1, &ctx.ast);
                arguments.push(Argument::from(import.source.take_in(&ctx.ast)));
                *expr = Expression::new_call_expression(
                    span,
                    Expression::new_identifier(SPAN, helper, ctx),
                    NONE,
                    arguments,
                    false,
                    ctx,
                );
            }
            // An ES module's top-level `this` is `undefined`; the CommonJS wrapper's
            // is `module.exports`. A class's computed keys, `extends` and decorators
            // run in the enclosing scope, so only its member values bind `this`.
            Expression::ThisExpression(this)
                if self.shape.is_module
                    && !ctx.ancestors().any(|a| {
                        matches!(
                            a,
                            Ancestor::FunctionParams(_)
                                | Ancestor::FunctionBody(_)
                                | Ancestor::PropertyDefinitionValue(_)
                                | Ancestor::AccessorPropertyValue(_)
                                | Ancestor::StaticBlockBody(_)
                        )
                    }) =>
            {
                let span = this.span;
                *expr = Expression::new_void_0(span, ctx);
            }
            Expression::AssignmentExpression(assign) => {
                if assign.operator == AssignmentOperator::Assign {
                    if let Some(name) = assigned_export(&assign.left, ctx) {
                        self.note_export(name);
                    } else if let Some(source) = reexported(assign, ctx)
                        && !self.star_sources.iter().any(|s| s == source)
                    {
                        self.star_sources.push(source.to_string());
                    }
                }
                let simple = matches!(assign.left, AssignmentTarget::AssignmentTargetIdentifier(_));
                // `x = () => {}` names the function `x`; once `x` is `exports.x` the
                // assignment no longer would, so the value is named explicitly.
                let named = match &assign.left {
                    AssignmentTarget::AssignmentTargetIdentifier(id)
                        if matches!(
                            assign.operator,
                            AssignmentOperator::Assign
                                | AssignmentOperator::LogicalAnd
                                | AssignmentOperator::LogicalOr
                                | AssignmentOperator::LogicalNullish
                        ) && assign.right.is_anonymous_function_definition()
                            && reference_symbol(id, ctx)
                                .is_some_and(|symbol| self.exported_vars.contains_key(&symbol)) =>
                    {
                        Some(id.name.as_str())
                    }
                    _ => None,
                };
                let mut copies = Vec::new();
                self.rewrite_target(&mut assign.left, &mut copies, ctx);
                if let Some(name) = named {
                    let value = assign.right.take_in(&ctx.ast);
                    assign.right = named_value(name, value, ctx.ast);
                }
                if copies.is_empty() {
                    return;
                }
                let span = assign.span;
                if simple {
                    // `exports.alias = exports.x = x = v` keeps the expression's value.
                    let names = copies.pop().map(|c| c.names).unwrap_or_default();
                    let mut value = expr.take_in(&ctx.ast);
                    for name in names.iter().rev() {
                        value = assign_to_exports(span, self.exports_name, name, value, ctx.ast);
                    }
                    *expr = value;
                    return;
                }
                // A destructuring assignment: copy each binding it wrote afterwards,
                // keeping its value (the right-hand side) where something reads it.
                let temp = (!value_unused(ctx)).then(|| self.temp(ctx.ast));
                let mut value = expr.take_in(&ctx.ast);
                if let Some(temp) = temp {
                    value = assign_to_local(span, temp, value, ctx.ast);
                }
                let mut items = ArenaVec::with_capacity_in(copies.len() + 2, &ctx.ast);
                items.push(value);
                for copy in &copies {
                    items.push(copy_expression(copy, self.exports_name, ctx.ast));
                }
                if let Some(temp) = temp {
                    items.push(Expression::new_identifier(SPAN, temp, ctx));
                }
                *expr = Expression::new_sequence_expression(span, items, ctx);
            }
            Expression::UpdateExpression(update) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &update.argument
                else {
                    return;
                };
                let Some(symbol) = reference_symbol(id, ctx) else {
                    return;
                };
                let Some((target, names)) = self.write_plan(symbol, id.name.as_str()) else {
                    return;
                };
                if let Target::Exports(name) = target {
                    let member = member_expression(id.span, self.exports_name, name, ctx.ast);
                    update.argument = SimpleAssignmentTarget::from(member);
                }
                if names.is_empty() {
                    return;
                }
                let span = update.span;
                let prefix = update.prefix;
                // A postfix update copies the new value to `exports`, and where its
                // own value is read, a temporary keeps the old one, as `tsc` does:
                // `(exports.x = (_a = x++, x), _a)`.
                let temp = (!prefix && !value_unused(ctx)).then(|| self.temp(ctx.ast));
                let mut original = expr.take_in(&ctx.ast);
                if let Some(temp) = temp {
                    original = assign_to_local(span, temp, original, ctx.ast);
                }
                let mut value = if prefix {
                    original
                } else {
                    Expression::new_sequence_expression(
                        span,
                        ArenaVec::from_array_in(
                            [original, read_target(target, self.exports_name, ctx.ast)],
                            ctx,
                        ),
                        ctx,
                    )
                };
                for name in names.iter().rev() {
                    value = assign_to_exports(span, self.exports_name, name, value, ctx.ast);
                }
                if let Some(temp) = temp {
                    let read = Expression::new_identifier(SPAN, temp, ctx);
                    value = Expression::new_sequence_expression(
                        span,
                        ArenaVec::from_array_in([value, read], ctx),
                        ctx,
                    );
                }
                *expr = value;
            }
            _ => {}
        }
    }

    fn exit_for_in_statement(&mut self, stmt: &mut ForInStatement<'a>, ctx: &mut Ctx<'a>) {
        self.copy_after_loop_head(&mut stmt.left, &mut stmt.body, ctx);
    }

    /// A `var` declarator of an exported binding other than the one its statement's
    /// copy covers writes the binding: `var x = (exports.x = v)`.
    fn exit_variable_declarator(&mut self, decl: &mut VariableDeclarator<'a>, ctx: &mut Ctx<'a>) {
        if decl.kind != VariableDeclarationKind::Var || decl.init.is_none() {
            return;
        }
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            return;
        };
        if self.covered_declarators.contains(&id.span) {
            return;
        }
        let Some(symbol) = binding_symbol(id) else {
            return;
        };
        let local = id.name.as_str();
        let Some(names) = self.export_names_of(symbol) else {
            return;
        };
        let Some(mut value) = decl.init.take() else {
            return;
        };
        if value.is_anonymous_function_definition() {
            value = named_value(local, value, ctx.ast);
        }
        let span = value.span();
        for name in names.iter().rev() {
            value = assign_to_exports(span, self.exports_name, name, value, ctx.ast);
        }
        decl.init = Some(value);
    }

    fn exit_for_of_statement(&mut self, stmt: &mut ForOfStatement<'a>, ctx: &mut Ctx<'a>) {
        self.copy_after_loop_head(&mut stmt.left, &mut stmt.body, ctx);
    }

    fn exit_program(&mut self, program: &mut Program<'a>, ctx: &mut Ctx<'a>) {
        let ast = ctx.ast;
        if !self.shape.is_module {
            let mut preamble = self.alias_source();
            preamble.push_str(&self.helper_source());
            if !preamble.is_empty() {
                program
                    .body
                    .splice(0..0, parse_statements(&preamble, SPAN, ast));
            }
            return;
        }

        let old = program.body.take_in(&ast);
        let exports = self.exports_name;

        // Where each kept local is copied to `exports`: hoisted for a function, else
        // straight after the top-level statement that declares it.
        let mut declared_at: FxHashMap<SymbolId, usize> = FxHashMap::default();
        for (i, stmt) in old.iter().enumerate() {
            let mut symbols = Vec::new();
            declared_symbols(stmt, &mut symbols);
            for symbol in symbols {
                declared_at.entry(symbol).or_insert(i);
            }
        }
        let scoping = ctx.scoping();
        let statement_declaring = |symbol: SymbolId| -> Option<usize> {
            declared_at.get(&symbol).copied().or_else(|| {
                let span = scoping.symbol_span(symbol);
                if span.is_empty() {
                    return None;
                }
                old.iter()
                    .position(|s| s.span().start <= span.start && span.end <= s.span().end)
            })
        };
        let mut hoisted: Vec<String> = Vec::new();
        let mut after: FxHashMap<usize, Vec<String>> = FxHashMap::default();
        let mut trailing: Vec<String> = Vec::new();
        let mut function_exports: FxHashSet<&'a str> = FxHashSet::default();
        let mut exported: Vec<&'a str> = Vec::new();
        for live in &self.live {
            let local = scoping.symbol_name(live.symbol);
            let is_function = scoping.symbol_flags(live.symbol).is_function();
            for &name in &live.names {
                exported.push(name);
                let line = format!("{} = {local};", member_text(exports, name));
                if is_function {
                    function_exports.insert(name);
                    hoisted.push(line);
                } else if let Some(i) = statement_declaring(live.symbol) {
                    after.entry(i).or_default().push(line);
                } else {
                    trailing.push(line);
                }
            }
        }

        let mut void_names: Vec<&'a str> = Vec::new();
        let mut body = ArenaVec::with_capacity_in(old.len() * 2, &ast);
        for (i, stmt) in old.into_iter().enumerate() {
            match stmt {
                Statement::ImportDeclaration(decl) => {
                    let span = decl.span;
                    let required = self.require_text(
                        decl.source.value.as_str(),
                        attribute_type(decl.with_clause.as_deref()),
                    );
                    let mut text = match (&decl.specifiers, self.import_bindings[i]) {
                        // `import {} from "x"` is dropped, as `tsc` drops it, unless
                        // `verbatimModuleSyntax` keeps every import as written.
                        (None, _)
                            if !self.verbatim && self.shape.empty_imports.contains(&span.start) =>
                        {
                            String::new()
                        }
                        (Some(specifiers), Some(binding)) if !specifiers.is_empty() => {
                            let init = match self.interop.then(|| import_helper(specifiers)) {
                                Some(Some(helper)) => {
                                    format!("{}({required})", self.helper(helper, ast))
                                }
                                _ => required,
                            };
                            format!("const {binding} = {init};")
                        }
                        _ => format!("{required};"),
                    };
                    if let Some(lines) = self.after_import.remove(&i) {
                        for line in lines {
                            text.push('\n');
                            text.push_str(&line);
                        }
                    }
                    body.extend(parse_statements(&text, span, ast));
                }
                Statement::ExportAllDeclaration(decl) => {
                    let span = decl.span;
                    let source = decl.source.value.as_str();
                    let required =
                        self.require_text(source, attribute_type(decl.with_clause.as_deref()));
                    let text = if let Some(name) = &decl.exported {
                        let name = name.name().as_str();
                        void_names.push(name);
                        let value = if self.interop {
                            format!("{}({required})", self.helper(Helper::ImportStar, ast))
                        } else {
                            required
                        };
                        format!("{} = {value};", member_text(exports, name))
                    } else {
                        // A JSON or text module has only a default export, which
                        // `export *` leaves out, so an ES importer gets nothing from it.
                        if attribute_type(decl.with_clause.as_deref()).is_none() {
                            self.star_sources.push(source.to_string());
                        }
                        format!(
                            "{}({required}, {exports});",
                            self.helper(Helper::ExportStar, ast)
                        )
                    };
                    body.extend(parse_statements(&text, span, ast));
                }
                Statement::ExportNamedDeclaration(decl) => {
                    let decl = decl.unbox();
                    let span = decl.span;
                    if let Some(source) = &decl.source {
                        let binding = self.unique(&module_base_name(source.value.as_str()), ast);
                        let mut text = format!(
                            "var {binding} = {};\n",
                            self.require_text(
                                source.value.as_str(),
                                attribute_type(decl.with_clause.as_deref()),
                            )
                        );
                        for spec in &decl.specifiers {
                            let local = spec.local.name().as_str();
                            let name = spec.exported.name().as_str();
                            void_names.push(name);
                            let value = if local == "default" && self.interop {
                                let helper = self.helper(Helper::ImportDefault, ast);
                                format!("{helper}({binding}).default")
                            } else {
                                member_text(binding, local)
                            };
                            text.push_str(&format!(
                                "Object.defineProperty({exports}, {}, {{ enumerable: true, get: function () {{ return {value}; }} }});\n",
                                js_string(name)
                            ));
                        }
                        body.extend(parse_statements(&text, span, ast));
                    } else if let Some(declaration) = decl.declaration {
                        match declaration {
                            Declaration::VariableDeclaration(var) => {
                                let var = var.unbox();
                                let kind = var.kind;
                                for d in var.declarations {
                                    let d_span = d.span;
                                    match d.id {
                                        BindingPattern::BindingIdentifier(id) => {
                                            let name = id.name.as_str();
                                            if self
                                                .shape
                                                .export_import_equals
                                                .iter()
                                                .any(|n| n == name)
                                            {
                                                exported.push(name);
                                            } else {
                                                void_names.push(name);
                                            }
                                            let Some(init) = d.init else { continue };
                                            if matches!(
                                                init.without_parentheses(),
                                                Expression::ArrowFunctionExpression(_)
                                                    | Expression::FunctionExpression(_)
                                                    | Expression::ClassExpression(_)
                                            ) {
                                                // `tsc` keeps the local for a function
                                                // or class, so it keeps the name the
                                                // binding gives it: `const f = …;
                                                // exports.f = f;`.
                                                let declarator = VariableDeclarator::new(
                                                    d_span,
                                                    kind,
                                                    BindingPattern::BindingIdentifier(id),
                                                    NONE,
                                                    Some(init),
                                                    false,
                                                    &ast,
                                                );
                                                body.push(Statement::from(
                                                    Declaration::new_variable_declaration(
                                                        d_span,
                                                        kind,
                                                        ArenaVec::from_value_in(declarator, &ast),
                                                        false,
                                                        &ast,
                                                    ),
                                                ));
                                                body.extend(parse_statements(
                                                    &format!(
                                                        "{} = {name};",
                                                        member_text(exports, name)
                                                    ),
                                                    SPAN,
                                                    ast,
                                                ));
                                            } else {
                                                let value = assign_to_exports(
                                                    d_span, exports, name, init, ast,
                                                );
                                                body.push(Statement::new_expression_statement(
                                                    d_span, value, &ast,
                                                ));
                                            }
                                        }
                                        pattern => {
                                            let mut bound = Vec::new();
                                            collect_bound(&pattern, &mut bound);
                                            void_names
                                                .extend(bound.iter().map(|id| id.name.as_str()));
                                            let declarator = VariableDeclarator::new(
                                                d_span, kind, pattern, NONE, d.init, false, &ast,
                                            );
                                            let declaration = Declaration::new_variable_declaration(
                                                d_span,
                                                kind,
                                                ArenaVec::from_value_in(declarator, &ast),
                                                false,
                                                &ast,
                                            );
                                            body.push(Statement::from(declaration));
                                        }
                                    }
                                }
                            }
                            Declaration::ClassDeclaration(class) => {
                                if let Some(id) = &class.id {
                                    void_names.push(id.name.as_str());
                                }
                                body.push(Statement::ClassDeclaration(class));
                            }
                            other => body.push(Statement::from(other)),
                        }
                    } else {
                        for spec in &decl.specifiers {
                            let ModuleExportName::IdentifierReference(local) = &spec.local else {
                                continue;
                            };
                            let Some(symbol) = reference_symbol(local, ctx) else {
                                continue;
                            };
                            let name = spec.exported.name().as_str();
                            if self.import_statement.contains_key(&symbol) {
                                // Exported after the import's `require()`, in `after_import`.
                                void_names.push(name);
                            } else if let Some(&var_name) = self.exported_vars.get(&symbol) {
                                void_names.push(name);
                                let line = format!(
                                    "{} = {};",
                                    member_text(exports, name),
                                    member_text(exports, var_name)
                                );
                                match statement_declaring_index(&declared_at, symbol) {
                                    Some(at) if at > i => after.entry(at).or_default().push(line),
                                    _ => body.extend(parse_statements(&line, spec.span, ast)),
                                }
                            } else if !function_exports.contains(name) {
                                void_names.push(name);
                            }
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(decl) => {
                    let decl = decl.unbox();
                    let span = decl.span;
                    exported.push("default");
                    match decl.declaration {
                        ExportDefaultDeclarationKind::FunctionDeclaration(mut func) => {
                            if func.id.is_none() {
                                // A hoisted declaration needs a binding; it keeps the
                                // name `default` ESM gives it.
                                let name = self.unique("default", ast);
                                func.id = Some(BindingIdentifier::new(SPAN, name, &ast));
                                hoisted
                                    .push(format!("{} = {name};", member_text(exports, "default")));
                                hoisted.push(format!(
                                    "Object.defineProperty({name}, \"name\", {{ value: \"default\", configurable: true }});"
                                ));
                            }
                            func.r#type = FunctionType::FunctionDeclaration;
                            body.push(Statement::FunctionDeclaration(func));
                        }
                        ExportDefaultDeclarationKind::ClassDeclaration(mut class) => {
                            if class.id.is_none() {
                                // Nothing can name an anonymous class, so it is defined
                                // where ESM defines it, under the name `default`.
                                class.r#type = ClassType::ClassExpression;
                                let value =
                                    named_value("default", Expression::ClassExpression(class), ast);
                                let value = assign_to_exports(span, exports, "default", value, ast);
                                body.push(Statement::new_expression_statement(span, value, &ast));
                            } else {
                                class.r#type = ClassType::ClassDeclaration;
                                body.push(Statement::ClassDeclaration(class));
                            }
                        }
                        ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => {
                            exported.pop();
                        }
                        kind => {
                            let mut value = kind.into_expression();
                            if value.is_anonymous_function_definition() {
                                value = named_value("default", value, ast);
                            }
                            let value = assign_to_exports(span, exports, "default", value, ast);
                            body.push(Statement::new_expression_statement(span, value, &ast));
                        }
                    }
                }
                other => body.push(other),
            }
            if let Some(lines) = after.remove(&i) {
                body.extend(parse_statements(&lines.join("\n"), SPAN, ast));
            }
        }
        for line in trailing {
            body.extend(parse_statements(&line, SPAN, ast));
        }

        for name in void_names.iter().chain(exported.iter()) {
            self.note_export(name);
        }

        let mut preamble = self.alias_source();
        if !self.temps.is_empty() {
            preamble.push_str(&format!("var {};\n", self.temps.join(", ")));
        }
        preamble.push_str(&self.helper_source());
        if !self.shape.has_export_assignment {
            preamble.push_str(&format!(
                "Object.defineProperty({exports}, \"__esModule\", {{ value: true }});\n"
            ));
        }
        let mut seen = FxHashSet::default();
        let names: Vec<&str> = void_names
            .iter()
            .rev()
            .copied()
            .filter(|name| !function_exports.contains(name) && seen.insert(*name))
            .collect();
        // `tsc` splits the chain every 50 names to bound the expression's depth.
        for chunk in names.chunks(50) {
            for name in chunk {
                preamble.push_str(&member_text(exports, name));
                preamble.push_str(" = ");
            }
            preamble.push_str("void 0;\n");
        }
        for line in &hoisted {
            preamble.push_str(line);
            preamble.push('\n');
        }
        let mut statements = parse_statements(&preamble, SPAN, ast);
        statements.extend(body);
        program.body = statements;

        if !program.directives.iter().any(Directive::is_use_strict) {
            program
                .directives
                .insert(0, Directive::new_use_strict(&ast));
        }
    }
}

impl<'a> CjsTransform<'a> {
    /// Where a write to `symbol` (spelled `local`) lands, and the export names to
    /// copy it to: every name for a kept local, the aliases for an `export let`.
    fn write_plan(&self, symbol: SymbolId, local: &'a str) -> Option<(Target<'a>, Vec<&'a str>)> {
        if let Some(&name) = self.exported_vars.get(&symbol) {
            let aliases = self.var_aliases.get(&symbol).cloned().unwrap_or_default();
            return Some((Target::Exports(name), aliases));
        }
        let &i = self.live_index.get(&symbol)?;
        Some((Target::Local(local), self.live[i].names.clone()))
    }

    /// Points each `export let` binding `target` writes at `exports.x`, and lists the
    /// bindings whose export names need a copy afterwards. Walks destructuring
    /// patterns, defaults and rest elements included.
    fn rewrite_target(
        &self,
        target: &mut AssignmentTarget<'a>,
        copies: &mut Vec<ExportCopy<'a>>,
        ctx: &Ctx<'a>,
    ) {
        let mut replacement = None;
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                if let Some(symbol) = reference_symbol(id, ctx)
                    && let Some((plan, names)) = self.write_plan(symbol, id.name.as_str())
                {
                    if let Target::Exports(name) = plan {
                        let member = member_expression(id.span, self.exports_name, name, ctx.ast);
                        replacement =
                            Some(AssignmentTarget::from(SimpleAssignmentTarget::from(member)));
                    }
                    push_copy(copies, symbol, plan, names);
                }
            }
            AssignmentTarget::ArrayAssignmentTarget(array) => {
                for element in array.elements.iter_mut().flatten() {
                    self.rewrite_maybe_default(element, copies, ctx);
                }
                if let Some(rest) = &mut array.rest {
                    self.rewrite_target(&mut rest.target, copies, ctx);
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(object) => {
                for property in object.properties.iter_mut() {
                    match property {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(shorthand) => {
                            let Some(symbol) = reference_symbol(&shorthand.binding, ctx) else {
                                continue;
                            };
                            let Some((plan, names)) =
                                self.write_plan(symbol, shorthand.binding.name.as_str())
                            else {
                                continue;
                            };
                            push_copy(copies, symbol, plan, names);
                            let Target::Exports(name) = plan else {
                                continue;
                            };
                            // `{ x } = o` becomes `{ x: exports.x } = o`.
                            let span = shorthand.span;
                            let at = shorthand.binding.span;
                            let key = PropertyKey::new_static_identifier(at, name, ctx);
                            let member = member_expression(at, self.exports_name, name, ctx.ast);
                            let target =
                                AssignmentTarget::from(SimpleAssignmentTarget::from(member));
                            let binding = match shorthand.init.take() {
                                Some(init) => {
                                    AssignmentTargetMaybeDefault::new_assignment_target_with_default(
                                        span, target, init, ctx,
                                    )
                                }
                                None => AssignmentTargetMaybeDefault::from(target),
                            };
                            *property =
                                AssignmentTargetProperty::new_assignment_target_property_property(
                                    span, key, binding, false, ctx,
                                );
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) => {
                            self.rewrite_maybe_default(&mut property.binding, copies, ctx);
                        }
                    }
                }
                if let Some(rest) = &mut object.rest {
                    self.rewrite_target(&mut rest.target, copies, ctx);
                }
            }
            _ => {}
        }
        if let Some(replacement) = replacement {
            *target = replacement;
        }
    }

    fn rewrite_maybe_default(
        &self,
        element: &mut AssignmentTargetMaybeDefault<'a>,
        copies: &mut Vec<ExportCopy<'a>>,
        ctx: &Ctx<'a>,
    ) {
        if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(with_default) = element {
            self.rewrite_target(&mut with_default.binding, copies, ctx);
        } else if let Some(target) = element.as_assignment_target_mut() {
            self.rewrite_target(target, copies, ctx);
        }
    }

    /// `for (x of xs)` writes `x` on every iteration, so each copy opens the body. A
    /// body that declares its own bindings, which could shadow `x` or `exports`, is
    /// nested in a block the copies open instead.
    fn copy_after_loop_head(
        &self,
        left: &mut ForStatementLeft<'a>,
        body: &mut Statement<'a>,
        ctx: &mut Ctx<'a>,
    ) {
        let mut copies = Vec::new();
        if let ForStatementLeft::VariableDeclaration(var) = left {
            // `var x` in the head is the exported `x` redeclared: the loop writes it.
            if var.kind == VariableDeclarationKind::Var {
                for declarator in &var.declarations {
                    let mut bound = Vec::new();
                    collect_bound(&declarator.id, &mut bound);
                    for id in bound {
                        if let Some(symbol) = binding_symbol(id)
                            && let Some(names) = self.export_names_of(symbol)
                        {
                            push_copy(&mut copies, symbol, Target::Local(id.name.as_str()), names);
                        }
                    }
                }
            }
        } else if let Some(target) = left.as_assignment_target_mut() {
            self.rewrite_target(target, &mut copies, ctx);
        }
        if copies.is_empty() {
            return;
        }
        let ast = ctx.ast;
        let mut statements = ArenaVec::with_capacity_in(copies.len() + 1, &ast);
        for copy in &copies {
            statements.push(Statement::new_expression_statement(
                SPAN,
                copy_expression(copy, self.exports_name, ast),
                &ast,
            ));
        }
        if let Statement::BlockStatement(block) = body
            && block
                .scope_id
                .get()
                .is_none_or(|scope| ctx.scoping().get_bindings(scope).is_empty())
        {
            block.body.splice(0..0, statements);
        } else {
            statements.push(body.take_in(&ast));
            *body = Statement::new_block_statement(SPAN, statements, &ast);
        }
    }
}

fn push_copy<'a>(
    copies: &mut Vec<ExportCopy<'a>>,
    symbol: SymbolId,
    target: Target<'a>,
    names: Vec<&'a str>,
) {
    if !names.is_empty() && !copies.iter().any(|c| c.symbol == symbol) {
        copies.push(ExportCopy {
            symbol,
            target,
            names,
        });
    }
}

fn read_target<'a>(target: Target<'a>, exports: &'a str, ast: AstBuilder<'a>) -> Expression<'a> {
    match target {
        Target::Local(name) => Expression::new_identifier(SPAN, name, &ast),
        Target::Exports(name) => Expression::from(member_expression(SPAN, exports, name, ast)),
    }
}

/// `exports.a = exports.b = x`.
fn copy_expression<'a>(
    copy: &ExportCopy<'a>,
    exports: &'a str,
    ast: AstBuilder<'a>,
) -> Expression<'a> {
    let mut value = read_target(copy.target, exports, ast);
    for name in copy.names.iter().rev() {
        value = assign_to_exports(SPAN, exports, name, value, ast);
    }
    value
}

/// Whether nothing reads the current expression's value. An arrow's expression
/// body is an expression statement in the AST, but its value is the return value.
fn value_unused(ctx: &Ctx<'_>) -> bool {
    let mut ancestors = ctx.ancestors();
    while let Some(ancestor) = ancestors.next() {
        match ancestor {
            Ancestor::ParenthesizedExpressionExpression(_) => {}
            Ancestor::ForStatementUpdate(_) => return true,
            Ancestor::ExpressionStatementExpression(_) => {
                return !matches!(
                    (ancestors.next(), ancestors.next()),
                    (
                        Some(Ancestor::FunctionBodyStatements(_)),
                        Some(Ancestor::ArrowFunctionExpressionBody(arrow)),
                    ) if *arrow.expression()
                );
            }
            _ => return false,
        }
    }
    false
}

/// `({ name: value }).name`, which gives an anonymous function or class the name a
/// binding would: a property definition names its value as `const name = …` does.
fn named_value<'a>(name: &'a str, value: Expression<'a>, ast: AstBuilder<'a>) -> Expression<'a> {
    let span = value.span();
    let key = PropertyKey::new_static_identifier(SPAN, name, &ast);
    let property = ObjectPropertyKind::new_object_property(
        SPAN,
        PropertyKind::Init,
        key,
        value,
        false,
        false,
        false,
        &ast,
    );
    let object =
        Expression::new_object_expression(SPAN, ArenaVec::from_value_in(property, &ast), &ast);
    let object = Expression::new_parenthesized_expression(SPAN, object, &ast);
    Expression::from(MemberExpression::new_static_member_expression(
        span,
        object,
        IdentifierName::new(SPAN, name, &ast),
        false,
        &ast,
    ))
}

/// The interop helper `tsc` wraps an import's `require()` in, by the names it
/// imports: `__importStar` for a namespace, or for `default` beside other names
/// (as a default import or `{ default as x }`); `__importDefault` for `default`
/// alone; none for named imports only.
/// The `type` import attribute's value, if any.
fn attribute_type<'b>(with_clause: Option<&'b WithClause<'_>>) -> Option<&'b str> {
    with_clause?
        .with_entries
        .iter()
        .find(|entry| entry.key.as_arena_str().as_str() == "type")
        .map(|entry| entry.value.value.as_str())
}

fn import_helper(specifiers: &[ImportDeclarationSpecifier<'_>]) -> Option<Helper> {
    let mut default_import = false;
    let mut named = 0;
    let mut default_refs = 0;
    for specifier in specifiers {
        match specifier {
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                return Some(Helper::ImportStar);
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => default_import = true,
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                named += 1;
                if s.imported.name() == "default" {
                    default_refs += 1;
                }
            }
        }
    }
    if (default_refs > 0 && default_refs != named) || (named > default_refs && default_import) {
        Some(Helper::ImportStar)
    } else if default_import || default_refs > 0 {
        Some(Helper::ImportDefault)
    } else {
        None
    }
}

fn statement_declaring_index(
    declared_at: &FxHashMap<SymbolId, usize>,
    symbol: SymbolId,
) -> Option<usize> {
    declared_at.get(&symbol).copied()
}

fn assign_to_local<'a>(
    span: Span,
    name: &'a str,
    value: Expression<'a>,
    ast: AstBuilder<'a>,
) -> Expression<'a> {
    let target = SimpleAssignmentTarget::new_assignment_target_identifier(SPAN, name, &ast);
    Expression::new_assignment_expression(
        span,
        AssignmentOperator::Assign,
        AssignmentTarget::from(target),
        value,
        &ast,
    )
}

fn assign_to_exports<'a>(
    span: Span,
    exports: &'a str,
    name: &'a str,
    value: Expression<'a>,
    ast: AstBuilder<'a>,
) -> Expression<'a> {
    let target = SimpleAssignmentTarget::from(member_expression(SPAN, exports, name, ast));
    Expression::new_assignment_expression(
        span,
        AssignmentOperator::Assign,
        AssignmentTarget::from(target),
        value,
        &ast,
    )
}
