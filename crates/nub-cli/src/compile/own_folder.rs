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

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BinaryExpression, BinaryOperator,
    BindingPattern, CallExpression, Expression, IdentifierReference, NewExpression,
    TemplateLiteral, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder, SymbolId};
use oxc_span::{SourceType, Span};

use super::assets::normalize;
use super::bundle::{line_col, slash_path, snippet, static_specifier};
use super::program_path::{callee_name, own_member};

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
    let mut scan = Scan {
        module,
        scoping: semantic.scoping(),
        known: HashMap::new(),
        found: None,
    };
    // A variable can be read above where it is given its value.
    loop {
        let known = scan.known.len();
        scan.found = None;
        scan.visit_program(&parsed.program);
        if scan.known.len() == known {
            break;
        }
    }
    let (site, folder) = scan.found?;
    Some(Search {
        line: line_col(source, site.start as usize).0,
        code: snippet(source, site.start as usize, site.end as usize),
        folder,
    })
}

/// Where Nitro, which builds Nuxt's server, keeps the `import.meta` of its entry.
const NITRO_META: &str = "_importMeta_";

/// What a value is, as far as this can tell.
#[derive(Clone, Debug)]
enum Is {
    /// A path from where the module is, or the URL of one.
    Own(PathBuf),
    Fixed(String),
    Unknown,
}

struct Scan<'s> {
    module: &'s Path,
    scoping: &'s Scoping,
    known: HashMap<SymbolId, Is>,
    found: Option<(Span, PathBuf)>,
}

impl Scan<'_> {
    fn symbol(&self, it: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(it.reference_id.get()?)
            .symbol_id()
    }

    fn is(&self, value: &Expression<'_>) -> Is {
        if let Some(text) = static_specifier(value) {
            return Is::Fixed(text);
        }
        if let Some((name, _)) = own_member(value) {
            return self.location(name);
        }
        match value.get_inner_expression() {
            Expression::Identifier(it) => match self.symbol(it) {
                Some(symbol) => self.known.get(&symbol).cloned().unwrap_or(Is::Unknown),
                None => self.location(it.name.as_str()),
            },
            Expression::StaticMemberExpression(it) => match it.object.get_inner_expression() {
                Expression::StaticMemberExpression(meta) if meta.property.name == NITRO_META => {
                    self.location(it.property.name.as_str())
                }
                _ => Is::Unknown,
            },
            // `typeof __dirname === "undefined" ? dirname(…) : __dirname`
            Expression::ConditionalExpression(it) => {
                match (self.is(&it.consequent), self.is(&it.alternate)) {
                    (own @ Is::Own(_), _) | (_, own @ Is::Own(_)) => own,
                    _ => Is::Unknown,
                }
            }
            Expression::CallExpression(it) => match callee_name(&it.callee) {
                Some("fileURLToPath" | "pathToFileURL" | "normalize" | "realpathSync") => {
                    self.argument(it.arguments.first())
                }
                Some("dirname") => match self.argument(it.arguments.first()) {
                    Is::Own(path) => Is::Own(parent(&path)),
                    _ => Is::Unknown,
                },
                Some("join" | "resolve") => match self.joined(it) {
                    Some((path, true)) => Is::Own(path),
                    _ => Is::Unknown,
                },
                _ => Is::Unknown,
            },
            Expression::NewExpression(it) if callee_name(&it.callee) == Some("URL") => {
                match (self.argument(it.arguments.first()), it.arguments.get(1)) {
                    (own @ Is::Own(_), None) => own,
                    (Is::Fixed(name), base @ Some(_)) => match self.argument(base) {
                        Is::Own(base) => {
                            let end = if name.ends_with('/') { "/" } else { "" };
                            Is::Own(append(&normalize(&url_folder(&base).join(name)), end))
                        }
                        _ => Is::Unknown,
                    },
                    _ => Is::Unknown,
                }
            }
            Expression::BinaryExpression(it) if it.operator == BinaryOperator::Addition => {
                match (self.is(&it.left), self.is(&it.right)) {
                    (Is::Fixed(left), Is::Fixed(right)) => Is::Fixed(left + &right),
                    (Is::Own(path), Is::Fixed(end)) => Is::Own(append(&path, &end)),
                    _ => Is::Unknown,
                }
            }
            Expression::TemplateLiteral(it) => match self.written(it) {
                (Is::Own(path), true) => Is::Own(path),
                _ => Is::Unknown,
            },
            _ => Is::Unknown,
        }
    }

    /// `__dirname`, or `import.meta.dirname`, and the like.
    fn location(&self, name: &str) -> Is {
        match name {
            "url" | "filename" | "__filename" => Is::Own(self.module.to_path_buf()),
            "dirname" | "__dirname" => Is::Own(parent(self.module)),
            _ => Is::Unknown,
        }
    }

    fn argument(&self, it: Option<&Argument<'_>>) -> Is {
        it.and_then(Argument::as_expression)
            .map_or(Is::Unknown, |value| self.is(value))
    }

    /// `join(__dirname, "a", name)`: as far as it is fixed, and whether that is all of it.
    fn joined(&self, it: &CallExpression<'_>) -> Option<(PathBuf, bool)> {
        let (base, rest) = it.arguments.split_first()?;
        let Is::Own(mut path) = self.argument(Some(base)) else {
            return None;
        };
        for name in rest {
            let Is::Fixed(name) = self.argument(Some(name)) else {
                return Some((path, false));
            };
            path = normalize(&path.join(name.trim_start_matches('/')));
        }
        Some((path, true))
    }

    /// `` `${__dirname}/a/${name}` ``: as far as it is fixed, and whether that is all of it.
    fn written(&self, it: &TemplateLiteral<'_>) -> (Is, bool) {
        let text = |at: usize| it.quasis.get(at).map_or("", |it| it.value.raw.as_str());
        let mut values = it.expressions.iter().enumerate();
        let Some((_, Is::Own(mut path))) = values
            .next()
            .filter(|_| text(0).is_empty())
            .map(|(at, value)| (at, self.is(value)))
        else {
            return (Is::Unknown, false);
        };
        path = append(&path, text(1));
        for (at, value) in values {
            let Is::Fixed(value) = self.is(value) else {
                return (Is::Own(path), false);
            };
            path = append(&append(&path, &value), text(at + 1));
        }
        (Is::Own(path), true)
    }

    fn learn(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>) {
        let Some(symbol) = symbol else { return };
        let value = self.is(value);
        let settled = match value {
            // A folder found by going up from the module is given its value again.
            Is::Own(_) => true,
            Is::Fixed(_) => !self.scoping.symbol_is_mutated(symbol),
            Is::Unknown => false,
        };
        if settled {
            self.known.entry(symbol).or_insert(value);
        }
    }

    /// A value names a file in `folder`. One that isn't there has nothing to leave out: it
    /// is made when the program runs, or the text is no path at all.
    fn find(&mut self, span: Span, folder: &Path) {
        if folder.is_dir() {
            self.found.get_or_insert_with(|| (span, normalize(folder)));
        }
    }

    /// `path` as text, with a value after it.
    fn find_after(&mut self, span: Span, path: &Path) {
        if path.is_dir() {
            return self.find(span, path);
        }
        // `${__dirname}/page-${name}`, and not `${__dirname}: ${message}`, or the same of
        // `__filename`.
        let folder = normalize(&parent(path));
        let own = self.module.to_string_lossy();
        let above = folder != parent(self.module) && self.module.starts_with(&folder);
        if !above && !path.to_string_lossy().starts_with(&*own) {
            self.find(span, &folder);
        }
    }
}

