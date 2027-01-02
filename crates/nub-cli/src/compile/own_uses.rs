//! What one of the program's modules does with the paths it builds from its own folder.
//!
//! Each place where such a path is used counts once, as all of the path: `join(here, "a")`
//! and not the `here` in it, and a variable where something takes it, not where it is given
//! its value. What takes it tells how it is used: see [`How`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use oxc_allocator::{Allocator, Vec as ArenaVec};
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, AssignmentExpression, AssignmentTarget, BindingPattern,
    CallExpression, CatchClause, ConditionalExpression, Declaration, ExportNamedDeclaration,
    ExportSpecifier, Expression, Function, IfStatement, ImportDeclaration, ImportExpression,
    LogicalExpression, ModuleExportName, NewExpression, Statement, ThrowStatement, TryStatement,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::ScopeFlags;
use oxc_span::{GetSpan, SourceType, Span};
use rustc_hash::FxHashMap;

use super::bundle::{is_module_extension, loads_as_commonjs, static_specifier, url_files};
use super::own_links::Links;
use super::own_path::{Known, Named, Names};
use super::own_programs::programs;
use super::own_shipment::keeps_its_place;
use super::scope;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Opened, listed or handed on, and the program can't do without it.
    Needed,
    /// The same, where the program goes on if it isn't there.
    Spared,
    /// Only asked whether it is there.
    Asked,
    Written,
}

/// A path the module uses, and where.
#[derive(Debug)]
pub struct Use {
    pub named: Named,
    /// A part of the name is only known when the program runs.
    pub computed: bool,
    pub how: How,
    /// Where the module has it, as byte offsets.
    pub at: (usize, usize),
    /// It is only exported here, under this name.
    pub exported: Option<String>,
    /// What is there runs, as a process, a thread or a module.
    pub runs: bool,
    /// The bundled module gives it to `require`, whose argument starts here.
    pub required: Option<usize>,
    /// The module has it from `new URL("./x", import.meta.url)`, so it always ships.
    pub by_url: bool,
    /// The place in a global variable that it starts from. See [`Known::shared`].
    pub shared: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct Uses {
    pub uses: Vec<Use>,
    /// The exports of other modules it uses the paths of.
    pub taken: BTreeSet<(PathBuf, String)>,
}

/// Calls whose first argument is a file to make, change or remove.
const WRITES: &[&str] = &[
    "appendFile",
    "appendFileSync",
    "createWriteStream",
    "mkdir",
    "mkdirSync",
    "rename",
    "renameSync",
    "rm",
    "rmSync",
    "rmdir",
    "rmdirSync",
    "unlink",
    "unlinkSync",
    "writeFile",
    "writeFileSync",
];

/// Calls that put something at their second argument.
const WRITES_TO: &[&str] = &[
    "copyFile",
    "copyFileSync",
    "cp",
    "cpSync",
    "rename",
    "renameSync",
];

/// Calls that only read the file they are given. What else gets a script can run it: a pool of
/// workers, or a class of the program's own.
const READS: &[&str] = &[
    "copy",
    "copyFile",
    "copyFileSync",
    "cp",
    "cpSync",
    "createReadStream",
    "lstat",
    "lstatSync",
    "open",
    "openSync",
    "readFile",
    "readFileSync",
    "sendFile",
    "serveFile",
    "serveStatic",
    "stat",
    "statSync",
];

/// Calls that answer whether a file is there.
const EXISTS: &[&str] = &["exists", "existsSync"];

/// The same, by throwing when it isn't.
const ACCESS: &[&str] = &["access", "accessSync"];

/// Calls that make text of a path.
const WORDS: &[&str] = &["String", "basename", "relative", "stringify"];

/// Packages that open a database to write in it.
const SQLITE: &[&str] = &["better-sqlite3", "node:sqlite", "sqlite", "sqlite3"];

/// The `code` of the error when a file isn't there, and when `require` finds none.
const NOT_THERE: &str = "ENOENT";
const NO_MODULE: &str = "MODULE_NOT_FOUND";

/// Everything `module` does with paths from its own folder. `as_written` is whether it runs
/// as the file it is, and not from the bundle.
pub fn uses(module: &Path, source: &str, links: &Links<'_>, as_written: bool) -> Uses {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        return Uses::default();
    }
    let semantic = scope::names(&parsed.program);
    let commonjs = loads_as_commonjs(module, &parsed.program, links.tsconfig);
    let programs = programs(module, source, links.tsconfig, links.flags);
    let started = programs.started.iter().map(|it| it.at.0);
    // Nothing is put in place of a path in a script that runs as written.
    let (bundled, files) = match as_written {
        true => (BTreeSet::new(), started.chain(programs.files).collect()),
        false => (started.collect(), programs.files.into_iter().collect()),
    };
    let is_kept = |file: &PathBuf| is_module_extension(file) && keeps_its_place(module, file);
    let urls = match as_written {
        true => BTreeSet::new(),
        false => url_files(module, source).filter(is_kept).collect(),
    };
    let mut scan = Scan {
        urls,
        names: Names::read(
            &parsed.program,
            module,
            semantic.scoping(),
            links.around(commonjs, !as_written),
        ),
        bundled,
        files,
        folder: module.parent().filter(|_| as_written),
        databases: BTreeSet::new(),
        requires: BTreeSet::new(),
        inside: false,
        runs: false,
        required: None,
        reads: false,
        takes: Takes::Reads,
        spared: Vec::new(),
        there: Vec::new(),
        made: Vec::new(),
        named: FxHashMap::default(),
        uses: Vec::new(),
    };
    scan.visit_program(&parsed.program);
    let taken = scan.names.taken.into_iter().filter_map(|(from, name)| {
        let from = links.resolve(module, &from)?;
        Some((from.to_path_buf(), name))
    });
    Uses {
        taken: taken.collect(),
        uses: scan.uses,
    }
}

