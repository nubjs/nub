//! Which of the files a program names by path ship with it.
//!
//! The names come from [`super::own_uses`]. Nobody asked for these files, so what is taken
//! is what a program surely needs, and the build lists all of it. A folder with a secret in
//! it stays out whole, because the next file in it can hold one under a name no list knows.
//! The rules can't see a password in a file with an ordinary name, which is what the list
//! is for.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nub_core::compile::{NameRules, is_safe_relative_name_for};
use nub_phantom_core::builtins::is_builtin;
use nub_phantom_core::extract::extract;
use nub_phantom_core::specifier::{SpecKind, classify};

use super::assets::{Flags, normalize};
use super::bundle::is_module_extension;
use super::own_path::Named;

/// Past either limit a folder is a tree the program happens to point at, a build output or
/// a dataset, and not the files it needs.
const MAX_FILES: usize = 1000;
const MAX_BYTES: u64 = 20 << 20;

/// Extensions of files that record what this machine did. A folder ships without them, and
/// without dotfiles.
const LOCAL_DATA: &[&str] = &["db", "sqlite", "sqlite3", "log"];

/// Leftovers of a file manager or of git, which no program reads.
const JUNK: &[&str] = &[
    ".DS_Store",
    ".git",
    ".gitkeep",
    ".keep",
    "Thumbs.db",
    "desktop.ini",
];

/// Why a path that is there doesn't ship.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    /// These files look like they hold a secret: the named one, or some of the named
    /// folder's. All of them, since the flag that ships the folder ships them all.
    Secret(Vec<PathBuf>),
    /// Its name says it is this machine's own data: a database, a log, a dotfile.
    LocalData,
    Outside,
    TooBig,
    Written,
    /// A file beside the entry or in the project's root folder that is read only when it
    /// is there: more often a user's settings than a part of the program.
    Optional,
}

/// The files that one path stands for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Shipment {
    pub named: Named,
    pub files: Vec<PathBuf>,
    /// What else the folder holds.
    pub left_out: Vec<PathBuf>,
}

/// The files that a build takes unasked, for a reader to find a secret that it can't
/// recognize.
#[derive(Default)]
pub struct List {
    files: BTreeSet<PathBuf>,
    bytes: u64,
    lines: Vec<String>,
}

impl List {
    /// Add a line for the files that no line before it has. `name` is one file, or a folder and
    /// what names in it look like.
    pub fn add<'f>(
        &mut self,
        name: &str,
        is_folder: bool,
        files: impl IntoIterator<Item = &'f PathBuf>,
    ) {
        let new = files.into_iter();
        let new: Vec<_> = new
            .filter(|file| self.files.insert((*file).clone()))
            .collect();
        if new.is_empty() {
            return;
        }
        let bytes = new.iter().filter_map(|file| std::fs::metadata(file).ok());
        let bytes: u64 = bytes.map(|file| file.len()).sum();
        self.bytes += bytes;
        let count = match is_folder {
            true => format!(" {},", files_of(new.len())),
            false => String::new(),
        };
        let size = super::file_size(bytes);
        self.lines.push(format!("{name} {count} {size}"));
    }

    pub fn count(&self) -> String {
        files_of(self.files.len())
    }

    pub fn size(&self) -> String {
        super::file_size(self.bytes)
    }

    pub fn lines(mut self) -> Vec<String> {
        const LINES: usize = 20;
        let more = self.lines.len().saturating_sub(LINES);
        self.lines.truncate(LINES);
        if more > 0 {
            self.lines.push(format!("and {more} more"));
        }
        self.lines
    }
}

