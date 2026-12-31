//! Paths that one module of a program exports and another uses.
//!
//! ```text
//! export const dir = dirname(fileURLToPath(import.meta.url));   // paths.js
//! import { dir } from "./paths.js"; serve(`${dir}/client`);     // server.js
//! ```
//!
//! Only an export and an import by name are followed, and a relative import: every other one
//! is a package's, or needs what the bundler knows. A path that is exported and isn't
//! followed counts as used where it is exported.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{Declaration, ModuleExportName, Program, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use rayon::prelude::*;

use super::assets::{Flags, normalize};
use super::bundle::loads_as_commonjs;
use super::own_path::{Around, Known, NITRO_META, Names};
use super::scope;

/// How many modules a path is handed on through.
const ROUNDS: usize = 4;

/// What each export of a module can be.
type Exports = BTreeMap<String, Vec<Known>>;

/// What the modules of a program export of the paths they build.
pub struct Links<'m> {
    /// Each of the program's own modules, with its source.
    pub modules: &'m BTreeMap<PathBuf, String>,
    pub tsconfig: Option<&'m Path>,
    pub flags: &'m Flags,
    exports: BTreeMap<PathBuf, Exports>,
    nitro: Option<&'m Path>,
}

impl<'m> Links<'m> {
    pub fn read(
        modules: &'m BTreeMap<PathBuf, String>,
        tsconfig: Option<&'m Path>,
        flags: &'m Flags,
    ) -> Self {
        let sets = format!("{NITRO_META}={{url:import.meta.url");
        let nitro = modules.iter().find(|(_, source)| source.contains(&sets));
        let mut links = Self {
            modules,
            tsconfig,
            flags,
            exports: BTreeMap::new(),
            nitro: nitro.map(|(module, _)| module.as_path()),
        };
        // The others only take, so there is nothing to parse them for here.
        let giving: Vec<_> = modules.iter().filter(|it| exports_values(it.1)).collect();
        for _ in 0..ROUNDS {
            let read = giving.par_iter().filter(|it| links.may_have_paths(it.1));
            let exports: BTreeMap<_, _> = read
                .filter_map(|(module, source)| {
                    let exports = links.exported(module, source)?;
                    let has_path = exports.values().flatten().any(Known::is_placed);
                    has_path.then(|| (module.to_path_buf(), exports))
                })
                .collect();
            let settled = links.exports == exports;
            links.exports = exports;
            if settled {
                break;
            }
        }
        links
    }

    /// The cheap reject: most modules know no path, and reading one parses it.
    pub fn may_have_paths(&self, source: &str) -> bool {
        let own = [
            "__dirname",
            "__filename",
            "import.meta",
            "module.filename",
            "module.path",
            NITRO_META,
        ];
        own.iter().any(|own| source.contains(own))
            || self.exports.keys().any(|module| {
                let stem = |path: &Path| path.file_stem()?.to_str().map(str::to_string);
                let name = stem(module).filter(|name| name != "index");
                let name = name.or_else(|| stem(module.parent()?));
                name.is_some_and(|name| source.contains(&name))
            })
    }

    /// The module that `specifier` leads to from `importer`.
    pub fn resolve(&self, importer: &Path, specifier: &str) -> Option<&'m Path> {
        if !specifier.starts_with("./") && !specifier.starts_with("../") {
            return None;
        }
        let named = normalize(&importer.parent()?.join(specifier));
        let with = |ending: &str| PathBuf::from(format!("{}{ending}", named.display()));
        let compiled = named.extension().and_then(|it| it.to_str());
        let source = compiled.and_then(|it| it.strip_suffix("js"));
        let source = source.map(|kind| named.with_extension(format!("{kind}ts")));
        let endings = [".ts", ".js", ".mjs", ".cjs", ".mts", ".cts", ".tsx", ".jsx"];
        let indexes = ["index.ts", "index.js", "index.mjs", "index.cjs"];
        [named.clone()]
            .into_iter()
            .chain(source)
            .chain(endings.map(with))
            .chain(indexes.map(|index| named.join(index)))
            .find_map(|path| self.modules.get_key_value(&path))
            .map(|(module, _)| module.as_path())
    }

    pub fn exports(&self, importer: &Path, specifier: &str) -> Option<&Exports> {
        self.exports.get(self.resolve(importer, specifier)?)
    }

    /// What `module` is told of the program it is in.
    pub fn around(&self, commonjs: bool, places_urls: bool) -> Around<'_> {
        Around {
            commonjs,
            places_urls,
            nitro: self.nitro,
            links: Some(self),
            ..Around::default()
        }
    }

    fn exported(&self, module: &Path, source: &str) -> Option<Exports> {
        let allocator = Allocator::default();
        let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
        let parsed = Parser::new(&allocator, source, source_type).parse();
        if parsed.panicked {
            return None;
        }
        let semantic = scope::names(&parsed.program);
        let commonjs = loads_as_commonjs(module, &parsed.program, self.tsconfig);
        let around = self.around(commonjs, true);
        let names = Names::read(&parsed.program, module, semantic.scoping(), around);
        Some(self.listed(module, &parsed.program, &names))
    }

    fn listed(&self, module: &Path, program: &Program<'_>, names: &Names<'_, '_>) -> Exports {
        let mut exports = Exports::new();
        for statement in &program.body {
            let Statement::ExportNamedDeclaration(it) = statement else {
                continue;
            };
            if let Some(Declaration::VariableDeclaration(declared)) = &it.declaration {
                let ids = declared.declarations.iter();
                for id in ids.filter_map(|one| one.id.get_binding_identifier()) {
                    exports.insert(id.name.to_string(), names.held(id.symbol_id.get()));
                }
            }
            let from = it.source.as_ref();
            let from = from.and_then(|from| self.exports(module, &from.value));
            for specifier in &it.specifiers {
                let values = match &specifier.local {
                    ModuleExportName::IdentifierReference(id) => Some(names.held(names.symbol(id))),
                    local => from.and_then(|from| from.get(local.name().as_str()).cloned()),
                };
                let name = specifier.exported.name().to_string();
                exports.extend(values.map(|values| (name, values)));
            }
        }
        exports
    }
}

/// Whether `source` can have an `export {}` or an exported variable.
fn exports_values(source: &str) -> bool {
    source.match_indices("export").any(|(at, export)| {
        let next = source[at + export.len()..].trim_start();
        ["{", "const", "let", "var"]
            .iter()
            .any(|start| next.starts_with(start))
    })
}
