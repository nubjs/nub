//! What a path that starts from where a module is leads to, as far as its source tells.
//!
//! ```text
//! const here = path.dirname(fileURLToPath(import.meta.url));
//! readFile(path.join(here, "..", "data", `${name}.json`));
//! ```
//!
//! That is a folder, `data`, and a name only known when it runs. A bundle has no such
//! folder, so each file found this way has to be shipped or spoken of. Which of
//! the two is up to who asks: [`super::own_files`] for a package, and [`super::own_folder`]
//! for the program's own modules.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, Expression,
    IdentifierReference, Program, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Scoping, SymbolId};

use super::assets::normalize;
use super::program_path::own_member;

/// As much of a string as the source tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    /// Where the module is, when the string starts from there.
    from: Option<PathBuf>,
    text: String,
    /// Whether `text` is the rest of it.
    whole: bool,
}

impl Known {
    fn text(text: &str) -> Self {
        Self {
            from: None,
            text: text.to_string(),
            whole: true,
        }
    }

    pub fn place(from: &Path) -> Self {
        Self {
            from: Some(from.to_path_buf()),
            ..Self::text("")
        }
    }

    pub fn then(mut self, next: Option<Self>) -> Self {
        match next {
            Some(next) if self.whole && self.from.is_none() && self.text.is_empty() => next,
            Some(next) if self.whole && next.from.is_none() => {
                self.text.push_str(&next.text);
                self.whole = next.whole;
                self
            }
            _ => {
                self.whole = false;
                self
            }
        }
    }

    pub fn then_text(self, text: &str) -> Self {
        self.then(Some(Self::text(text)))
    }

    /// Whether it starts from where the module is.
    pub fn is_placed(&self) -> bool {
        self.from.is_some()
    }

    /// `./x` or `../x`.
    pub fn is_relative(&self) -> bool {
        self.from.is_none() && (self.text.starts_with("./") || self.text.starts_with("../"))
    }

    /// The folder it leads into, and the start of a name in there.
    pub fn split(&self) -> Option<(PathBuf, String)> {
        let from = self.from.as_deref()?;
        let Some((folder, name)) = self.text.rsplit_once('/') else {
            let name = from.file_name()?.to_str()?;
            return Some((from.parent()?.to_path_buf(), format!("{name}{}", self.text)));
        };
        let folder = format!("{}{folder}", from.to_str()?);
        Some((normalize(Path::new(&folder)), name.to_string()))
    }

    /// The whole path.
    pub fn path(&self) -> Option<PathBuf> {
        let (folder, name) = self.split()?;
        self.whole.then(|| normalize(&folder.join(name)))
    }

