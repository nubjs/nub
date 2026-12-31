//! Files a program finds from its own folder, by a name the build can't know.
//!
//! ```text
//! const serverDir = dirname(fileURLToPath(import.meta.url));
//! readFile(resolve(serverDir, assets[id].path));
//! ```
//!
//! The build can't tell which files those are, so none of them is in the program, and the
//! first sign of it is a missing file on the user's machine. This finds a place that does
//! it, for the build to name.
//!
//! Only the program's own modules are read. A package that does this and ships a file to
//! find is unbundled instead: see [`super::unbundlable`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_phantom_core::module_syntax::ModuleSyntax;
use oxc_allocator::Allocator;
use oxc_ast::ast::Expression;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};

use super::bundle::{line_col, node_classifies_as_commonjs, slash_path, snippet};
use super::own_path::{Known, NITRO_META, Names};

/// Say where one of `modules` does this. `working_dir` is what the paths shown are
/// relative to, and `ours` is Nub's own code.
pub fn report(modules: &BTreeSet<&str>, working_dir: &Path, ours: Option<&Path>) {
    let found = modules.iter().find_map(|module| {
        let path = Path::new(module);
        let own = path.is_absolute()
            && super::absent::owning_package(module).is_none()
            && !ours.is_some_and(|dir| path.starts_with(dir));
        let source = own.then(|| std::fs::read_to_string(path).ok()).flatten()?;
        Some((path, search(path, &source)?))
    });
    let Some((module, found)) = found else {
        return;
    };
    let shown = |path: &Path| {
        let near = pathdiff::diff_paths(path, working_dir);
        slash_path(&near.unwrap_or_else(|| path.to_path_buf()))
    };
    // Any folder above the module is only where the search starts.
    let include = if module.starts_with(&found.folder) {
        "<path>".to_string()
    } else {
        shown(&found.folder)
    };
    super::note(&format!(
        "note: {}:{} finds a file from its own folder, by a name only known when it runs:\n\
         \x20\x20\x20\x20{}\n\
         \x20\x20Files found that way aren't in the program. To add them: --include {include}",
        shown(module),
        found.line,
        found.code,
    ));
}

/// A place that joins a folder of the program's and a value.
#[derive(Debug)]
struct Search {
    line: usize,
    code: String,
    /// The part of the path that is fixed.
    folder: PathBuf,
}

/// The first such place in a module.
fn search(module: &Path, source: &str) -> Option<Search> {
    if !["__dirname", "__filename", "import.meta", NITRO_META]
        .iter()
        .any(|base| source.contains(base))
    {
        return None;
    }
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return None;
    }
    let semantic = SemanticBuilder::new().build(&parsed.program).semantic;
    let commonjs = node_classifies_as_commonjs(module.to_str()?, ModuleSyntax::of(&parsed.program));
    let names = Names::read(&parsed.program, module, semantic.scoping(), commonjs);
    let mut scan = Scan { names, found: None };
    scan.visit_program(&parsed.program);
    let (site, folder) = scan.found?;
    Some(Search {
        line: line_col(source, site.start as usize).0,
        code: snippet(source, site.start as usize, site.end as usize),
        folder,
    })
}

struct Scan<'m, 's> {
    names: Names<'m, 's>,
    found: Option<(Span, PathBuf)>,
}

impl<'a> Visit<'a> for Scan<'_, '_> {
    // From the outside in, so a path is shown with all that is joined to it.
    fn visit_expression(&mut self, it: &Expression<'a>) {
        let builds = matches!(
            it,
            Expression::CallExpression(_)
                | Expression::NewExpression(_)
                | Expression::BinaryExpression(_)
                | Expression::TemplateLiteral(_)
        );
        // A folder that isn't there has nothing to leave out: it is made when the program
        // runs, or the text is no path at all.
        if builds
            && self.found.is_none()
            && let Some(folder) = self.names.of(it).iter().find_map(Known::searched)
        {
            self.found = Some((it.span(), folder));
        }
        walk::walk_expression(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::super::assets::normalize;
    use super::*;

    #[test]
    fn a_file_found_by_a_computed_name_is_shown_where_it_is_asked_for() {
        let project = tempfile::tempdir().unwrap();
        let root = normalize(project.path());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("views")).unwrap();
        for (source, shown) in [
            // As Nitro writes it.
            (
                "const dir = dirname(fileURLToPath(globalThis._importMeta_.url));\n\
                 const read = (id) => readFile(resolve(dir, assets[id].path));",
                Some((2, "resolve(dir, assets[id].path)", "src")),
            ),
            // As Astro's Node adapter does: up from the module to a folder it knows.
            (
                "let at = path.dirname(import.meta.url);\n\
                 while (!at.endsWith(name)) at = path.dirname(at);\n\
                 const entry = at + '/entry.mjs';\n\
                 const client = new URL(slash(options.client), entry);",
                Some((4, "new URL(slash(options.client), entry)", "src")),
            ),
            (
                "const views = path.join(import.meta.dirname, '..', 'views');\n\
                 readFile(path.join(views, name));",
                Some((2, "path.join(views, name)", "views")),
            ),
            (
                "readFile(`${__dirname}/../views/page-${name}.html`)",
                Some((1, "`${__dirname}/../views/page-${name}.html`", "views")),
            ),
            (
                "readFile(new URL(`../views/${name}`, import.meta.url))",
                Some((1, "new URL(`../views/${name}`, import.meta.url)", "views")),
            ),
            (
                "readFile(__dirname + '/' + name)",
                Some((1, "__dirname + '/' + name", "src")),
            ),
            (
                "let file = 'a.txt'; if (x) file = x; readFile(join(__dirname, file))",
                Some((1, "join(__dirname, file)", "src")),
            ),
            // The whole name is there to read.
            (
                "const N = 'a.txt'; readFile(join(__dirname, '..', N))",
                None,
            ),
            // Made when the program runs.
            ("writeFile(join(__dirname, 'cache', name))", None),
            // Not from the module's own folder.
            ("readFile(join(process.cwd(), name))", None),
            ("(__dirname) => join(__dirname, name)", None),
            // Text, and an address.
            (
                "log(`${__dirname}: ${name}`, `${__filename}:${line}`)",
                None,
            ),
            ("log(__filename + name)", None),
            ("seen[new URL(id, import.meta.url).href]", None),
        ] {
            let commonjs = source.contains("__dirname") || source.contains("__filename");
            let module = if commonjs { "main.cjs" } else { "main.mjs" };
            let found = search(&root.join("src").join(module), source);
            let found = found
                .as_ref()
                .map(|it| (it.line, it.code.as_str(), it.folder.clone()));
            let shown = shown.map(|(line, code, folder)| (line, code, root.join(folder)));
            assert_eq!(found, shown, "{source}");
        }
    }
}