fn files_of(count: usize) -> String {
    match count {
        1 => "1 file".to_string(),
        count => format!("{count} files"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Ship(Shipment),
    Hold(Held),
    /// It isn't there, a flag decides about it, or it only leads to other paths.
    Ignore,
}

/// What a program may take from where it is built.
pub struct Rules<'a> {
    pub entry: &'a Path,
    pub project: &'a Path,
    pub flags: &'a Flags,
    /// Every path the program writes to.
    pub written: &'a BTreeSet<Named>,
    /// What the target allows in a name.
    pub names: Option<NameRules>,
}

impl Rules<'_> {
    pub fn judge(&self, module: &Path, named: &Named) -> Verdict {
        let path = &named.path;
        // The folder the module or the program is in, and everything above it.
        if module.starts_with(path) || self.entry.starts_with(path) {
            return Verdict::Ignore;
        }
        // Where it really is: a link can name a file of another project.
        let (Ok(real), Ok(project)) = (path.canonicalize(), self.project.canonicalize()) else {
            return Verdict::Ignore;
        };
        if self.flags.excludes.cover(path) || self.flags.include(path) {
            return Verdict::Ignore;
        }
        if is_secret(module, path) {
            return Verdict::Hold(Held::Secret(vec![path.clone()]));
        }
        if !real.starts_with(&project) {
            return Verdict::Hold(Held::Outside);
        }
        if self
            .written
            .iter()
            .any(|it| it.path == *path && it.pattern.is_none())
        {
            return Verdict::Hold(Held::Written);
        }
        let mut shipment = Shipment {
            named: named.clone(),
            files: Vec::new(),
            left_out: Vec::new(),
        };
        if real.is_file() {
            let names = [path, &real].map(|path| path.file_name().unwrap_or_default());
            if names
                .iter()
                .any(|name| is_local_data(&name.to_string_lossy()))
            {
                return Verdict::Hold(Held::LocalData);
            }
            shipment.files.push(path.clone());
            return Verdict::Ship(shipment);
        }
        let mut walk = Walk {
            rules: self,
            project: &project,
            bytes: 0,
            shipment,
            secrets: Vec::new(),
        };
        match walk.folder(path, "") {
            _ if !walk.secrets.is_empty() => Verdict::Hold(Held::Secret(walk.secrets)),
            Err(held) => Verdict::Hold(held),
            Ok(()) if !walk.shipment.files.is_empty() => Verdict::Ship(walk.shipment),
            Ok(()) => match walk.shipment.left_out.as_slice() {
                [] => Verdict::Ignore,
                left if left.iter().all(|path| path.is_symlink()) => Verdict::Hold(Held::Outside),
                left if left.iter().all(|path| self.writes(path)) => Verdict::Hold(Held::Written),
                _ => Verdict::Hold(Held::LocalData),
            },
        }
    }

    /// Whether the program writes to `path`, or to files it is one of.
    fn writes(&self, path: &Path) -> bool {
        self.written.iter().any(|written| match &written.pattern {
            None => path == written.path,
            Some(pattern) => path
                .strip_prefix(&written.path)
                .is_ok_and(|name| pattern.matches(&super::bundle::slash_path(name))),
        })
    }
}

struct Walk<'a> {
    rules: &'a Rules<'a>,
    project: &'a Path,
    bytes: u64,
    shipment: Shipment,
    secrets: Vec<PathBuf>,
}

impl Walk<'_> {
    /// `below` is how `folder` is reached from the named one, `/`-separated.
    fn folder(&mut self, folder: &Path, below: &str) -> Result<(), Held> {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return Ok(());
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                self.shipment.left_out.push(path);
                continue;
            };
            let flags = self.rules.flags;
            if JUNK.contains(&name)
                || name.starts_with("._")
                || flags.excludes.cover(&path)
                || flags.include(&path)
            {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let within = format!("{below}{name}");
            let pattern = self.shipment.named.pattern.as_ref();
            if !meta.is_dir() && pattern.is_some_and(|pattern| !pattern.matches(&within)) {
                continue;
            }
            let whole = pattern.is_none();
            let is_secret = has_secret_name(&path);
            if is_secret && (whole || !meta.is_dir()) {
                self.secrets.push(path);
                continue;
            }
            if name == "node_modules"
                || is_local_data(name)
                || self.rules.writes(&path)
                || self
                    .rules
                    .names
                    .is_some_and(|rules| !is_safe_relative_name_for(rules, name))
            {
                if whole || !meta.is_dir() {
                    self.shipment.left_out.push(path);
                }
                continue;
            }
            if meta.is_dir() {
                let before = self.shipment.files.len();
                self.folder(&path, &format!("{within}/"))?;
                if is_secret {
                    self.secrets.extend(self.shipment.files.drain(before..));
                }
                continue;
            }
            // A link ships what it leads to, if that is a file of this project. One to a
            // folder can lead back into this walk.
            let Some(real) = path
                .canonicalize()
                .ok()
                .filter(|real| real.is_file() && real.starts_with(self.project))
            else {
                self.shipment.left_out.push(path);
                continue;
            };
            if has_secret_name(&real) {
                self.secrets.push(path);
                continue;
            }
            // Asked first, so that what is read below is bounded.
            self.bytes += std::fs::metadata(&real).map_or(0, |meta| meta.len());
            if self.shipment.files.len() == MAX_FILES || self.bytes > MAX_BYTES {
                return Err(Held::TooBig);
            }
            if holds_private_key(&real) {
                self.secrets.push(path);
                continue;
            }
            self.shipment.files.push(path);
        }
        Ok(())
    }
}