/// What the expression that is being walked does with a path in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
    Reads,
    Writes,
    /// Prints it.
    Nothing,
}

struct Scan<'m, 's> {
    names: Names<'m, 's>,
    /// The scripts for [`Use::by_url`].
    urls: BTreeSet<PathBuf>,
    /// Where the path of a script starts that is bundled, which leaves no path to it.
    bundled: BTreeSet<usize>,
    /// The same, of a script that starts from its own file.
    files: BTreeSet<usize>,
    /// The module's folder, when it runs as written: the bundler didn't follow what it loads.
    folder: Option<&'m Path>,
    /// What the module calls the packages in [`SQLITE`].
    databases: BTreeSet<String>,
    /// What it calls a `require` that `createRequire` made.
    requires: BTreeSet<String>,
    /// The walk is in a path that is already counted, or is the value of a variable.
    inside: bool,
    runs: bool,
    required: Option<usize>,
    reads: bool,
    takes: Takes,
    /// The errors that the program goes on after here: the `code` of each, once for every
    /// `try` and `.catch()` around.
    spared: Vec<&'static str>,
    /// Paths that are there when this code runs, asked in a way that lets the program go
    /// on when they aren't.
    there: Vec<Known>,
    /// The paths that variables hold, and where each is put together.
    made: Vec<(Known, Span)>,
    /// What each path stands for, which takes a look at the disk.
    named: FxHashMap<Known, Option<Named>>,
    uses: Vec<Use>,
}

