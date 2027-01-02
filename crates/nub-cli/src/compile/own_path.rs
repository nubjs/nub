//! What a path that starts from where a module is leads to, as far as its source tells.
//!
//! ```text
//! const here = path.dirname(fileURLToPath(import.meta.url));
//! readFile(path.join(here, "..", "data", `${name}.json`));
//! ```
//!
//! That is a folder, `data`, and a name of which the source tells the end. A bundle has no
//! such folder, so each file found this way has to be shipped or spoken of. Which of
//! the two is up to who asks: [`super::own_files`] for a package, and [`super::own_folder`]
//! for the program's own modules.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, AssignmentTarget, BindingIdentifier, BindingPattern, CallExpression,
    ExportDefaultDeclaration, ExportNamedDeclaration, Expression, FormalParameters, Function,
    IdentifierReference, ImportDeclarationSpecifier, NewExpression, ObjectExpression,
    ObjectPropertyKind, Program, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ScopeFlags, Scoping, SymbolId};
use rustc_hash::FxHashMap;

use super::assets::normalize;
use super::bundle::{has_url_scheme, percent_decode, slash_path, static_specifier};
use super::known_imports::{exported_as_default, exported_by, only_return};
use super::own_links::Links;
use super::own_shipment::keeps_its_place;
use super::program_path::own_member;

/// As much of a string as the source tells.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Known {
    /// Where the module is, when the string starts from there.
    from: Option<PathBuf>,
    /// The text after it. Between two of these is something only known when it runs.
    text: Vec<String>,
    /// The place that a module put into a global variable, when it starts from there.
    shared: Option<PathBuf>,
}

impl Known {
    fn text(text: &str) -> Self {
        Self {
            from: None,
            text: vec![text.to_string()],
            shared: None,
        }
    }

    fn unknown() -> Self {
        Self {
            from: None,
            text: vec![String::new(); 2],
            shared: None,
        }
    }

    pub fn place(from: &Path) -> Self {
        Self {
            from: Some(from.to_path_buf()),
            ..Self::text("")
        }
    }

    pub fn then(&self, next: &Self) -> Self {
        // `file:${__filename}` is the module's URL as tsup writes it.
        let adds_nothing = match self.start() {
            "" => true,
            "file:" | "file://" => next.is_placed(),
            _ => false,
        };
        if self.from.is_none() && self.is_whole() && adds_nothing {
            return next.clone();
        }
        let mut both = self.clone();
        both.shared = both.shared.or_else(|| next.shared.clone());
        let mut more = next.text.iter();
        match (next.from.is_none(), both.text.last_mut(), more.next()) {
            (true, Some(end), Some(start)) => {
                end.push_str(start);
                both.text.extend(more.cloned());
            }
            _ => both.text.push(String::new()),
        }
        both
    }

    pub fn then_text(&self, text: &str) -> Self {
        self.then(&Self::text(text))
    }

    /// Whether it starts from where the module is.
    pub fn is_placed(&self) -> bool {
        self.from.is_some()
    }

    /// The place of another module that it starts from, when that one is in a global.
    pub fn shared(&self) -> Option<&Path> {
        self.shared.as_deref()
    }

    fn is_whole(&self) -> bool {
        self.text.len() == 1
    }

    /// The text up to the first thing only known when it runs.
    fn start(&self) -> &str {
        &self.text[0]
    }

    /// `./x` or `../x`.
    pub fn is_relative(&self) -> bool {
        self.from.is_none() && (self.start().starts_with("./") || self.start().starts_with("../"))
    }

    /// The folder it leads into, and the start of a name in there.
    pub fn split(&self) -> Option<(PathBuf, String)> {
        let from = self.from.as_deref()?;
        let Some((folder, name)) = self.start().rsplit_once('/') else {
            let name = from.file_name()?.to_str()?;
            return Some((
                from.parent()?.to_path_buf(),
                format!("{name}{}", self.start()),
            ));
        };
        let folder = format!("{}{folder}", from.to_str()?);
        Some((normalize(Path::new(&folder)), name.to_string()))
    }

    /// The whole path.
    pub fn path(&self) -> Option<PathBuf> {
        let (folder, name) = self.split()?;
        self.is_whole().then(|| normalize(&folder.join(name)))
    }

    /// The text of it as a `require` in `folder` names it: `../routes/` and `.js` for
    /// `join(__dirname, "..", "routes", `${name}.js`)`.
    pub fn seen_from(&self, folder: &Path) -> Option<Vec<String>> {
        let ends_in_folder = self.is_whole() && self.start().ends_with('/');
        let (into, name) = match self.path() {
            Some(path) if ends_in_folder => (path, String::new()),
            Some(path) => {
                let name = path.file_name()?.to_str()?.to_string();
                (path.parent()?.to_path_buf(), name)
            }
            None => self.split()?,
        };
        let step = pathdiff::diff_paths(into, folder).filter(|step| step.is_relative())?;
        let start = match slash_path(&step).as_str() {
            "" => format!("./{name}"),
            step if step.split('/').next() == Some("..") => format!("{step}/{name}"),
            step => format!("./{step}/{name}"),
        };
        let rest = self.text[1..].iter().cloned();
        Some(std::iter::once(start).chain(rest).collect())
    }