/// Whether `path`, which `module` names, can hold a secret: by its name, by that of a
/// folder on the way there, or by a private key in it.
pub fn is_secret(module: &Path, path: &Path) -> bool {
    let near = module.parent().and_then(|dir| dir.canonicalize().ok());
    let (Ok(real), Some(near)) = (path.canonicalize(), near) else {
        return has_secret_name(path);
    };
    // Of the way there, only what the program names itself.
    let mut named = real.ancestors().take_while(|part| !near.starts_with(part));
    has_secret_name(path) || named.any(has_secret_name) || holds_private_key(&real)
}

/// Whether a file that one of the program's own modules names with
/// `new URL("./x", import.meta.url)` ships to where it is, and not as a copy beside the chunks.
///
/// One that can hold a secret only ships when a flag says so. A script that asks for what is
/// around it finds nothing around a copy.
pub fn keeps_its_place(module: &Path, file: &Path) -> bool {
    is_secret(module, file)
        || is_module_extension(file) && normalize(file) != *module && looks_around(file)
}

fn looks_around(script: &Path) -> bool {
    let source = std::fs::read_to_string(script).unwrap_or_default();
    let own = ["import.meta", "__dirname", "__filename"];
    own.iter().any(|it| source.contains(it)) || !imports(script, &source).is_empty()
}

/// By its name, except for a `.pem`: that is as often the list of the CAs a client trusts,
/// so what is in it decides.
fn has_secret_name(path: &Path) -> bool {
    let name = path.file_name().map(|name| name.to_string_lossy());
    name.is_none_or(|name| match name.to_ascii_lowercase().ends_with(".pem") {
        true => !holds_public_pem(path),
        false => is_secret_name(&name),
    })
}

/// Whether a data file or folder with this name usually holds a key, a password or a
/// token. The first rule is the one `nub pack` publishes by. The others would leave
/// ordinary files out of a package, and here they cost one flag.
fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) {
        return false;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, extension),
        _ => (name.as_str(), ""),
    };
    let has_word = |wanted: &[&str]| {
        stem.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| wanted.contains(&word))
    };
    aube::commands::pack::is_env_or_key(&name)
        || match extension {
            "pfx" | "p8" | "ppk" | "kdbx" | "keystore" | "jks" | "env" | "tfvars" | "tfstate" => {
                true
            }
            "production" | "staging" | "development" | "local" => stem == "env",
            "" => {
                has_word(&["token", "password", "htpasswd"])
                    || matches!(stem, ".npmrc" | ".netrc" | ".pgpass" | ".pypirc")
            }
            "txt" => stem == "token",
            _ => false,
        }
        || matches!(
            extension,
            "" | "json" | "json5" | "yaml" | "yml" | "toml" | "ini" | "conf" | "txt" | "csv"
        ) && has_word(&[
            "secret",
            "secrets",
            "credential",
            "credentials",
            "kubeconfig",
        ])
}

fn is_local_data(name: &str) -> bool {
    let extension = Path::new(name).extension().and_then(|e| e.to_str());
    name.starts_with('.')
        || extension.is_some_and(|e| LOCAL_DATA.iter().any(|known| e.eq_ignore_ascii_case(known)))
}

fn read_small(file: &Path) -> Option<Vec<u8>> {
    let is_small = std::fs::metadata(file).is_ok_and(|meta| meta.len() <= MAX_BYTES);
    is_small.then(|| std::fs::read(file).ok()).flatten()
}