impl<'a> Scan<'_, '_> {
    /// The paths `expr` can be.
    fn paths(&self, expr: &Expression<'a>) -> Vec<Known> {
        let mut paths = match expr.get_inner_expression() {
            Expression::StringLiteral(_) | Expression::FunctionExpression(_) => Vec::new(),
            _ => self.names.of(expr),
        };
        paths.retain(Known::is_placed);
        paths
    }

    fn count(&mut self, paths: &[Known], at: Span, how: Option<How>) {
        self.count_as(paths, at, how, None);
    }

    fn count_as(&mut self, paths: &[Known], at: Span, how: Option<How>, exported: Option<&str>) {
        let how = match (how, self.takes) {
            (Some(how), _) => how,
            (None, Takes::Nothing) => return,
            (None, Takes::Writes) => How::Written,
            (None, Takes::Reads) => self.read(paths, NOT_THERE),
        };
        for path in paths {
            let file = match self.runs {
                true => with_ending(path),
                false => path.clone(),
            };
            let named = self.named.entry(file.clone());
            let Some(named) = named.or_insert_with(|| file.named()).clone() else {
                continue;
            };
            let made = self.made.iter().find(|(made, _)| made == path);
            let at = made.map_or(at, |(_, at)| *at);
            let is_script = named.pattern.is_none() && is_module_extension(&named.path);
            let by_url = named.pattern.is_none() && self.urls.contains(&named.path);
            self.uses.push(Use {
                named,
                by_url,
                computed: path.path().is_none(),
                how,
                at: (at.start as usize, at.end as usize),
                exported: exported.map(str::to_string),
                runs: self.runs || is_script && !self.reads,
                required: self.required,
                shared: path.shared().map(Path::to_path_buf),
            });
        }
    }

    /// How `paths` are read here, by something that fails with `code` without them.
    fn read(&self, paths: &[Known], code: &'static str) -> How {
        let there = paths.iter().all(|path| self.there.contains(path));
        match there || self.spared.contains(&code) {
            true => How::Spared,
            false => How::Needed,
        }
    }

    /// Count the modules that `name` can lead to in a `require` or an `import()`.
    fn load(&mut self, name: &Expression<'a>) -> bool {
        let mut paths = self.names.of(name);
        if let Some(folder) = self.folder {
            let folder = Known::place(folder).then_text("/");
            for path in paths.iter_mut().filter(|path| path.is_relative()) {
                *path = folder.then(path);
            }
        }
        paths.retain(Known::is_placed);
        if paths.is_empty() || self.inside {
            return false;
        }
        // The bundle can have the module already, and a second copy has a state of its own.
        if paths.iter().any(|path| path.shared().is_some()) {
            self.within(name);
            return true;
        }
        let runs = std::mem::replace(&mut self.runs, true);
        self.required = self.folder.is_none().then(|| name.span().start as usize);
        self.count(&paths, name.span(), Some(self.read(&paths, NO_MODULE)));
        (self.runs, self.required) = (runs, None);
        self.within(name);
        true
    }

    /// Whether this is the `resolve` of a `require`.
    fn is_require_resolve(&self, callee: &Expression<'a>) -> bool {
        let Expression::StaticMemberExpression(member) = callee.get_inner_expression() else {
            return false;
        };
        member.property.name == "resolve"
            && match member.object.get_inner_expression() {
                Expression::Identifier(id) => {
                    id.name == "require" || self.requires.contains(id.name.as_str())
                }
                object => self.makes_require(object),
            }
    }

    fn makes_require(&self, expr: &Expression<'a>) -> bool {
        matches!(expr.get_inner_expression(), Expression::CallExpression(call)
            if self.names.called(&call.callee) == Some("createRequire"))
    }

    /// Count the module that `name` leads to in a `require.resolve`. That looks for the file,
    /// also where the `require` of what it answers gets the module of the bundle.
    fn look_for(&mut self, name: &Expression<'a>) -> bool {
        let paths = self.paths(name);
        if paths.is_empty() {
            return false;
        }
        let files: Vec<Known> = paths.iter().map(with_ending).collect();
        let how = self.read(&paths, NO_MODULE);
        let runs = std::mem::replace(&mut self.runs, false);
        let reads = std::mem::replace(&mut self.reads, true);
        self.count(&files, name.span(), Some(how));
        (self.runs, self.reads) = (runs, reads);
        self.within(name);
        true
    }

    /// Walk `expr`, whose own path is counted already.
    fn within(&mut self, expr: &Expression<'a>) {
        let inside = std::mem::replace(&mut self.inside, true);
        self.visit_expression(expr);
        self.inside = inside;
    }

    /// The value a variable is given is used where the variable is.
    fn give(&mut self, value: &Expression<'a>) {
        let paths = self.paths(value);
        if paths.is_empty() {
            return self.visit_expression(value);
        }
        if !matches!(value.get_inner_expression(), Expression::Identifier(_)) {
            let at = value.span();
            self.made.extend(paths.into_iter().map(|path| (path, at)));
        }
        self.within(value);
    }

    fn taking(&mut self, takes: Takes, walk: impl FnOnce(&mut Self)) {
        let before = std::mem::replace(&mut self.takes, takes);
        walk(self);
        self.takes = before;
    }

    /// Walk code whose errors go to `handler`.
    fn sparing(&mut self, handler: Option<&[Statement<'a>]>, walk: impl FnOnce(&mut Self)) {
        let before = self.spared.len();
        let spared = [NOT_THERE, NO_MODULE].into_iter();
        let spared = spared.filter(|code| handler.is_some_and(|it| goes_on(it, code)));
        self.spared.extend(spared);
        walk(self);
        self.spared.truncate(before);
    }

    /// Walk code that only runs when `paths` are there.
    fn with(&mut self, paths: Vec<Known>, walk: impl FnOnce(&mut Self)) {
        let before = self.there.len();
        self.there.extend(paths);
        walk(self);
        self.there.truncate(before);
    }

    /// Walk the arguments of a call to `name`, which starts with `object`.
    fn call(&mut self, name: Option<&str>, object: Option<&str>, arguments: &[Argument<'a>]) {
        let opened = object.is_some_and(|object| self.databases.contains(object))
            || matches!(name, Some("DatabaseSync"));
        if opened {
            let walk = |scan: &mut Self| {
                for argument in arguments {
                    scan.visit_argument(argument);
                }
            };
            return self.taking(Takes::Writes, walk);
        }
        if object == Some("console") || name.is_some_and(|name| name.ends_with("Error")) {
            return self.taking(Takes::Nothing, |scan| {
                for argument in arguments {
                    scan.visit_argument(argument);
                }
            });
        }
        // `console.log(readFileSync(file))` prints what is in it.
        if self.takes == Takes::Nothing && !name.is_some_and(|name| WORDS.contains(&name)) {
            return self.taking(Takes::Reads, |scan| scan.call(name, object, arguments));
        }
        for (at, argument) in arguments.iter().enumerate() {
            let how = name.and_then(|name| match at {
                0 if WRITES.contains(&name) => Some(How::Written),
                1 if WRITES_TO.contains(&name) => Some(How::Written),
                0 if matches!(name, "open" | "openSync") => match arguments.get(1) {
                    Some(Argument::StringLiteral(flags))
                        if flags.value.contains(['w', 'a', '+']) =>
                    {
                        Some(How::Written)
                    }
                    _ => None,
                },
                0 if EXISTS.contains(&name) || ACCESS.contains(&name) => Some(How::Asked),
                _ => None,
            });
            let paths = match (how, argument.as_expression()) {
                (Some(_), Some(argument)) if !self.inside => self.paths(argument),
                _ => Vec::new(),
            };
            if let (false, Some(argument)) = (paths.is_empty(), argument.as_expression()) {
                self.count(&paths, argument.span(), how);
                self.within(argument);
            } else {
                self.runs = at == 0 && matches!(name, Some("fork" | "Worker"));
                let reads = at == 0 && name.is_some_and(|name| READS.contains(&name));
                let before = std::mem::replace(&mut self.reads, reads);
                self.visit_argument(argument);
                self.reads = before;
                self.runs = false;
            }
        }
    }
}

/// The path of the file that Node loads for `path`, when that has an ending more.
pub fn with_ending(path: &Known) -> Known {
    let endings = [".js", ".json", ".cjs"].map(|ending| path.then_text(ending));
    let found = endings
        .into_iter()
        .find(|it| it.path().is_some_and(|it| it.is_file()));
    match path.path().is_some_and(|it| it.is_file()) {
        true => path.clone(),
        false => found.unwrap_or_else(|| path.clone()),
    }
}

/// The first name of what is called: `fs` for `fs.promises.readFile`.
fn first_name<'e>(callee: &'e Expression<'_>) -> Option<&'e str> {
    match callee.get_inner_expression() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(member) => first_name(&member.object),
        _ => None,
    }
}