fn parent(path: &Path) -> PathBuf {
    path.parent().unwrap_or(path).to_path_buf()
}

/// Text after a path, which can end in the start of a file name.
fn append(path: &Path, text: &str) -> PathBuf {
    let mut whole = path.as_os_str().to_os_string();
    whole.push(text);
    PathBuf::from(whole)
}

/// The folder a URL's relative references start from.
fn url_folder(base: &Path) -> PathBuf {
    match base.to_string_lossy().ends_with('/') {
        true => base.to_path_buf(),
        false => parent(base),
    }
}

impl<'a> Visit<'a> for Scan<'_> {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(value)) = (&it.id, &it.init) {
            self.learn(id.symbol_id.get(), value);
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if it.operator.is_assign()
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left
        {
            self.learn(self.symbol(id), &it.right);
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Some("join" | "resolve") = callee_name(&it.callee)
            && let Some((path, false)) = self.joined(it)
        {
            self.find(it.span, &path);
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if let (Some("URL"), [name, base]) = (callee_name(&it.callee), it.arguments.as_slice())
            && let Is::Unknown = self.argument(Some(name))
            && let Is::Own(base) = self.argument(Some(base))
            // `new URL(id, import.meta.url)` is as often an address made absolute.
            && (base != self.module
                || matches!(
                    name,
                    Argument::TemplateLiteral(_) | Argument::BinaryExpression(_)
                ))
        {
            self.find(it.span, &url_folder(&base));
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        if it.operator == BinaryOperator::Addition
            && let (Is::Own(path), Is::Unknown) = (self.is(&it.left), self.is(&it.right))
        {
            self.find_after(it.span, &path);
        }
        walk::walk_binary_expression(self, it);
    }

    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        if let (Is::Own(path), false) = self.written(it) {
            self.find_after(it.span, &path);
        }
        walk::walk_template_literal(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_found_by_a_computed_name_is_shown_where_it_is_asked_for() {
        let project = tempfile::tempdir().unwrap();
        let root = normalize(project.path());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("views")).unwrap();
        let module = root.join("src/main.mjs");
        std::fs::write(&module, "").unwrap();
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
                Some((1, "new URL(`../views/${name}`, import.meta.url)", "src")),
            ),
            (
                "readFile(__dirname + '/' + name)",
                Some((1, "__dirname + '/' + name", "src")),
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
            let found = search(&module, source);
            let found = found
                .as_ref()
                .map(|it| (it.line, it.code.as_str(), it.folder.clone()));
            let shown = shown.map(|(line, code, folder)| (line, code, root.join(folder)));
            assert_eq!(found, shown, "{source}");
        }
    }
}
