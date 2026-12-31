//! The syntax of a module and its names, read once for all the passes that ask.
//!
//! A dozen passes look at each module before the bundler does, a few more at each chunk
//! after it, and most of them leave it as it is. A file of some megabytes, such as
//! TypeScript's, takes longer to parse a dozen times than the bundler takes for it. So a
//! thread keeps what it parsed last, which is what the next pass asks for unless the one
//! before changed the source.

use std::cell::{OnceCell, RefCell};
use std::path::Path;
use std::rc::Rc;

use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_parser::{Parser, ParserReturn};
use oxc_semantic::Scoping;
use oxc_span::SourceType;
use self_cell::self_cell;

use super::scope;

thread_local! {
    static LAST: RefCell<Option<Rc<Parsed>>> = const { RefCell::new(None) };
}

struct Source {
    text: String,
    allocator: Allocator,
}

self_cell! {
    struct Tree {
        owner: Source,
        #[covariant]
        dependent: ParserReturn,
    }
}

pub(super) struct Parsed {
    source_type: SourceType,
    tree: Tree,
    names: OnceCell<Scoping>,
}

impl Parsed {
    /// `source`, which is what the file at `path` has. `None` when it can't be parsed at
    /// all, and then the bundler says why.
    pub(super) fn read(path: impl AsRef<Path>, source: &str) -> Option<Rc<Self>> {
        let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::mjs());
        let parsed = Self::of(source, source_type);
        (!parsed.syntax().panicked).then_some(parsed)
    }

    /// `source` read as `source_type`, however much is wrong with it.
    pub(super) fn of(source: &str, source_type: SourceType) -> Rc<Self> {
        let last = LAST.take().filter(|last| {
            last.source_type == source_type && last.tree.borrow_owner().text == source
        });
        let parsed = last.unwrap_or_else(|| Rc::new(Self::new(source, source_type)));
        LAST.set(Some(Rc::clone(&parsed)));
        parsed
    }

    /// Let go of the memory of what was parsed last.
    pub(super) fn forget() {
        LAST.take();
    }

    fn new(source: &str, source_type: SourceType) -> Self {
        let source = Source {
            text: source.to_string(),
            allocator: Allocator::default(),
        };
        let tree = Tree::new(source, |source| {
            Parser::new(&source.allocator, &source.text, source_type).parse()
        });
        Self {
            source_type,
            tree,
            names: OnceCell::new(),
        }
    }

    /// All that the parser found.
    pub(super) fn syntax(&self) -> &ParserReturn<'_> {
        self.tree.borrow_dependent()
    }

    pub(super) fn program(&self) -> &Program<'_> {
        &self.syntax().program
    }

    /// Whether the parser found nothing wrong.
    pub(super) fn is_clean(&self) -> bool {
        self.syntax().diagnostics.is_empty()
    }

    /// The names of the module: see [`scope::names`].
    pub(super) fn names(&self) -> &Scoping {
        self.names
            .get_or_init(|| scope::names(self.program()).into_scoping())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_pass_gets_what_the_last_one_read() {
        let read = |path, source| Parsed::read(path, source).unwrap();
        let first = read("/app/a.js", "a();");
        assert!(Rc::ptr_eq(&first, &read("/app/a.js", "a();")));
        assert!(!Rc::ptr_eq(&first, &read("/app/a.js", "b();")));
        let javascript = read("/app/a.js", "a();");
        assert!(!Rc::ptr_eq(&javascript, &read("/app/a.ts", "a();")));
    }
}