impl<'a> Visit<'a> for Scan<'_, '_> {
    // From the outside in, so that a path is counted with all that is joined to it.
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.bundled.contains(&(it.span().start as usize)) {
            return;
        }
        let paths = self.paths(it);
        let inside = self.inside;
        if !paths.is_empty() && !inside {
            let runs = self.runs;
            self.runs |= self.files.contains(&(it.span().start as usize));
            self.count(&paths, it.span(), None);
            self.runs = runs;
        }
        self.inside = !paths.is_empty();
        walk::walk_expression(self, it);
        self.inside = inside;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // `readFile(file).catch(() => null)`
        let caught = matches!(&it.callee, Expression::StaticMemberExpression(member) if member.property.name == "catch");
        let handler = match it.arguments.first() {
            Some(Argument::ArrowFunctionExpression(it)) if caught => Some(&it.body.statements[..]),
            Some(Argument::FunctionExpression(it)) if caught => {
                it.body.as_ref().map(|body| &body.statements[..])
            }
            _ => None,
        };
        self.sparing(handler, |scan| scan.visit_expression(&it.callee));
        let loads = match &it.callee {
            Expression::Identifier(id) => id.name == "require",
            // `require(at)` often follows, and a bundled module has no file beside it.
            Expression::StaticMemberExpression(member) => {
                let of_the_module = match &member.object {
                    Expression::Identifier(id) => id.name == "require",
                    Expression::MetaProperty(_) => true,
                    _ => false,
                };
                self.folder.is_some() && of_the_module && member.property.name == "resolve"
            }
            _ => false,
        };
        if loads
            && let Some(module) = it.arguments.first().and_then(Argument::as_expression)
            && self.load(module)
        {
            return;
        }
        if self.folder.is_none()
            && self.is_require_resolve(&it.callee)
            && let Some(module) = it.arguments.first().and_then(Argument::as_expression)
            && self.look_for(module)
        {
            return;
        }
        let name = self.names.called(&it.callee).map(str::to_string);
        let object = first_name(&it.callee).map(str::to_string);
        self.call(name.as_deref(), object.as_deref(), &it.arguments);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.visit_expression(&it.callee);
        let name = self.names.called(&it.callee).map(str::to_string);
        let object = first_name(&it.callee).map(str::to_string);
        // The script of `new Worker(new URL("./x", import.meta.url))` is bundled.
        let is_bundled = self.folder.is_none()
            && name.as_deref() == Some("Worker")
            && matches!(it.arguments.first(), Some(Argument::NewExpression(url))
                if url.arguments.first().and_then(Argument::as_expression).and_then(static_specifier).is_some());
        let arguments = &it.arguments[usize::from(is_bundled)..];
        self.call(name.as_deref(), object.as_deref(), arguments);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        // In the bundle, the bundler follows it or refuses to build. A flag allows one of a
        // URL.
        let of_a_url = || {
            let mut paths = self.names.of(&it.source).into_iter();
            paths.any(|it| it.path().is_some_and(|path| self.urls.contains(&path)))
        };
        if (self.folder.is_some() || of_a_url()) && !self.load(&it.source) {
            self.visit_expression(&it.source);
        }
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if SQLITE.contains(&it.source.value.as_str()) {
            let locals = it.specifiers.iter().flatten().map(|one| one.local());
            self.databases.extend(locals.map(|id| id.name.to_string()));
        }
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        let Some(value) = &it.init else { return };
        if let Expression::CallExpression(call) = value.get_inner_expression()
            && let Some(required) = call.common_js_require()
            && SQLITE.contains(&required.value.as_str())
        {
            let bound = it.id.get_binding_identifiers();
            let bound = bound.iter().map(|id| id.name.to_string());
            self.databases.extend(bound);
        }
        if let BindingPattern::BindingIdentifier(id) = &it.id
            && self.makes_require(value)
        {
            self.requires.insert(id.name.to_string());
        }
        if matches!(it.id, BindingPattern::BindingIdentifier(_)) {
            self.give(value);
        } else {
            walk::walk_variable_declarator(self, it);
        }
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if matches!(it.left, AssignmentTarget::AssignmentTargetIdentifier(_)) {
            self.give(&it.right);
        } else {
            walk::walk_assignment_expression(self, it);
        }
    }

    // What another module does with a path isn't known here.
    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if let Some(Declaration::VariableDeclaration(declared)) = &it.declaration {
            for one in &declared.declarations {
                if let (Some(id), Some(value)) = (one.id.get_binding_identifier(), &one.init) {
                    let paths = self.paths(value);
                    self.count_as(&paths, value.span(), None, Some(&id.name));
                }
            }
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_specifier(&mut self, it: &ExportSpecifier<'a>) {
        if let ModuleExportName::IdentifierReference(id) = &it.local {
            let mut paths = self.names.held(self.names.symbol(id));
            paths.retain(Known::is_placed);
            self.count_as(&paths, it.span, None, Some(&it.exported.name()));
        }
    }

    fn visit_try_statement(&mut self, it: &TryStatement<'a>) {
        let handler = it.handler.as_ref().map(|it| &it.body.body[..]);
        self.sparing(handler, |scan| scan.visit_block_statement(&it.block));
        let handler: Option<&CatchClause<'a>> = it.handler.as_deref();
        for block in handler.map(|it| &it.body).into_iter().chain(&it.finalizer) {
            self.visit_block_statement(block);
        }
    }

    // A `try` is over when a function made in it runs.
    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let spared = std::mem::take(&mut self.spared);
        walk::walk_function(self, it, flags);
        self.spared = spared;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let spared = std::mem::take(&mut self.spared);
        walk::walk_arrow_function_expression(self, it);
        self.spared = spared;
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        self.visit_expression(&it.test);
        let (then, otherwise) = (Some(&it.consequent), it.alternate.as_ref());
        for (branch, other, when) in [(then, otherwise, true), (otherwise, then, false)] {
            let Some(branch) = branch else { continue };
            let spares = other.is_none_or(|other| goes_on(std::slice::from_ref(other), NOT_THERE));
            let there = match spares {
                true => self.asked(&it.test, when),
                false => Vec::new(),
            };
            self.with(there, |scan| scan.visit_statement(branch));
        }
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        self.visit_expression(&it.test);
        let (then, otherwise) = (&it.consequent, &it.alternate);
        for (branch, other, when) in [(then, otherwise, true), (otherwise, then, false)] {
            let there = match works(|trouble| trouble.visit_expression(other)) {
                true => self.asked(&it.test, when),
                false => Vec::new(),
            };
            self.with(there, |scan| scan.visit_expression(branch));
        }
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        self.visit_expression(&it.left);
        let there = self.asked(&it.left, it.operator.is_and());
        self.with(there, |scan| scan.visit_expression(&it.right));
    }

    fn visit_statements(&mut self, it: &ArenaVec<'a, Statement<'a>>) {
        let before = self.there.len();
        for statement in it {
            self.visit_statement(statement);
            // `if (!existsSync(file)) return defaults;`, and the rest of the block.
            if let Statement::IfStatement(asks) = statement
                && leaves(&asks.consequent)
                && goes_on(std::slice::from_ref(&asks.consequent), NOT_THERE)
            {
                let there = self.asked(&asks.test, false);
                self.there.extend(there);
            }
        }
        self.there.truncate(before);
    }
}