/// Whether `file` is PEM text with nothing but certificates and public keys in it.
fn holds_public_pem(file: &Path) -> bool {
    let Some(bytes) = read_small(file) else {
        return false;
    };
    // The names of old CAs aren't always UTF-8.
    let text = String::from_utf8_lossy(&bytes);
    let is_public = |block: &str| {
        block.split_once("-----").is_some_and(|(label, rest)| {
            ["CERTIFICATE", "PUBLIC KEY"]
                .iter()
                .any(|kind| label.ends_with(kind))
                && rest.contains(&format!("-----END {label}-----"))
        })
    };
    let blocks: Vec<_> = text.split("-----BEGIN ").skip(1).collect();
    !blocks.is_empty() && blocks.into_iter().all(is_public) && !text.contains("PRIVATE KEY")
}

/// Whether `file` is text with a private key in it, whatever it is called: a PEM or
/// OpenSSH file, a PGP key, a cloud account's JSON. Code that only builds or reads such
/// a file has the header, and no line of a key before the footer.
fn holds_private_key(file: &Path) -> bool {
    let Some(text) = read_small(file).and_then(|bytes| String::from_utf8(bytes).ok()) else {
        return false;
    };
    // JSON writes the line break as `\n`, which leaves an `n` at the start of a line.
    let is_key_line = |line: &str| {
        line.len() >= 40
            && line
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    };
    text.match_indices("PRIVATE KEY").any(|(at, header)| {
        let rest = &text[at + header.len()..];
        let rest = rest.strip_prefix(" BLOCK").unwrap_or(rest);
        rest.strip_prefix("-----")
            .and_then(|rest| rest.split_once("-----"))
            .is_some_and(|(body, _)| {
                body.split(['\r', '\n', ' ', '\\', '"', '\'', '`'])
                    .any(is_key_line)
            })
    })
}

/// A module that a script asks for, other than one of Node's.
pub struct Import {
    pub name: String,
    /// The file, when it is one of the project's.
    pub file: Option<PathBuf>,
    /// Only asked for under a condition or in a `try`.
    pub guarded: bool,
    /// Node finds it here.
    pub is_there: bool,
}

pub fn is_compiled(file: &Path) -> bool {
    let extension = file.extension().and_then(|it| it.to_str());
    matches!(extension, Some("ts" | "mts" | "cts" | "tsx" | "jsx"))
}

/// The package `name` as a file in `folder` finds it.
pub fn installed(folder: &Path, name: &str) -> Option<PathBuf> {
    let above = folder.ancestors();
    let mut packages = above.map(|dir| dir.join("node_modules").join(name));
    packages.find(|package| package.is_dir())
}

/// The file that `require(name)` finds from `folder`.
pub fn beside(folder: &Path, name: &str) -> Option<PathBuf> {
    let path = normalize(&folder.join(name));
    let with = |ending: &&str| PathBuf::from(format!("{}{ending}", path.display()));
    let mut files = ["", ".js", ".json", ".node", "/index.js"].iter().map(with);
    files.find(|path| path.is_file())
}

/// What the script `file` imports by a name that is in it.
pub fn imports(file: &Path, source: &str) -> Vec<Import> {
    let Some(dir) = file.parent() else {
        return Vec::new();
    };
    let all = extract(&file.to_string_lossy(), source).into_iter();
    all.filter_map(|it| {
        let (file, is_there) = match classify(&it.spec) {
            SpecKind::Relative => {
                let file = beside(dir, &it.spec);
                (file.clone(), file.is_some())
            }
            SpecKind::Bare(_) if is_builtin(&it.spec) => return None,
            SpecKind::Bare(package) => (None, installed(dir, &package).is_some()),
            SpecKind::ImportsHash => (None, true),
            SpecKind::NonPackage => return None,
        };
        Some(Import {
            name: it.spec,
            file,
            guarded: it.soft,
            is_there,
        })
    })
    .collect()
}

/// What `file` imports and doesn't find among the `shipped` files, when it ships as written.
/// A module it asks for under a condition only counts when it is here.
pub fn missing(file: &Path, shipped: &BTreeSet<PathBuf>) -> Vec<Import> {
    if !is_module_extension(file) {
        return Vec::new();
    }
    let source = std::fs::read_to_string(file).unwrap_or_default();
    let mut missing = imports(file, &source);
    missing.retain(|it| match &it.file {
        Some(file) => !shipped.contains(file),
        None => !it.guarded || it.is_there,
    });
    missing
}