    /// The folder it looks in, when what comes after is a value: `${dir}/x-${name}`, and
    /// not `${dir}: ${message}`, whose text only makes another name of the last one.
    pub fn searched(&self) -> Option<PathBuf> {
        let from = self.from.as_deref().filter(|_| !self.is_whole())?;
        if self.start().is_empty() {
            return from.is_dir().then(|| from.to_path_buf());
        }
        let (folder, _) = self.start().contains('/').then(|| self.split())??;
        folder.is_dir().then_some(folder)
    }

    /// The files or the folder it stands for: the whole path, or a folder that is there
    /// and what the source tells of the names in it.
    pub fn named(&self) -> Option<Named> {
        if let Some(path) = self.path() {
            let pattern = None;
            return Some(Named { path, pattern });
        }
        let path = self.searched()?;
        let start = match self.start() {
            "" => "",
            start => start.rsplit('/').next()?,
        };
        let mut fixed = vec![start.to_string()];
        fixed.extend_from_slice(&self.text[1..]);
        let pattern = Pattern::new(fixed);
        Some(Named { path, pattern })
    }

    /// The folder it is in.
    fn parent(&self) -> Option<Self> {
        Some(self.at(self.path()?.parent()?))
    }

    /// Another place that this one leads to.
    fn at(&self, place: &Path) -> Self {
        Self {
            shared: self.shared.clone(),
            ..Self::place(place)
        }
    }

    /// The folder a `require` that `createRequire` makes for this place looks from.
    pub fn required_from(&self) -> Option<PathBuf> {
        let path = self.path()?;
        if self.start().ends_with('/') {
            Some(path)
        } else {
            path.parent().map(Path::to_path_buf)
        }
    }

    /// The folder that a URL's relative references start from.
    fn url_folder(&self) -> Option<Self> {
        if self.is_whole() && self.start().ends_with('/') {
            Some(self.at(&self.path()?))
        } else {
            self.parent()
        }
    }

    /// As a reference to a place beside a URL, which `https://x` and `/x` are not.
    fn beside_url(&self) -> Option<Self> {
        if self.is_placed()
            || self.start().starts_with(['/', '\\'])
            || has_url_scheme(self.start())
            || self.text.iter().any(|text| text.contains(['?', '#']))
        {
            return None;
        }
        let decoded = self.text.iter().map(|text| percent_decode(text));
        let mut beside = Self {
            from: None,
            text: decoded.collect::<Option<_>>()?,
            shared: None,
        };
        let last = self.start().rsplit('/').next();
        if self.is_whole() && matches!(last, Some("." | "..")) {
            beside.text[0].push('/');
        }
        Some(beside)
    }
}

/// What a path stands for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Named {
    pub path: PathBuf,
    /// Which files of the folder `path`, when it isn't all of them.
    pub pattern: Option<Pattern>,
}

/// The text around what is only known when the program runs: `["", ".js"]` for
/// `${name}.js`. What is between can hold a `/`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pattern(Vec<String>);

impl Pattern {
    /// `None` when every file matches, or when the text goes up again from a folder that
    /// isn't known.
    pub fn new(fixed: Vec<String>) -> Option<Self> {
        let climbs = |text: &String| text.split('/').any(|name| name == "..");
        (fixed.iter().any(|text| !text.is_empty()) && !fixed.iter().any(climbs))
            .then_some(Self(fixed))
    }

    /// Whether the path of something in the folder that is called `name` could match.
    pub fn begins(&self, name: &str) -> bool {
        name.starts_with(self.0[0].as_str())
    }

    /// Whether a file of the folder matches, by its `/`-separated path in there.
    pub fn matches(&self, name: &str) -> bool {
        let Some((last, before)) = self.0.split_last() else {
            return true;
        };
        let mut rest = name;
        for (at, text) in before.iter().enumerate() {
            let found = match at {
                0 => rest.starts_with(text.as_str()).then_some(0),
                _ => rest.find(text.as_str()),
            };
            let Some(found) = found else { return false };
            rest = &rest[found + text.len()..];
        }
        rest.ends_with(last.as_str())
    }
}

impl std::fmt::Display for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("*"))
    }
}

/// How many values something can have before only what they share is kept.
const VALUES: usize = 8;

