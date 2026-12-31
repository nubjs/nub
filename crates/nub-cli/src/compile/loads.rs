//! How each module of the program is loaded.
//!
//! What a file is can depend on it: `import` always goes by the `"type"` of the file's
//! package, and `require` only for the extensions Node knows. A specifier's text doesn't say
//! which file it leads to, so [`super::main_file::MainFile`] writes it down, which every
//! answer passes through.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

use rolldown_utils::url::clean_url;

#[derive(Debug, Default)]
pub struct Loads {
    /// The Node the program is built for.
    pub target_node: Option<(u64, u64, u64)>,
    /// The modules a `require` loads. An `import` in TypeScript that is compiled to CommonJS
    /// is one.
    pub required: BTreeSet<String>,
    /// The modules an `import` statement loads.
    pub imported: BTreeSet<String>,
}

impl Loads {
    /// Whether a `require` loads the file, and takes it for CommonJS in a package that says
    /// `"type": "module"` too. Node 26 was the first to ask the package about a file without
    /// an extension. Nub runs `.ts` by the type, as Node does `.js`.
    fn untyped(&self, id: &str) -> bool {
        let by_type = match Path::new(clean_url(id)).extension() {
            Some(extension) => extension == "js" || extension == "ts",
            None => self.target_node.is_none_or(|node| node >= (26, 0, 0)),
        };
        !by_type && self.required.contains(id)
    }
}

/// See [`Loads::untyped`].
pub fn untyped(loads: &Mutex<Loads>, id: &str) -> bool {
    loads.lock().is_ok_and(|loads| loads.untyped(id))
}