// Whether the program can do without a file. It can when what it does instead is there to
// read: anything that throws, exits or calls a function that could do either says no.

impl<'a> Scan<'_, '_> {
    /// The paths that are there when `test` is `when`, because it asked for them.
    fn asked(&self, test: &Expression<'a>, when: bool) -> Vec<Known> {
        match test.get_inner_expression() {
            Expression::UnaryExpression(not) if not.operator.is_not() => {
                self.asked(&not.argument, !when)
            }
            Expression::AwaitExpression(it) => self.asked(&it.argument, when),
            // Both sides hold when an `&&` does, and when an `||` doesn't.
            Expression::LogicalExpression(it)
                if (it.operator.is_and() && when) || (it.operator.is_or() && !when) =>
            {
                [self.asked(&it.left, when), self.asked(&it.right, when)].concat()
            }
            Expression::CallExpression(call)
                if when
                    && self
                        .names
                        .called(&call.callee)
                        .is_some_and(|it| EXISTS.contains(&it)) =>
            {
                let path = call.arguments.first().and_then(Argument::as_expression);
                path.map_or_else(Vec::new, |path| self.paths(path))
            }
            _ => Vec::new(),
        }
    }
}

/// Whether the program goes on after `statements`, in this function or in what called it.
/// In a handler, `code` is what the error has when the file isn't there.
fn goes_on(statements: &[Statement<'_>], code: &str) -> bool {
    for statement in statements {
        // `if (error.code !== "ENOENT") throw error;` is about another trouble.
        if let Statement::IfStatement(asks) = statement
            && let Some(is_missing) = asks_for(&asks.test, code)
        {
            let missing = match is_missing {
                true => Some(&asks.consequent),
                false => asks.alternate.as_ref(),
            };
            match missing.map(|it| (goes_on(std::slice::from_ref(it), code), leaves(it))) {
                Some((false, _)) => return false,
                Some((true, true)) => return true,
                _ => continue,
            }
        }
        let fine = match statement {
            Statement::BlockStatement(block) => goes_on(&block.body, code),
            _ => works(|trouble| trouble.visit_statement(statement)),
        };
        if !fine {
            return false;
        }
    }
    true
}

/// Whether a comparison of an error's code with `code` holds when it has that one.
fn asks_for(test: &Expression<'_>, code: &str) -> Option<bool> {
    let Expression::BinaryExpression(it) = test.get_inner_expression() else {
        return None;
    };
    let is_code = |side: &Expression<'_>| matches!(side.get_inner_expression(), Expression::StringLiteral(text) if text.value == code);
    (it.operator.is_equality() && (is_code(&it.left) || is_code(&it.right)))
        .then(|| !it.operator.as_str().starts_with('!'))
}

/// Whether a branch ends by leaving the block it is in.
fn leaves(branch: &Statement<'_>) -> bool {
    match branch {
        Statement::BlockStatement(block) => block.body.last().is_some_and(leaves),
        Statement::ReturnStatement(_)
        | Statement::ContinueStatement(_)
        | Statement::BreakStatement(_) => true,
        _ => false,
    }
}

/// Code that throws, or calls what could throw or exit.
#[derive(Default)]
struct Trouble(bool);

fn works(walk: impl FnOnce(&mut Trouble)) -> bool {
    let mut trouble = Trouble::default();
    walk(&mut trouble);
    !trouble.0
}

impl<'a> Visit<'a> for Trouble {
    fn visit_throw_statement(&mut self, _: &ThrowStatement<'a>) {
        self.0 = true;
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.0 |= !matches!(first_name(&it.callee), Some("console" | "JSON" | "Object"));
        walk::walk_call_expression(self, it);
    }

    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}

    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
}