    /// The folder it looks in, when what comes after is a value: `${dir}/x-${name}`, and
    /// not `${dir}: ${message}`, whose text only makes another name of the last one.
    pub fn searched(&self) -> Option<PathBuf> {
        let from = self.from.as_deref().filter(|_| !self.whole)?;
        if self.text.is_empty() {
            return from.is_dir().then(|| from.to_path_buf());
        }
        let (folder, _) = self.text.contains('/').then(|| self.split())??;
        folder.is_dir().then_some(folder)
    }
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

/// What a variable is first given, for those that hold a name or the start of one.
pub struct Names<'m, 's> {
    module: &'m Path,
    scoping: &'s Scoping,
    /// Node loads the module as CommonJS, so it is given `__dirname`.
    commonjs: bool,
    held: BTreeMap<SymbolId, Known>,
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
            held: BTreeMap::new(),
        };
        names.visit_program(program);
        names
    }

    /// Read again for a variable that is used above where it is given its value.
    pub fn settle(&mut self, program: &Program<'_>) {
        loop {
            let held = self.held.len();
            self.visit_program(program);
            if self.held.len() == held {
                break;
            }
        }
    }

    /// What `expr` is, when the source tells any of it.
    pub fn of(&self, expr: &Expression<'_>) -> Option<Known> {
        self.within(expr, DEPTH)
    }

    fn within(&self, expr: &Expression<'_>, depth: u32) -> Option<Known> {
        let depth = depth.checked_sub(1)?;
        let of = |expr: &Expression<'_>| self.within(expr, depth);
        let argument =
            |arguments: &[Argument<'_>], at: usize| arguments.get(at)?.as_expression().and_then(of);
        if let Some((name, _)) = own_member(expr) {
            return self.own(name);
        }
        match expr.get_inner_expression() {
            Expression::StringLiteral(text) => Some(Known::text(&text.value)),
            Expression::TemplateLiteral(template) => {
                let mut known = Known::text("");
                for (at, quasi) in template.quasis.iter().enumerate() {
                    known = known.then_text(quasi.value.cooked.as_ref()?);
                    if let Some(value) = template.expressions.get(at) {
                        known = known.then(of(value));
                    }
                }
                Some(known)
            }
            Expression::BinaryExpression(sum) if sum.operator.as_str() == "+" => {
                Some(of(&sum.left)?.then(of(&sum.right)))
            }
            Expression::ConditionalExpression(either) => {
                of(&either.consequent).or_else(|| of(&either.alternate))
            }
            Expression::LogicalExpression(both) if both.operator.is_and() => of(&both.right),
            Expression::LogicalExpression(either) => of(&either.left).or_else(|| of(&either.right)),
            Expression::Identifier(id) => match self.symbol(id) {
                Some(symbol) => self.held.get(&symbol).cloned(),
                None if self.commonjs && id.name == "__dirname" => self.own("dirname"),
                None if self.commonjs && id.name == "__filename" => self.own("filename"),
                None => None,
            },
            Expression::StaticMemberExpression(member) => match member.property.name.as_str() {
                "href" | "pathname" => of(&member.object).filter(Known::is_placed),
                name => match member.object.get_inner_expression() {
                    Expression::StaticMemberExpression(meta)
                        if meta.property.name == NITRO_META =>
                    {
                        self.own(name)
                    }
                    _ => None,
                },
            },
            Expression::NewExpression(new) if called(&new.callee) == Some("URL") => {
                let Some(base) = argument(&new.arguments, 1) else {
                    // `new URL(import.meta.url)`
                    let copied = new.arguments.len() == 1;
                    return argument(&new.arguments, 0).filter(|url| copied && url.is_placed());
                };
                let folder = if base.text.ends_with('/') {
                    base.path()?
                } else {
                    base.path()?.parent()?.to_path_buf()
                };
                let name = argument(&new.arguments, 0).filter(|name| !name.is_placed());
                // `new URL(id, import.meta.url)` is as often an address made absolute.
                if name.is_none() && base == Known::place(self.module) {
                    return None;
                }
                Some(Known::place(&folder).then_text("/").then(name))
            }
            Expression::CallExpression(call) => {
                let first = || argument(&call.arguments, 0).filter(Known::is_placed);
                match called(&call.callee)? {
                    "join" | "resolve" => {
                        call.arguments
                            .iter()
                            .skip(1)
                            .try_fold(first()?, |path, next| {
                                let next = next.as_expression().and_then(of);
                                // `resolve` starts over at an absolute path.
                                let absolute =
                                    next.as_ref().is_some_and(|next| next.text.starts_with('/'));
                                (!absolute).then(|| path.then_text("/").then(next))
                            })
                    }
                    "dirname" => Some(Known::place(first()?.path()?.parent()?)),
                    "toString" => match call.callee.get_inner_expression() {
                        Expression::StaticMemberExpression(member) => of(&member.object),
                        _ => None,
                    },
                    name if SAME_PATH.contains(&name) => first(),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// `import.meta.<name>`.
    fn own(&self, name: &str) -> Option<Known> {
        match name {
            "url" | "filename" => Some(Known::place(self.module)),
            "dirname" => Some(Known::place(self.module.parent()?)),
            _ => None,
        }
    }

    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }

    fn hold(&mut self, symbol: Option<SymbolId>, value: &Expression<'_>) {
        if let Some(symbol) = symbol
            && let Some(known) = self.of(value)
        {
            self.held.entry(symbol).or_insert(known);
        }
    }
}

/// How deep an expression is followed.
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
        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&it.id, &it.init) {
            self.hold(id.symbol_id.get(), init);
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &it.left {
            self.hold(self.symbol(id), &it.right);
        }
        walk::walk_assignment_expression(self, it);
    }
}