/// Each of `values` once, and none when nothing is known of any. Of too many, the folder
/// they have in common.
fn distinct(values: impl IntoIterator<Item = Known>) -> Vec<Known> {
    let mut each = Vec::new();
    let mut shared: BTreeMap<_, String> = BTreeMap::new();
    for value in values {
        if each.len() <= VALUES && !each.contains(&value) {
            each.push(value.clone());
        }
        let start = value.start().to_string();
        let folder = shared.entry((value.from, value.shared)).or_insert(start);
        let same = folder
            .bytes()
            .zip(value.text[0].bytes())
            .take_while(|(one, other)| one == other)
            .count();
        if same < folder.len() {
            // A `/` is where a character starts, whatever the ones around it are.
            folder.truncate(
                folder.as_bytes()[..same]
                    .iter()
                    .rposition(|b| *b == b'/')
                    .map_or(0, |at| at + 1),
            );
        }
    }
    if each == [Known::unknown()] {
        return Vec::new();
    }
    if each.len() <= VALUES {
        return each;
    }
    let folders = shared.into_iter().map(|((from, shared), folder)| Known {
        from,
        text: vec![folder, String::new()],
        shared,
    });
    folders.collect()
}

/// `values` with the one that no values stand for.
fn filled(values: Vec<Known>) -> Vec<Known> {
    match values.is_empty() {
        true => vec![Known::unknown()],
        false => values,
    }
}

/// What something is that can be one or the other.
fn either(one: Vec<Known>, other: Vec<Known>) -> Vec<Known> {
    if one.is_empty() && other.is_empty() {
        return one;
    }
    distinct(filled(one).into_iter().chain(filled(other)))
}

/// Each of `values` with each of `next` after it.
fn joined(values: Vec<Known>, next: Vec<Known>) -> Vec<Known> {
    if values.is_empty() && next.is_empty() {
        return next;
    }
    let (values, next) = (filled(values), filled(next));
    distinct(
        values
            .iter()
            .flat_map(|value| next.iter().map(|next| value.then(next))),
    )
}

/// Calls that hand back the path they are given, in this form or another.
const SAME_PATH: &[&str] = &[
    "String",
    "decodeURI",
    "decodeURIComponent",
    "fileURLToPath",
    "normalize",
    "pathToFileURL",
    "realpathSync",
];

/// Where Nitro 2, which builds Nuxt's server, keeps the `import.meta` of its entry.
const NITRO_META: &str = "_importMeta_";

/// What an object holds: the names that lead to a value, and what it can be.
pub type Table = Vec<(Vec<String>, Vec<Known>)>;

/// What a module doesn't say itself.
#[derive(Clone, Copy, Default)]
pub struct Around<'l> {
    /// Node loads it as CommonJS, so it is given `__dirname`.
    pub commonjs: bool,
    /// The bundle puts a file that `new URL("./x", import.meta.url)` names beside the
    /// chunk and points the URL there, so it is no path to that file.
    pub places_urls: bool,
    /// What the modules of the program export, and the globals they set.
    pub links: Option<&'l Links<'l>>,
    /// A parameter holds what the module calls the function with. It can be anything beside
    /// that when others can call the function too.
    pub calls: bool,
    /// Tell only what holds whoever calls the module. Where files are looked for, a place
    /// too many does no harm, but a `require` followed from the wrong folder loads another
    /// version of a package. So a parameter, a variable that is assigned to or declared
    /// twice, and what is in an object all count as unknown.
    pub settled: bool,
}

/// What the variables of a module are given, for those that hold a name or a part of one.
pub struct Names<'m, 's> {
    module: &'m Path,
    scoping: &'s Scoping,
    around: Around<'m>,
    /// The name a function has where it comes from, when it has another here.
    renamed: BTreeMap<SymbolId, String>,
    held: FxHashMap<SymbolId, Vec<Known>>,
    /// What an object written out in full holds, by the names that lead to it.
    tables: BTreeMap<SymbolId, Table>,
    /// The global variables that it tells where it is, as `globalThis` holds them.
    pub globals: Table,
    /// What a function returns that takes nothing and does nothing else.
    results: BTreeMap<SymbolId, Vec<Known>>,
    /// The exports it imports, as the import names the module.
    pub taken: BTreeSet<(String, String)>,
    /// What the reading that is under way has found so far.
    seen: FxHashMap<SymbolId, Vec<Known>>,
    /// The variable being given a value.
    giving: Option<SymbolId>,
    /// The parameters of each function that has a name. See [`Around::calls`].
    parameters: BTreeMap<SymbolId, Vec<Option<SymbolId>>>,
    /// Those of them that something else calls too, or with arguments that aren't seen.
    passed_on: BTreeSet<SymbolId>,
}

impl<'m, 's> Names<'m, 's> {
    pub fn read(
        program: &Program<'_>,
        module: &'m Path,
        scoping: &'s Scoping,
        around: Around<'m>,
    ) -> Self {
        let mut names = Self {
            module,
            scoping,
            around,
            renamed: BTreeMap::new(),
            held: FxHashMap::default(),
            tables: BTreeMap::new(),
            globals: Table::new(),
            results: BTreeMap::new(),
            taken: BTreeSet::new(),
            seen: FxHashMap::default(),
            giving: None,
            parameters: BTreeMap::new(),
            passed_on: BTreeSet::new(),
        };
        if around.calls {
            let mut functions = Functions {
                scoping,
                parameters: BTreeMap::new(),
                calls: BTreeMap::new(),
                exported: BTreeSet::new(),
            };
            functions.visit_program(program);
            names.passed_on = functions.passed_on();
            names.parameters = functions.parameters;
        }
        let mut giving = Giving {
            calls: around.calls,
            all: Vec::new(),
        };
        giving.visit_program(program);
        // A variable can be read above where it is given its value.
        for _ in 0..ROUNDS {
            names.globals.clear();
            for it in &giving.all {
                names.take_in(it);
            }
            let seen = std::mem::take(&mut names.seen);
            let nothing = names.tables.is_empty()
                && names.results.is_empty()
                && seen.values().all(Vec::is_empty);
            let settled = nothing || seen == names.held;
            names.held = seen;
            if settled {
                break;
            }
        }
        names
    }

