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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingIdentifier, BindingPattern,
    Expression, IdentifierReference, ImportSpecifier, NewExpression, Program, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Scoping, SymbolId};
use rustc_hash::FxHashMap;

use super::assets::normalize;
use super::bundle::{has_url_scheme, percent_decode};
use super::program_path::own_member;

/// As much of a string as the source tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    /// Where the module is, when the string starts from there.
    from: Option<PathBuf>,
    /// The text after it. Between two of these is something only known when it runs.
    text: Vec<String>,
}

impl Known {
    fn text(text: &str) -> Self {
        Self {
            from: None,
            text: vec![text.to_string()],
        }
    }

    fn unknown() -> Self {
        Self {
            from: None,
            text: vec![String::new(); 2],
        }
    }

    pub fn place(from: &Path) -> Self {
        Self {
            from: Some(from.to_path_buf()),
            ..Self::text("")
        }
    }

    pub fn then(&self, next: &Self) -> Self {
        if self.from.is_none() && self.is_whole() && self.start().is_empty() {
            return next.clone();
        }
        let mut both = self.clone();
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

    /// The folder it is in.
    fn parent(&self) -> Option<Self> {
        Some(Self::place(self.path()?.parent()?))
    }

    /// The folder that a URL's relative references start from.
    fn url_folder(&self) -> Option<Self> {
        if self.is_whole() && self.start().ends_with('/') {
            Some(Self::place(&self.path()?))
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
        };
        let last = self.start().rsplit('/').next();
        if self.is_whole() && matches!(last, Some("." | "..")) {
            beside.text[0].push('/');
        }
        Some(beside)
    }
}

/// How many values something can have before the rest are left unknown.
const VALUES: usize = 8;

/// Each of `values` once, and none when nothing is known of any.
fn distinct(values: impl IntoIterator<Item = Known>) -> Vec<Known> {
    let mut each = Vec::new();
    for value in values {
        if each.contains(&value) {
            continue;
        }
        if each.len() == VALUES {
            each[VALUES - 1] = Known::unknown();
            break;
        }
        each.push(value);
    }
    if each == [Known::unknown()] {
        return Vec::new();
    }
    each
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

/// Where Nitro, which builds Nuxt's server, keeps the `import.meta` of its entry.
pub const NITRO_META: &str = "_importMeta_";

/// What the variables of a module are given, for those that hold a name or a part of one.
pub struct Names<'m, 's> {
    module: &'m Path,
    scoping: &'s Scoping,
    /// Node loads the module as CommonJS, so it is given `__dirname`.
    commonjs: bool,
    /// The name a function has where it comes from, when it has another here.
    renamed: BTreeMap<SymbolId, String>,
    held: FxHashMap<SymbolId, Vec<Known>>,
    /// What the reading that is under way has found so far.
    seen: FxHashMap<SymbolId, Vec<Known>>,
    /// The variable being given a value.
    giving: Option<SymbolId>,
}

impl<'m, 's> Names<'m, 's> {
    pub fn read(
        program: &Program<'_>,
        module: &'m Path,
        scoping: &'s Scoping,
        commonjs: bool,
    ) -> Self {
        let mut names = Self {
            module,
            scoping,
            commonjs,
            renamed: BTreeMap::new(),
            held: FxHashMap::default(),
            seen: FxHashMap::default(),
            giving: None,
        };
        // A variable can be read above where it is given its value.
        for _ in 0..DEPTH {
            names.visit_program(program);
            let seen = std::mem::take(&mut names.seen);
            let nothing = seen.values().all(Vec::is_empty);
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
            Expression::ConditionalExpression(it) => either(of(&it.consequent), of(&it.alternate)),
            Expression::LogicalExpression(both) if both.operator.is_and() => of(&both.right),
            Expression::LogicalExpression(it) => either(of(&it.left), of(&it.right)),
            Expression::Identifier(id) => match self.symbol(id) {
                Some(symbol) if self.giving == Some(symbol) => Vec::new(),
                Some(symbol) => {
                    let held = self.held.get(&symbol).or_else(|| self.seen.get(&symbol));
                    held.cloned().unwrap_or_default()
                }
                None if self.commonjs && id.name == "__dirname" => self.own("dirname"),
                None if self.commonjs && id.name == "__filename" => self.own("filename"),
                None => Vec::new(),
            },
            Expression::StaticMemberExpression(member) => match member.property.name.as_str() {
                "href" | "pathname" => placed(of(&member.object), same),
                name => match member.object.get_inner_expression() {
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
                if bases.is_empty() || self.makes_absolute(new) {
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
                _ => Vec::new(),
            },
            _ => Vec::new(),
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

    /// `import.meta.<name>`.
    fn own(&self, name: &str) -> Vec<Known> {
        let place = match name {
            "url" | "filename" => Some(self.module),
            "dirname" => self.module.parent(),
            _ => None,
        };
        place.map(Known::place).into_iter().collect()
    }

    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }

    fn rename(&mut self, id: &BindingIdentifier<'_>, name: &str) {
        if let Some(symbol) = id.symbol_id.get()
            && id.name != name
        {
            self.renamed.insert(symbol, name.to_string());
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

/// How deep an expression is followed, and a variable that another is made of.
const DEPTH: u32 = 32;

/// The last name of what is called: `join` for `join`, `path.join` and `(0, path.join)`.
pub fn called<'e>(callee: &'e Expression<'_>) -> Option<&'e str> {
    match callee.get_inner_expression() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        Expression::StaticMemberExpression(member) => Some(member.property.name.as_str()),
        Expression::SequenceExpression(sequence) => called(sequence.expressions.last()?),
        _ => None,
    }
}

impl<'a> Visit<'a> for Names<'_, '_> {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        match (&it.id, &it.init) {
            (BindingPattern::BindingIdentifier(id), Some(init)) => {
                if let Expression::StaticMemberExpression(member) = init {
                    self.rename(id, &member.property.name);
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
        walk::walk_variable_declarator(self, it);
    }

    fn visit_import_specifier(&mut self, it: &ImportSpecifier<'a>) {
        self.rename(&it.local, &it.imported.name());
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            let added = it.operator.as_str() == "+=";
            self.hold(self.symbol(id), &it.right, added);
        }
        walk::walk_assignment_expression(self, it);
    }
}