    /// The name of what is called, as its module has it: `join` for the `j` of
    /// `import { join as j } from "path"`.
    pub fn called<'e>(&'e self, callee: &'e Expression<'_>) -> Option<&'e str> {
        if let Expression::Identifier(id) = callee.get_inner_expression()
            && let Some(name) = self.symbol(id).and_then(|id| self.renamed.get(&id))
        {
            return Some(name);
        }
        called(callee)
    }

    /// Everything `expr` can be, with [`Known::unknown`] for what the source doesn't tell,
    /// and nothing at all when that is all of it.
    pub fn of(&self, expr: &Expression<'_>) -> Vec<Known> {
        self.within(expr, DEPTH)
    }

    fn within(&self, expr: &Expression<'_>, depth: u32) -> Vec<Known> {
        let Some(depth) = depth.checked_sub(1) else {
            return Vec::new();
        };
        let of = |expr: &Expression<'_>| self.within(expr, depth);
        let argument = |arguments: &[Argument<'_>], at: usize| {
            let argument = arguments.get(at).and_then(Argument::as_expression);
            argument.map_or_else(Vec::new, of)
        };
        // The placed ones, or what `to` makes of them.
        let placed = |values: Vec<Known>, to: fn(&Known) -> Option<Known>| {
            distinct(values.iter().map(|value| {
                let made = value.is_placed().then(|| to(value)).flatten();
                made.unwrap_or_else(Known::unknown)
            }))
        };
        let same = |value: &Known| Some(value.clone());
        if let Some((name, _)) = own_member(expr) {
            return self.own(name);
        }
        if !self.around.settled
            && let Some(listed) = self.listed(expr)
        {
            return listed;
        }
        match expr.get_inner_expression() {
            Expression::StringLiteral(text) => vec![Known::text(&text.value)],
            Expression::TemplateLiteral(template) => {
                let mut known = vec![Known::text("")];
                for (at, quasi) in template.quasis.iter().enumerate() {
                    let text = quasi.value.cooked.as_ref().unwrap_or(&quasi.value.raw);
                    if !text.is_empty() {
                        known = joined(known, vec![Known::text(text)]);
                    }
                    if let Some(value) = template.expressions.get(at) {
                        known = joined(known, of(value));
                    }
                }
                known
            }
            Expression::BinaryExpression(sum) if sum.operator.as_str() == "+" => {
                joined(of(&sum.left), of(&sum.right))
            }
            Expression::ConditionalExpression(it) => match self.holds_in_node(&it.test) {
                Some(true) => of(&it.consequent),
                Some(false) => of(&it.alternate),
                None => either(of(&it.consequent), of(&it.alternate)),
            },
            // With nothing in `it`, `require(it && file)` stops, so the file isn't settled.
            // Where files are looked for, it counts.
            Expression::LogicalExpression(both) if both.operator.is_and() => {
                match self.around.settled && self.holds_in_node(&both.left) != Some(true) {
                    true => either(Vec::new(), of(&both.right)),
                    false => of(&both.right),
                }
            }
            Expression::LogicalExpression(it) => {
                let first = match it.left.get_inner_expression() {
                    // `it && file || other` is `other` with nothing in `it`.
                    Expression::LogicalExpression(both)
                        if both.operator.is_and() && it.operator.is_or() =>
                    {
                        &both.right
                    }
                    first => first,
                };
                either(of(first), of(&it.right))
            }
            Expression::Identifier(id) => match self.symbol(id) {
                Some(symbol) if self.giving == Some(symbol) || self.is_open(symbol) => Vec::new(),
                symbol @ Some(_) => self.held(symbol),
                None if self.around.commonjs && id.name == "__dirname" => self.own("dirname"),
                None if self.around.commonjs && id.name == "__filename" => self.own("filename"),
                None => Vec::new(),
            },
            Expression::StaticMemberExpression(member) => match member.property.name.as_str() {
                "href" | "pathname" => placed(of(&member.object), same),
                // [`super::module_place`] writes these two as the names above.
                "filename" if self.is_module(&member.object) => self.own("filename"),
                "path" if self.is_module(&member.object) => self.own("dirname"),
                name => match member.object.get_inner_expression() {
                    // Where the module that sets it isn't known, this one's folder is near.
                    Expression::StaticMemberExpression(meta)
                        if meta.property.name == NITRO_META =>
                    {
                        self.own(name)
                    }
                    _ => Vec::new(),
                },
            },
            Expression::NewExpression(new) if self.called(&new.callee) == Some("URL") => {
                if new.arguments.len() == 1 {
                    return placed(argument(&new.arguments, 0), same);
                }
                let bases = placed(argument(&new.arguments, 1), Known::url_folder);
                if bases.is_empty()
                    || self.makes_absolute(new)
                    || (self.around.places_urls && self.is_placed(new))
                {
                    return Vec::new();
                }
                let names = filled(argument(&new.arguments, 0));
                distinct(bases.iter().flat_map(|base| {
                    names.iter().map(|name| match name.beside_url() {
                        Some(name) if base.is_placed() => base.then_text("/").then(&name),
                        _ => Known::unknown(),
                    })
                }))
            }
            Expression::CallExpression(call) => match self.called(&call.callee) {
                Some(name @ ("join" | "resolve")) => {
                    let paths = placed(argument(&call.arguments, 0), same);
                    if paths.is_empty() {
                        return paths;
                    }
                    let starts_over = |next: &Known| {
                        name == "resolve"
                            && (next.start().starts_with(['/', '\\'])
                                || has_url_scheme(next.start()))
                    };
                    call.arguments.iter().skip(1).fold(paths, |paths, next| {
                        let next = filled(next.as_expression().map_or_else(Vec::new, of));
                        distinct(paths.iter().flat_map(|path| {
                            next.iter().map(|next| match path.is_placed() {
                                true if !starts_over(next) => path.then_text("/").then(next),
                                _ => Known::unknown(),
                            })
                        }))
                    })
                }
                Some("dirname") => placed(argument(&call.arguments, 0), Known::parent),
                Some("toString") => match call.callee.get_inner_expression() {
                    Expression::StaticMemberExpression(member) => placed(of(&member.object), same),
                    _ => Vec::new(),
                },
                Some(name) if SAME_PATH.contains(&name) => {
                    placed(argument(&call.arguments, 0), same)
                }
                _ => match call.callee.get_inner_expression() {
                    Expression::Identifier(id) => self
                        .symbol(id)
                        .and_then(|function| self.results.get(&function))
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                },
            },
            _ => Vec::new(),
        }
    }

    /// Whether `typeof document === "undefined"`, which a build for CommonJS writes ahead of
    /// a module's address, and which a minifier makes `typeof document > "u"`.
    fn holds_in_node(&self, test: &Expression<'_>) -> Option<bool> {
        let test = match test.get_inner_expression() {
            Expression::BinaryExpression(test) => test,
            Expression::LogicalExpression(both) if both.operator.is_and() => {
                return Some(self.holds_in_node(&both.left)? && self.holds_in_node(&both.right)?);
            }
            _ => return None,
        };
        let operator = test.operator.as_str();
        let (asked, operator, kind) = match (&test.left, &test.right) {
            (Expression::UnaryExpression(asked), Expression::StringLiteral(kind)) => {
                (asked, operator, kind)
            }
            // Terser writes the text first.
            (Expression::StringLiteral(kind), Expression::UnaryExpression(asked)) => {
                let turned = match operator {
                    "<" => ">",
                    ">" => "<",
                    same => same,
                };
                (asked, turned, kind)
            }
            _ => return None,
        };
        let of_a_page = matches!(&asked.argument, Expression::Identifier(id)
            if matches!(id.name.as_str(), "document" | "location" | "window")
                && self.symbol(id).is_none());
        if !asked.operator.is_typeof() || !of_a_page {
            return None;
        }
        match (operator, kind.value.as_str()) {
            ("===" | "==", "undefined") | (">", "u") => Some(true),
            ("!==" | "!=", "undefined") | ("<", "u") => Some(false),
            _ => None,
        }
    }

    /// `new URL(id, import.meta.url)` is as often an address made absolute.
    fn makes_absolute(&self, new: &NewExpression<'_>) -> bool {
        let own = new.arguments.get(1).and_then(Argument::as_expression);
        let own = own.and_then(own_member).is_some();
        let name = new.arguments.first().and_then(Argument::as_expression);
        own && name.is_some_and(|name| {
            !matches!(
                name,
                Expression::TemplateLiteral(_) | Expression::BinaryExpression(_)
            ) && self.of(name).is_empty()
        })
    }

    /// Whether `new` is a URL of a file for the bundle to place.
    fn is_placed(&self, new: &NewExpression<'_>) -> bool {
        let argument = |at: usize| new.arguments.get(at).and_then(Argument::as_expression);
        let base = argument(1).and_then(own_member);
        base.is_some_and(|(name, _)| name == "url")
            && argument(0)
                .and_then(static_specifier)
                .and_then(|name| Known::text(&name).beside_url())
                .and_then(|name| {
                    let own = self.own("dirname");
                    own.first()?.then_text("/").then(&name).path()
                })
                .is_some_and(|path| path.is_file() && !keeps_its_place(self.module, &path))
    }

    /// What `files[id].path` or `folders.views` can be, when the object is written out.
    fn listed(&self, expr: &Expression<'_>) -> Option<Vec<Known>> {
        let found = self.under(expr)?.into_iter();
        let values = found.filter(|(below, _)| below.is_empty());
        let values = distinct(values.flat_map(|(_, values)| values.iter().cloned()));
        (!values.is_empty()).then_some(values)
    }

    /// What the object that `expr` leads to holds: what is left of the names that lead to
    /// each value, and what it can be.
    fn under(&self, expr: &Expression<'_>) -> Option<Vec<(&[String], &[Known])>> {
        let mut names = Vec::new();
        let mut at = expr.get_inner_expression();
        let table = loop {
            at = match at {
                Expression::StaticMemberExpression(member) => {
                    names.push(Some(member.property.name.as_str()));
                    member.object.get_inner_expression()
                }
                Expression::ComputedMemberExpression(member) => {
                    names.push(match &member.expression {
                        Expression::StringLiteral(name) => Some(name.value.as_str()),
                        _ => None,
                    });
                    member.object.get_inner_expression()
                }
                Expression::Identifier(id) => match self.symbol(id) {
                    Some(symbol) => break self.tables.get(&symbol)?,
                    None if self.around.commonjs && COMMONJS.contains(&id.name.as_str()) => {
                        return None;
                    }
                    None => {
                        if !is_global_object(id) {
                            names.push(Some(id.name.as_str()));
                        }
                        // `globalThis[name]` can be anything.
                        names.last().copied().flatten()?;
                        break &self.around.links?.globals;
                    }
                },
                _ => return None,
            }
        };
        names.reverse();
        let found = table.iter().filter_map(|(path, values)| {
            let (first, below) = path.split_at_checked(names.len())?;
            let mut each = first.iter().zip(&names);
            each.all(|(one, name)| name.is_none_or(|name| name == one))
                .then_some((below, &values[..]))
        });
        Some(found.collect())
    }

    /// What a variable holds that is given a part of an object: `const file = files[id]`.
    fn part(&self, expr: &Expression<'_>) -> Table {
        let mut parts: BTreeMap<&[String], Vec<Known>> = BTreeMap::new();
        for (below, values) in self.under(expr).into_iter().flatten() {
            if !below.is_empty() {
                parts.entry(below).or_default().extend_from_slice(values);
            }
        }
        let parts = parts.into_iter();
        parts
            .map(|(below, values)| (below.to_vec(), distinct(values)))
            .collect()
    }

    /// What `object` holds, for the objects in it too.
    fn list(&self, object: &ObjectExpression<'_>, path: &mut Vec<String>, table: &mut Table) {
        for property in &object.properties {
            let ObjectPropertyKind::ObjectProperty(property) = property else {
                continue;
            };
            let Some(name) = property.key.static_name() else {
                continue;
            };
            if let Expression::ObjectExpression(object) = property.value.get_inner_expression() {
                path.push(name.into_owned());
                self.list(object, path, table);
                path.pop();
                continue;
            }
            let values = self.of(&property.value);
            if !values.is_empty() {
                let mut path = path.clone();
                path.push(name.into_owned());
                table.push((path, values));
            }
        }
    }

    /// Whether a variable can hold what isn't seen here. See [`Around::settled`].
    fn is_open(&self, symbol: SymbolId) -> bool {
        self.around.settled
            && (self.scoping.symbol_is_mutated(symbol)
                || !self.scoping.symbol_redeclarations(symbol).is_empty())
    }

    /// `import.meta.<name>`.
    fn own(&self, name: &str) -> Vec<Known> {
        self.location(self.module, name)
    }

    fn location(&self, module: &Path, name: &str) -> Vec<Known> {
        let place = match name {
            "url" | "filename" => Some(module),
            "dirname" => module.parent(),
            _ => None,
        };
        place.map(Known::place).into_iter().collect()
    }

    /// The `module` that Node gives a CommonJS file.
    fn is_module(&self, expr: &Expression<'_>) -> bool {
        let Expression::Identifier(id) = expr.get_inner_expression() else {
            return false;
        };
        self.around.commonjs && id.name == "module" && self.symbol(id).is_none()
    }

    /// What a variable can hold.
    pub fn held(&self, symbol: Option<SymbolId>) -> Vec<Known> {
        let held = symbol.and_then(|it| self.held.get(&it).or_else(|| self.seen.get(&it)));
        held.cloned().unwrap_or_default()
    }

    pub fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }

    /// Give a variable the export `name` of another module.
    fn import(&mut self, id: &BindingIdentifier<'_>, from: &str, name: &str) {
        let links = self.around.links;
        let exports = links.and_then(|it| it.exports(self.module, from));
        if let Some(values) = exports.and_then(|it| it.get(name))
            && let Some(symbol) = id.symbol_id.get()
        {
            self.taken.insert((from.to_string(), name.to_string()));
            self.seen.insert(symbol, values.clone());
        }
    }

    fn rename(&mut self, id: &BindingIdentifier<'_>, name: &str) {
        if let Some(symbol) = id.symbol_id.get()
            && id.name != name
        {
            self.renamed.insert(symbol, name.to_string());
        }
    }

    fn take_in(&mut self, it: &AstKind<'_>) {
        match it {
            AstKind::VariableDeclarator(it) => self.declare(it),
            AstKind::Function(it) => self.returns(it.id.as_ref(), result_of(it)),
            AstKind::ImportDeclaration(it) => {
                for specifier in it.specifiers.iter().flatten() {
                    if let ImportDeclarationSpecifier::ImportSpecifier(one) = specifier {
                        let name = one.imported.name();
                        self.rename(&one.local, &name);
                        self.import(&one.local, &it.source.value, &name);
                    }
                }
            }
            AstKind::AssignmentExpression(it) => match &it.left {
                AssignmentTarget::AssignmentTargetIdentifier(id) => {
                    let added = it.operator.as_str() == "+=";
                    self.hold(self.symbol(id), &it.right, added);
                }
                AssignmentTarget::StaticMemberExpression(member) => {
                    if let Expression::Identifier(id) = member.object.get_inner_expression()
                        && matches!(it.operator.as_str(), "=" | "||=" | "??=")
                        && is_global_object(id)
                        && self.symbol(id).is_none()
                    {
                        self.share(&member.property.name, &it.right);
                    }
                }
                _ => {}
            },
            AstKind::CallExpression(it) => {
                if let Expression::Identifier(id) = it.callee.get_inner_expression()
                    && let Some(function) = self.symbol(id)
                    && let Some(parameters) = self.parameters.get(&function)
                {
                    for (parameter, given) in parameters.clone().into_iter().zip(&it.arguments) {
                        let (Some(symbol), Some(given)) = (parameter, given.as_expression()) else {
                            continue;
                        };
                        self.hold(parameter, given, false);
                        if self.passed_on.contains(&function)
                            && let Some(held) = self.seen.get_mut(&symbol)
                        {
                            *held = either(std::mem::take(held), Vec::new());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn declare(&mut self, it: &VariableDeclarator<'_>) {
        match (&it.id, &it.init) {
            (BindingPattern::BindingIdentifier(id), Some(init)) => {
                match init.get_inner_expression() {
                    Expression::StaticMemberExpression(member) => {
                        self.rename(id, &member.property.name);
                    }
                    Expression::ArrowFunctionExpression(it)
                        if it.params.is_empty() && !it.r#async =>
                    {
                        let result = it.get_expression().or_else(|| only_return(&it.body));
                        self.returns(Some(id), result);
                    }
                    Expression::FunctionExpression(it) => self.returns(Some(id), result_of(it)),
                    Expression::ObjectExpression(object) => {
                        let mut table = Vec::new();
                        self.list(object, &mut Vec::new(), &mut table);
                        if let Some(symbol) = id.symbol_id.get().filter(|_| !table.is_empty()) {
                            self.tables.insert(symbol, table);
                        }
                    }
                    _ => {}
                }
                let part = self.part(init);
                if let Some(symbol) = id.symbol_id.get().filter(|_| !part.is_empty()) {
                    self.tables.insert(symbol, part);
                }
                self.hold(id.symbol_id.get(), init, false);
            }
            (BindingPattern::ObjectPattern(taken), _) => {
                for property in &taken.properties {
                    if let BindingPattern::BindingIdentifier(id) = &property.value
                        && let Some(name) = property.key.static_name()
                    {
                        self.rename(id, &name);
                    }
                }
            }
            _ => {}
        }
    }

    /// Note the global variable `name` when it is told where this module is, or a folder
    /// around it. A path to anything else ships where it is put together.
    fn share(&mut self, name: &str, value: &Expression<'_>) {
        let mut path = vec![name.to_string()];
        let mut given = Table::new();
        if let Expression::ObjectExpression(object) = value.get_inner_expression() {
            self.list(object, &mut path, &mut given);
        } else {
            let part = self.part(value).into_iter();
            given.extend(part.map(|(below, values)| ([path.clone(), below].concat(), values)));
            given.push((path, self.of(value)));
        }
        for (names, values) in given {
            let places = values.into_iter().filter_map(|value| {
                let place = value.path().filter(|it| self.module.starts_with(it))?;
                let shared = Some(place);
                Some(Known { shared, ..value })
            });
            let values: Vec<_> = places.collect();
            if !values.is_empty() {
                self.globals.push((names, values));
            }
        }
    }

    /// Note what a call of the function `id` gives, when it is always the same.
    fn returns(&mut self, id: Option<&BindingIdentifier<'_>>, result: Option<&Expression<'_>>) {
        let values = result.map_or_else(Vec::new, |result| self.of(result));
        if let Some(function) = id.and_then(|id| id.symbol_id.get())
            && !values.is_empty()
            && !self.scoping.symbol_is_mutated(function)
        {
            self.results.insert(function, values);
        }
    }

    /// Note that a variable is given `value`, added to what it holds or in its place.
    fn hold(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>, added: bool) {
        self.giving = symbol;
        let values = self.of(value);
        self.giving = None;
        let Some(symbol) = symbol else { return };
        let values = match self.seen.remove(&symbol) {
            Some(held) if added => either(held.clone(), joined(held, values)),
            Some(held) => either(held, values),
            None if added => joined(Vec::new(), values),
            None => values,
        };
        self.seen.insert(symbol, values);
    }
}

/// What Node gives each CommonJS module, whatever a global of that name holds.
const COMMONJS: &[&str] = &["__dirname", "__filename", "exports", "module", "require"];

/// Whether `id` is what the global object is called, where no variable has that name.
fn is_global_object(id: &IdentifierReference<'_>) -> bool {
    matches!(id.name.as_str(), "global" | "globalThis")
}

/// How deep an expression is followed.
const DEPTH: u32 = 32;

/// How often a module's variables are gone through, for the ones that are read above where
/// they are given their value. Packages settle within five rounds, and one that adds to a
/// variable in a loop never does.
const ROUNDS: u32 = 8;

/// The last name of what is called: `join` for `join`, `path.join` and `(0, path.join)`.
pub fn called<'e>(callee: &'e Expression<'_>) -> Option<&'e str> {
    match callee.get_inner_expression() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(member) => Some(member.property.name.as_str()),
        Expression::SequenceExpression(sequence) => called(sequence.expressions.last()?),
        _ => None,
    }
}

/// What `function` returns, when it takes nothing and does nothing else.
fn result_of<'b, 'a>(function: &'b Function<'a>) -> Option<&'b Expression<'a>> {
    let plain = function.params.is_empty() && !function.r#async && !function.generator;
    function
        .body
        .as_deref()
        .filter(|_| plain)
        .and_then(only_return)
}

/// Everything in a module that can give a variable something, in the order it is written.
struct Giving<'a> {
    /// A call can, to a parameter. See [`Around::calls`].
    calls: bool,
    all: Vec<AstKind<'a>>,
}

impl<'a> Visit<'a> for Giving<'a> {
    fn enter_node(&mut self, it: AstKind<'a>) {
        let gives = match it {
            AstKind::VariableDeclarator(_)
            | AstKind::ImportDeclaration(_)
            | AstKind::AssignmentExpression(_) => true,
            AstKind::Function(it) => it.is_declaration(),
            AstKind::CallExpression(_) => self.calls,
            _ => false,
        };
        if gives {
            self.all.push(it);
        }
    }
}

/// The functions of a module that have a name, and who calls them.
struct Functions<'s> {
    scoping: &'s Scoping,
    parameters: BTreeMap<SymbolId, Vec<Option<SymbolId>>>,
    /// How many of its uses are a call that shows what it is given.
    calls: BTreeMap<SymbolId, usize>,
    /// The ones that have a use which is no use of their name.
    exported: BTreeSet<SymbolId>,
}

impl Functions<'_> {
    fn note(&mut self, name: Option<&BindingIdentifier<'_>>, parameters: &FormalParameters<'_>) {
        if let Some(function) = name.and_then(|name| name.symbol_id.get()) {
            // One with a default value can hold that too, so it counts as unknown.
            let parameters = parameters.items.iter().map(|it| match &it.pattern {
                BindingPattern::BindingIdentifier(id) if it.initializer.is_none() => {
                    id.symbol_id.get()
                }
                _ => None,
            });
            self.parameters.insert(function, parameters.collect());
        }
    }

    /// The functions that are used for more than such calls, as in `files.map(load)`.
    fn passed_on(&self) -> BTreeSet<SymbolId> {
        let functions = self.parameters.keys().copied();
        functions
            .filter(|function| {
                let calls = self.calls.get(function).copied().unwrap_or_default();
                self.exported.contains(function)
                    || calls < self.scoping.get_resolved_reference_ids(*function).len()
            })
            .collect()
    }
}

impl<'a> Visit<'a> for Functions<'_> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(id) = it.callee.get_inner_expression()
            && !it.arguments.iter().any(Argument::is_spread)
            && let Some(reference) = id.reference_id.get()
            && let Some(function) = self.scoping.get_reference(reference).symbol_id()
        {
            *self.calls.entry(function).or_default() += 1;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        self.exported.extend(exported_by(it));
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        self.exported.extend(exported_as_default(it));
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        self.note(it.id.as_ref(), &it.params);
        if it.is_expression() {
            // Its name is for itself, and whoever has the function calls it too.
            let own = it.id.as_ref().and_then(|id| id.symbol_id.get());
            self.exported.extend(own);
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &it.id {
            match it.init.as_ref().map(Expression::get_inner_expression) {
                Some(Expression::FunctionExpression(function)) => {
                    self.note(Some(id), &function.params);
                }
                Some(Expression::ArrowFunctionExpression(function)) => {
                    self.note(Some(id), &function.params);
                }
                _ => {}
            }
        }
        walk::walk_variable_declarator(self, it);
    }
}
