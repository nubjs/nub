//! Files a program finds from its own folder.
//!
//! ```text
//! const here = dirname(fileURLToPath(import.meta.url));
//! readFile(join(here, "..", "views", `${name}.html`));
//! app.use(serve(join(here, "public")));
//! readFile(resolve(here, assets[id].path));
//! ```
//!
//! A file or folder that the source names is taken along, and the build lists it. The first
//! of these leads to `views/*.html`, and the second to all of `public`. What is found and
//! not taken is told with the flag that ships it: see [`Held`]. The last one can be any
//! file in the program's own folder, so the build says that, and none of them ships.
//!
//! Only the program's own modules are read, and the scripts it runs from their files, whose
//! imports ship as well. A package that does this and ships a file to find is unbundled
//! instead: see [`super::unbundlable`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nub_core::compile::NameRules;
use rayon::prelude::*;

use super::absent::package_of;
use super::as_written;
use super::assets::Flags;
use super::bundle::{is_module_extension, line_col, slash_path, snippet};
use super::known_imports::is_a_test;
use super::own_links::Links;
use super::own_path::Named;
use super::own_shipment::{Held, Rules, Shipment, Verdict, imports, missing};
use super::own_uses::{How, Use, uses};

/// The program whose modules are read.
pub struct Program<'a> {
    pub entry: &'a Path,
    /// Every module in the bundle.
    pub modules: &'a BTreeSet<&'a str>,
    /// Nub's own code.
    pub runtime_dir: Option<&'a Path>,
    pub tsconfig: Option<&'a Path>,
    pub flags: &'a Flags,
    /// What the target allows in a name.
    pub names: Option<NameRules>,
    /// The packages that ship as files.
    pub shipped: BTreeSet<String>,
    /// For each module, what a `require` of a path in it gets from the bundle.
    pub required: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

/// What a program finds from its own folder.
#[derive(Debug, Default)]
pub struct Found {
    ship: BTreeSet<Shipment>,
    held: BTreeMap<PathBuf, Held>,
    /// A place that joins the program's folder and a value.
    search: Option<Search>,
    /// Those of the shipped files that the program runs.
    scripts: BTreeSet<PathBuf>,
    /// Those that a `require` in the bundle loads.
    loaded: BTreeSet<PathBuf>,
    /// The modules of the bundle that such a file loads again, and the file.
    twice: BTreeMap<PathBuf, PathBuf>,
    /// The shipped files that are in the bundle too.
    bundled: BTreeSet<PathBuf>,
    /// The packages that ship as files.
    packages: BTreeSet<String>,
    commands: Option<Commands>,
}

/// The commands that `@oclif/core` loads from their files.
#[derive(Debug)]
struct Commands {
    /// Where it reads where they are.
    manifest: PathBuf,
    /// The folders that hold them and what they import, each with those files.
    folders: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// The packages they import, and the plugins, that aren't there as files.
    packages: BTreeSet<String>,
}

#[derive(Debug)]
struct Search {
    module: PathBuf,
    line: usize,
    code: String,
}

pub fn find(program: &Program<'_>) -> Found {
    let is_own = |module: &&&str| {
        let path = Path::new(**module);
        path.is_absolute()
            && super::absent::owning_package(module).is_none()
            && !program.runtime_dir.is_some_and(|dir| path.starts_with(dir))
    };
    let own = program
        .modules
        .par_iter()
        .filter(is_own)
        .filter_map(|module| {
            let source = std::fs::read_to_string(module).ok()?;
            Some((PathBuf::from(module), source))
        });
    let mut own: BTreeMap<PathBuf, String> = own.collect();
    let mut scripts = BTreeSet::new();
    // A script can name files too, and start another.
    loop {
        let mut found = look(program, &own, &scripts);
        if found.scripts.is_subset(&scripts) {
            found.twice = twice(program, &found.loaded);
            return found;
        }
        for script in &found.scripts {
            if !own.contains_key(script) {
                let source = std::fs::read_to_string(script).unwrap_or_default();
                own.insert(script.clone(), source);
            }
        }
        scripts.extend(found.scripts);
    }
}

/// The modules of the bundle that the files in `loaded` load from disk, each with one of those.
fn twice(program: &Program<'_>, loaded: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, PathBuf> {
    let mut seen = loaded.clone();
    let mut queue: Vec<_> = loaded.iter().map(|file| (file, file.clone())).collect();
    let mut twice = BTreeMap::new();
    while let Some((by, file)) = queue.pop() {
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        for import in imports(&file, &source) {
            let next = import.file.filter(|file| is_module_extension(file));
            queue.extend(next.filter(|it| seen.insert(it.clone())).map(|it| (by, it)));
        }
        let name = file.to_str();
        if name.is_some_and(|name| program.modules.contains(name)) {
            twice.insert(file, by.clone());
        }
    }
    twice
}

/// What the modules in `own` find, of which `scripts` run as written.
fn look(
    program: &Program<'_>,
    own: &BTreeMap<PathBuf, String>,
    scripts: &BTreeSet<PathBuf>,
) -> Found {
    let links = Links::read(own, program.tsconfig, program.flags);
    let mut used: Vec<(&Path, Use)> = Vec::new();
    let mut taken = BTreeSet::new();
    let read = own
        .par_iter()
        .filter(|it| links.may_have_paths(it.1) || scripts.contains(it.0));
    let read: Vec<_> = read
        .map(|(module, source)| {
            let as_written = scripts.contains(module);
            (module, uses(module, source, &links, as_written))
        })
        .collect();
    for (module, found) in read {
        used.extend(found.uses.into_iter().map(|it| (module.as_path(), it)));
        taken.extend(found.taken);
    }
    for script in scripts {
        let imported = imports(script, &own[script]).into_iter();
        let named = imported.filter_map(|it| it.file).map(|path| Use {
            named: Named {
                path,
                pattern: None,
            },
            computed: false,
            how: How::Needed,
            at: (0, 0),
            exported: None,
            runs: true,
            required: None,
            by_url: false,
            shared: None,
        });
        used.extend(named.map(|it| (script.as_path(), it)));
    }
    // What another module does with an exported path is known when that is followed.
    used.retain(|(module, it)| {
        let export = it.exported.as_ref();
        export.is_none_or(|name| !taken.contains(&(module.to_path_buf(), name.clone())))
    });
    let written = |by: fn(&Use) -> bool| -> BTreeSet<Named> {
        let written = used
            .iter()
            .filter(|(_, it)| it.how == How::Written && by(it));
        written.map(|(_, it)| it.named.clone()).collect()
    };
    // Writing through a global variable says nothing against a folder that is named without
    // one: the program can put a file more into what it serves.
    let (written, all_written) = (written(|it| it.shared.is_none()), written(|_| true));
    let needed: BTreeSet<&PathBuf> = used
        .iter()
        .filter(|(_, it)| it.how == How::Needed)
        .map(|(_, it)| &it.named.path)
        .collect();
    let folder = program.entry.parent().unwrap_or(program.entry);
    let tops = Tops::of(folder);
    let rules = |written| Rules {
        entry: program.entry,
        project: &tops.project,
        flags: program.flags,
        written,
        names: program.names,
    };
    let (rules, rules_of_shared) = (rules(&written), rules(&all_written));
    let is_in_bundle = |file: &Path| {
        let file = file.to_str();
        file.is_some_and(|file| program.modules.contains(file))
    };
    // Whether a file is there is asked of the disk.
    let is_asked_for = |file: &Path| {
        let mut asked = used.iter().filter(|(_, it)| it.how == How::Asked);
        asked.any(|(_, it)| match file.strip_prefix(&it.named.path) {
            Ok(name) => it
                .named
                .pattern
                .as_ref()
                .is_none_or(|pattern| pattern.matches(&slash_path(name))),
            Err(_) => false,
        })
    };
    let mut found = Found::default();
    for (module, it) in &used {
        if !matches!(it.how, How::Needed | How::Spared) && !it.by_url {
            continue;
        }
        let mut scripts = BTreeSet::new();
        let place = it.shared.as_deref();
        let around = place.filter(|place| place.starts_with(&it.named.path));
        // One that names its own file, for `createRequire` or to start again, is no script by that.
        let runs = it.runs && it.named.path != **module && place != Some(it.named.path.as_path());
        let bundled = it.required.and_then(|_| program.required.get(*module));
        // A folder in there stands for the module that `require` finds in it.
        let is_bundled = |file: &Path| {
            bundled.is_some_and(|files| {
                files.contains(file)
                    || is_in_bundle(file) && file.ancestors().any(|it| files.contains(it))
            })
        };
        if !it.computed && is_bundled(&it.named.path) && !is_asked_for(&it.named.path) {
            continue;
        }
        let mut verdict = match (around, place) {
            (Some(_), _) => Verdict::Ignore,
            (None, Some(_)) => rules_of_shared.judge(module, &it.named),
            (None, None) => rules.judge(module, &it.named),
        };
        // A copy of any other file that a URL names is in the bundle, wherever it is.
        verdict = match verdict {
            Verdict::Hold(why) if it.by_url && !matches!(why, Held::Secret(_)) => {
                Verdict::Ship(Shipment {
                    named: it.named.clone(),
                    files: vec![it.named.path.clone()],
                    left_out: Vec::new(),
                })
            }
            verdict => verdict,
        };
        if let (Some(_), Verdict::Ship(shipment)) = (bundled, &mut verdict) {
            let files = &mut shipment.files;
            files.retain(|file| !is_bundled(file) || is_asked_for(file));
        }
        let runs_from_disk = |file: &Path| {
            let is_picked = it.required.is_none() || !is_a_test(file);
            runs && is_module_extension(file) && is_picked && !is_bundled(file)
        };
        match verdict {
            Verdict::Ship(shipment) if shipment.files.is_empty() => {}
            Verdict::Hold(_)
                if bundled.is_some_and(|files| {
                    files.iter().any(|file| file.starts_with(&it.named.path))
                }) => {}
            Verdict::Ship(_)
                if !it.by_url && !needed.contains(&it.named.path) && tops.have(&it.named.path) =>
            {
                found.held.insert(it.named.path.clone(), Held::Optional);
            }
            Verdict::Ship(shipment) => {
                let files = shipment.files.iter();
                scripts.extend(files.filter(|file| runs_from_disk(file)).cloned());
                found.ship.insert(shipment);
            }
            Verdict::Hold(why) => {
                found.held.insert(it.named.path.clone(), why);
            }
            Verdict::Ignore => {
                let path = &it.named.path;
                if program.flags.include(path) && runs_from_disk(path) {
                    scripts.insert(path.clone());
                }
                if found.search.is_none()
                    && it.computed
                    && is_in(&it.named, around.unwrap_or(*module))
                {
                    let (start, end) = it.at;
                    let source = &own[*module];
                    found.search = Some(Search {
                        module: module.to_path_buf(),
                        line: line_col(source, start).0,
                        code: snippet(source, start, end),
                    });
                }
            }
        }
        if it.required.is_some() {
            found.loaded.extend(scripts.iter().cloned());
        }
        found.scripts.extend(scripts);
    }
    // A `require` can need fewer files of a folder than what lists it.
    let all = found.ship.clone();
    found.ship.retain(|part| {
        !all.iter().any(|whole| {
            whole.named == part.named
                && whole.files.len() > part.files.len()
                && part.files.iter().all(|file| whole.files.contains(file))
        })
    });
    let shipped = found.files();
    let ships = |path: &PathBuf| {
        let mut whole = found.ship.iter().filter(|it| it.named.pattern.is_none());
        shipped.contains(path) || whole.any(|it| it.named.path == *path)
    };
    found.held.retain(|path, _| !ships(path));
    let bundled = shipped.iter().filter(|file| is_in_bundle(file));
    found.bundled = bundled.cloned().collect();
    found.packages.clone_from(&program.shipped);
    let oclif = program.shipped.contains("@oclif/core");
    found.commands = oclif.then(|| commands(program)).flatten();
    found
}

fn commands(program: &Program<'_>) -> Option<Commands> {
    let (manifest, own) = super::assets::own_manifest(program.entry.parent()?)?;
    let package = manifest.parent()?;
    let named = &own["oclif"]["commands"];
    let named = named.as_str().or_else(|| named["target"].as_str())?;
    let commands = super::assets::normalize(&package.join(named));
    let mut files = BTreeSet::new();
    let mut packages = BTreeSet::new();
    let mut queue = vec![commands.clone()];
    while let Some(path) = queue.pop() {
        if let Ok(entries) = std::fs::read_dir(&path) {
            queue.extend(entries.flatten().map(|entry| entry.path()));
        } else if is_loaded(&path) && files.insert(path.clone()) {
            let source = std::fs::read_to_string(&path).unwrap_or_default();
            for import in imports(&path, &source) {
                match import.file {
                    Some(file) => queue.push(file),
                    None if import.guarded || !import.is_there => {}
                    None => packages.extend(package_of(&import.name).map(str::to_string)),
                }
            }
        }
    }
    files.remove(&manifest);
    let plugins = own["oclif"]["plugins"].as_array().into_iter().flatten();
    let plugins = plugins.filter_map(|plugin| plugin.as_str());
    packages.extend(plugins.map(str::to_string).filter(|name| {
        let mut above = package.ancestors();
        above.any(|dir| dir.join("node_modules").join(name).is_dir())
    }));
    packages.retain(|package| !program.shipped.contains(package));
    let all = files
        .iter()
        .fold(commands, |all, file| shared_folder(&all, file));
    let mut folders: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        // Never all of the package, which holds its `node_modules`.
        let folder = if package.starts_with(&all) {
            let within = file.strip_prefix(package).ok();
            let first = within.and_then(|within| within.components().next());
            first.map_or_else(|| file.clone(), |first| package.join(first))
        } else {
            all.clone()
        };
        folders.entry(folder).or_default().push(file);
    }
    (!folders.is_empty()).then_some(Commands {
        manifest,
        folders,
        packages,
    })
}

/// Whether oclif takes it for a command, or a command can import it.
fn is_loaded(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let middle = name.rsplit('.').nth(1);
    let is_code = is_module_extension(path) || name.ends_with(".json");
    is_code && !matches!(middle, Some("d" | "test" | "spec"))
}

/// The deepest folder both paths are in. `one` itself, when `other` is in it.
fn shared_folder(one: &Path, other: &Path) -> PathBuf {
    let mut shared = one.ancestors().filter(|it| other.starts_with(it));
    shared.next().unwrap_or(one).to_path_buf()
}

/// Whether what `named` stands for is looked for in a folder the module is in, and has a
/// name that something in there could have.
fn is_in(named: &Named, module: &Path) -> bool {
    let could_be = |name: &str| {
        let pattern = named.pattern.as_ref();
        pattern.is_none_or(|pattern| pattern.begins(name))
    };
    module.starts_with(&named.path)
        && std::fs::read_dir(&named.path).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| could_be(&entry.file_name().to_string_lossy()))
        })
}

/// Where the settings of a program's user are: beside the entry, and in the top folder of the
/// project and of the program's package in there.
pub struct Tops {
    entry: PathBuf,
    /// The folder of the outermost `package.json` in the same repository: what a framework
    /// builds has one of its own, and reads files beside it.
    project: PathBuf,
    package: PathBuf,
}

impl Tops {
    /// Of a program whose entry is in `folder`.
    pub fn of(folder: &Path) -> Self {
        let (project, package) = project(folder);
        Self {
            entry: folder.to_path_buf(),
            project,
            package,
        }
    }

    /// Whether `path` is a file in one of them.
    pub fn have(&self, path: &Path) -> bool {
        let tops = [&self.entry, &self.project, &self.package];
        path.parent()
            .is_some_and(|folder| tops.into_iter().any(|top| top == folder))
            && path.file_name().is_some_and(|name| name != "package.json")
            && path.is_file()
    }
}

fn project(own: &Path) -> (PathBuf, PathBuf) {
    let mut project = own;
    let mut package = None;
    for folder in own.ancestors() {
        if let Ok(manifest) = nub_core::package_json::read(folder.join("package.json")) {
            project = folder;
            // `{"type":"module"}` alone marks a format.
            let manifest = nub_core::package_json::parse::<serde_json::Value>(&manifest).ok();
            if manifest.is_some_and(|it| it.get("name").is_some()) {
                package.get_or_insert(folder);
            }
        }
        if folder.join(".git").exists()
            || folder
                .file_name()
                .is_some_and(|name| name == "node_modules")
        {
            break;
        }
    }
    let package = package.unwrap_or(project);
    (project.to_path_buf(), package.to_path_buf())
}

impl Commands {
    fn note(&self, flags: &Flags, shown: &dyn Fn(&Path) -> String) -> Option<String> {
        const FLAGS: usize = 8;
        let ships = |path: &PathBuf| flags.include(path) || flags.excludes.cover(path);
        let manifest = Some(&self.manifest).filter(|path| !ships(path));
        let folders = self.folders.iter();
        let folders = folders.filter(|(_, files)| !files.iter().all(ships));
        let mut left: Vec<String> = manifest
            .into_iter()
            .chain(folders.map(|(folder, _)| folder))
            .map(|path| format!("--include={}", shown(path)))
            .collect();
        let packages = Vec::from_iter(self.packages.iter().cloned());
        let mut more = String::new();
        if packages.len() <= FLAGS {
            left.extend(packages.iter().map(|it| format!("--unbundled={it}")));
        } else {
            left.push("and --unbundled for each package they use:".to_string());
            more = format!("\n  {}", packages.join(", "));
        }
        (!left.is_empty()).then(|| {
            format!(
                "note: @oclif/core finds commands through package.json and loads them from files \
                 that aren't in the program.\n  To add them: {}{more}",
                left.join(" ")
            )
        })
    }
}

impl Found {
    /// What ships, as the program names it.
    pub fn files(&self) -> BTreeSet<PathBuf> {
        let files = self.ship.iter().flat_map(|shipment| &shipment.files);
        files.cloned().collect()
    }

    /// Say what ships and what doesn't. `working_dir` is what the paths shown are relative
    /// to.
    pub fn report(&self, flags: &Flags, working_dir: &Path) {
        let shown = |path: &Path| {
            let near = pathdiff::diff_paths(path, working_dir);
            slash_path(&near.unwrap_or_else(|| path.to_path_buf()))
        };
        for note in self.notes(flags, &shown) {
            super::note(&note);
        }
    }

    fn notes(&self, flags: &Flags, shown: &dyn Fn(&Path) -> String) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.ship.is_empty() {
            notes.push(self.shipped(shown));
        }
        // Right for a script that a server hands to a browser, and wrong for a folder of
        // plugins, whose imports were never followed.
        let mut files = self.files();
        files.extend(flags.included.iter().cloned());
        let partial: Vec<String> = files
            .iter()
            .filter(|file| {
                let sets = [&flags.included, &self.scripts, &self.bundled];
                !sets.iter().any(|set| set.contains(*file))
            })
            .filter(|file| missing(file, &files).iter().any(|it| !it.guarded))
            .map(|file| shown(file))
            .collect();
        if !partial.is_empty() {
            notes.push(format!(
                "note: the program can read these files but not run them, because they import \
                 modules that are not beside them: {}",
                some_of(partial)
            ));
        }
        let mut packages = BTreeSet::new();
        let without = self.scripts.iter().filter_map(|script| {
            let mut missing = missing(script, &files);
            missing.retain(|it| match (&it.file, script.parent()) {
                (Some(file), _) => !flags.excludes.cover(file),
                (None, Some(folder)) => package_of(&it.name).is_none_or(|package| {
                    !self.packages.contains(package) && !flags.ship_package(folder, package)
                }),
                (None, None) => true,
            });
            let here = missing.iter().filter(|it| it.file.is_none() && it.is_there);
            packages.extend(here.filter_map(|it| Some(package_of(&it.name)?.to_string())));
            let names: BTreeSet<_> = missing.into_iter().map(|it| it.name).collect();
            let some = !names.is_empty();
            some.then(|| format!("{} ({})", shown(script), some_of(Vec::from_iter(names))))
        });
        let without: Vec<String> = without.collect();
        if !without.is_empty() {
            let packages = packages.iter().map(|it| format!(" --unbundled {it}"));
            let to_add = match packages.collect::<String>() {
                flags if flags.is_empty() => flags,
                flags => format!("\n  To add the packages:{flags}"),
            };
            notes.push(format!(
                "note: these scripts run as the files they are, and don't find a module they \
                 import there: {}{to_add}",
                some_of(without)
            ));
        }
        if !self.twice.is_empty() {
            let twice = self.twice.iter();
            let twice = twice.map(|(module, by)| format!("{} (by {})", shown(module), shown(by)));
            notes.push(format!(
                "note: these modules load twice, in the program and as files, and each copy has a \
                 state of its own: {}",
                some_of(twice.collect())
            ));
        }
        let unloadable = self.scripts.iter().filter(|it| !as_written::runs(it));
        let unloadable: Vec<String> = unloadable.map(|it| shown(it)).collect();
        if !unloadable.is_empty() {
            notes.push(format!(
                "note: these scripts run as the files they are, and Node can't load them like \
                 that: {}\n  They have TypeScript to compile, or import a file that isn't code. A \
                 script that `fork` or `new Worker` starts right there is bundled instead",
                some_of(unloadable)
            ));
        }
        for (path, why) in &self.held {
            if !flags.settle(path) {
                notes.push(held(path, why, shown));
            }
        }
        notes.extend(self.commands.as_ref().and_then(|it| it.note(flags, shown)));
        if let Some(search) = self.search.as_ref().filter(|_| flags.included.is_empty()) {
            notes.push(format!(
                "note: {}:{} finds a file from its own folder, by a name only known when it runs:\n\
                 \x20\x20\x20\x20{}\n\
                 \x20\x20Files found that way aren't in the program. To add them: --include <path>",
                shown(&search.module),
                search.line,
                search.code,
            ));
        }
        notes
    }

    /// The build can't recognize every secret, so this list is what lets a reader do it.
    fn shipped(&self, shown: &dyn Fn(&Path) -> String) -> String {
        const LINES: usize = 20;
        let mut unlisted = self.files();
        let count = unlisted.len();
        let mut total = 0;
        let mut lines = Vec::new();
        // In path order, so a folder comes before what is in it.
        for Shipment { named, files, .. } in &self.ship {
            let new: Vec<_> = files.iter().filter(|file| unlisted.remove(*file)).collect();
            if new.is_empty() {
                continue;
            }
            let bytes = new.iter().filter_map(|file| std::fs::metadata(file).ok());
            let bytes: u64 = bytes.map(|file| file.len()).sum();
            total += bytes;
            let mut line = shown(&named.path);
            if named.path.is_dir() {
                let pattern = named.pattern.as_ref().map(ToString::to_string);
                line.push('/');
                line.push_str(&pattern.unwrap_or_default());
                line.push_str(&format!("  {},", files_of(new.len())));
            } else {
                line.push(' ');
            }
            lines.push(format!("{line} {}", super::file_size(bytes)));
        }
        let more = lines.len().saturating_sub(LINES);
        lines.truncate(LINES);
        if more > 0 {
            lines.push(format!("and {more} more"));
        }
        let shipped = self.files();
        let left_out: BTreeSet<&PathBuf> = self
            .ship
            .iter()
            .flat_map(|shipment| &shipment.left_out)
            .filter(|path| !shipped.contains(*path))
            .collect();
        if !left_out.is_empty() {
            let names = left_out.into_iter().map(|path| {
                let is_folder = path.is_dir() && !path.is_symlink();
                shown(path) + if is_folder { "/" } else { "" }
            });
            lines.push(format!(
                "left out: {} (--include ships one)",
                some_of(names.collect())
            ));
        }
        format!(
            "note: shipping {} the program names by path, {}:\n  {}",
            files_of(count),
            super::file_size(total),
            lines.join("\n  ")
        )
    }
}

/// Say why a path the program names isn't in it, and how to ship it.
fn held(path: &Path, why: &Held, shown: &dyn Fn(&Path) -> String) -> String {
    let name = shown(path);
    let flag = format!("--include={name}");
    let flag = match name.contains(char::is_whitespace) {
        true => format!("\"{flag}\""),
        false => flag,
    };
    let why = match why {
        Held::Optional => {
            return format!(
                "note: {name} is read when it is there, and isn't in the program. {flag} ships \
                 it. To read one beside the executable, use dirname(process.execPath)"
            );
        }
        Held::Secret(files) if files.iter().any(|file| file == path) => {
            "it can hold a secret".to_string()
        }
        Held::Secret(files) => format!(
            "it has files that can hold a secret: {}",
            some_of(files.iter().map(|file| shown(file)).collect())
        ),
        Held::LocalData => "it looks like this machine's own data".to_string(),
        Held::Outside => "it is outside the project".to_string(),
        Held::TooBig => "the folder is too big to ship unasked".to_string(),
        Held::Written => "the program writes to it".to_string(),
    };
    let all = if path.is_dir() { "all of it" } else { "it" };
    format!(
        "note: {name} is named by the program but not in the executable, because {why}. {flag} \
         ships {all}"
    )
}

fn files_of(count: usize) -> String {
    match count {
        1 => "1 file".to_string(),
        count => format!("{count} files"),
    }
}

fn some_of(mut names: Vec<String>) -> String {
    const MAX: usize = 5;
    let more = names.len().saturating_sub(MAX);
    names.truncate(MAX);
    if more > 0 {
        names.push(format!("and {more} more"));
    }
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use super::super::assets::{Excludes, Layout, plan};
    use super::super::bundle::canonicalize_for_bundler;
    use super::*;

    /// A project on disk, with the modules in `src` and the entry at `src/main.mjs`.
    struct Project {
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let project = Self {
                root: canonicalize_for_bundler(dir.path()),
                _dir: dir,
            };
            project.write("package.json", r#"{"name":"app"}"#);
            project.write("src/main.mjs", "");
            for (name, text) in files {
                project.write(name, text);
            }
            project
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.path(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// `name` with the separators of this system.
        fn path(&self, name: &str) -> PathBuf {
            name.split('/')
                .fold(self.root.clone(), |path, part| path.join(part))
        }

        fn layout(&self, include: &[&str], exclude: &[&str]) -> (Layout, Flags) {
            let own = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
            let entry_dir = canonicalize_for_bundler(&self.path("src"));
            let layout = plan(&entry_dir, &self.root, &own(include), &own(exclude)).unwrap();
            let flags = Flags {
                included: layout.assets.iter().map(|it| it.source.clone()).collect(),
                excludes: Excludes::parse(&self.root, &own(exclude)).unwrap(),
                unbundled: Vec::new(),
            };
            (layout, flags)
        }

        fn found(&self, modules: &[&str], flags: &Flags) -> Found {
            let modules: Vec<_> = modules.iter().map(|name| self.path(name)).collect();
            find(&Program {
                entry: &self.path("src/main.mjs"),
                modules: &modules.iter().map(|path| path.to_str().unwrap()).collect(),
                runtime_dir: None,
                tsconfig: None,
                flags,
                names: None,
                shipped: BTreeSet::from(["@oclif/core".to_string(), "there".to_string()]),
                required: BTreeMap::new(),
            })
        }

        /// What the build says of a program with this source and these flags.
        fn says(&self, source: &str, include: &[&str], exclude: &[&str]) -> String {
            // `__dirname` is a name only a CommonJS module has.
            let module = match source.contains("__dirname") || source.contains("__filename") {
                true => "src/other.cjs",
                false => "src/main.mjs",
            };
            self.write(module, source);
            let (_, flags) = self.layout(include, exclude);
            let shown = |path: &Path| slash_path(&pathdiff::diff_paths(path, &self.root).unwrap());
            let found = self.found(&[module], &flags);
            found.notes(&flags, &shown).join("\n")
        }
    }

    #[test]
    fn the_commands_of_an_oclif_program_are_told_with_the_flags_that_ship_them() {
        for commands in [
            r#""./lib/commands""#,
            r#"{"strategy":"pattern","target":"./lib/commands"}"#,
        ] {
            let project = Project::new(&[("lib/commands/hello.js", "")]);
            assert_eq!(project.says("", &[], &[]), "");
            let manifest = format!(r#"{{"name":"app","oclif":{{"commands":{commands}}}}}"#);
            project.write("package.json", &manifest);
            let both = ["package.json", "lib/commands"];
            for (included, left) in [
                (&[][..], "--include=package.json --include=lib/commands"),
                (&both[..1], "--include=lib/commands"),
                (&both[1..], "--include=package.json"),
            ] {
                let said = project.says("", included, &[]);
                assert!(
                    said.ends_with(&format!("\n  To add them: {left}")),
                    "{said}"
                );
            }
            assert_eq!(project.says("", &both, &[]), "");
        }
    }

    #[test]
    fn what_the_commands_of_an_oclif_program_import_is_told_with_them() {
        let project = Project::new(&[
            (
                "package.json",
                r#"{"name":"app","oclif":{"commands":"./dist/commands","plugins":["plugin","no","x-*"]}}"#,
            ),
            (
                "dist/commands/hello.js",
                "require('one'); require('there'); require('fs'); require('../base');\n\
                 try { require('maybe') } catch {}",
            ),
            ("dist/commands/hello.test.js", "require('mocha')"),
            ("dist/commands/hello.d.ts", "import 'types'"),
            ("dist/base.js", "require('@scope/two/lib'); require('gone')"),
        ]);
        for package in [
            "one",
            "there",
            "maybe",
            "mocha",
            "types",
            "@scope/two",
            "plugin",
        ] {
            let manifest = format!("node_modules/{package}/package.json");
            project.write(&manifest, "{}");
        }
        let told = |included: &[&str]| {
            let said = project.says("", included, &[]);
            let (_, told) = said.split_once("To add them: ").unwrap_or_default();
            told.to_string()
        };
        assert_eq!(
            told(&[]),
            "--include=package.json --include=dist --unbundled=@scope/two --unbundled=one --unbundled=plugin"
        );
        assert_eq!(
            told(&["package.json", "dist"]),
            "--unbundled=@scope/two --unbundled=one --unbundled=plugin"
        );
        let names = ["a", "b", "c", "d", "e", "f"];
        for package in names {
            project.write(&format!("node_modules/{package}/package.json"), "{}");
        }
        let more = names.map(|name| format!("import '{name}';")).concat();
        project.write("dist/commands/more.js", &more);
        assert_eq!(
            told(&[]),
            "--include=package.json --include=dist and --unbundled for each package they use:\n  \
             @scope/two, a, b, c, d, e, f, one, plugin"
        );
        // A file at the top of the package, so that its folder is all of it.
        project.write("base.js", "");
        project.write("dist/commands/more.js", "require('../../base')");
        assert_eq!(
            told(&["package.json"]),
            "--include=base.js --include=dist --unbundled=@scope/two --unbundled=one --unbundled=plugin"
        );
    }

    const KEY: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";

    #[test]
    fn a_file_found_by_a_computed_name_is_shown_where_it_is_asked_for() {
        let project = Project::new(&[("src/a.txt", "")]);
        for (source, shown) in [
            // As Nitro writes it, with a list that isn't in the module.
            (
                "globalThis._importMeta_={url:import.meta.url};\n\
                 const dir = dirname(fileURLToPath(globalThis._importMeta_.url));\n\
                 const read = (id) => readFile(resolve(dir, assets[id].path));",
                Some((3, "resolve(dir, assets[id].path)")),
            ),
            // As Astro's Node adapter does: up from the module to a folder it knows.
            (
                "let at = path.dirname(import.meta.url);\n\
                 while (!at.endsWith(name)) at = path.dirname(at);\n\
                 const entry = at + '/entry.mjs';\n\
                 const client = new URL(slash(options.client), entry); use(client)",
                Some((4, "new URL(slash(options.client), entry)")),
            ),
            (
                "readFile(__dirname + '/' + name)",
                Some((1, "__dirname + '/' + name")),
            ),
            (
                "let file = 'b.txt'; if (x) file = x; readFile(join(__dirname, file))",
                Some((1, "join(__dirname, file)")),
            ),
            // The whole name is there to read, and nothing in the folder has it.
            (
                "const N = 'b.txt'; readFile(join(__dirname, '..', N))",
                None,
            ),
            // Made when the program runs.
            ("writeFile(join(__dirname, 'cache', name))", None),
            ("writeFile(join(__dirname, name))", None),
            ("readFile(join(__dirname, `made-${name}`))", None),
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
            let module = match source.contains("__") {
                true => "src/other.cjs",
                false => "src/main.mjs",
            };
            let expected = shown.map_or(String::new(), |(line, code)| {
                format!(
                    "note: {module}:{line} finds a file from its own folder, by a name only known when it runs:\n    \
                     {code}\n  \
                     Files found that way aren't in the program. To add them: --include <path>"
                )
            });
            assert_eq!(project.says(source, &[], &[]), expected, "{source}");
        }
    }

    #[test]
    fn a_file_or_folder_the_source_names_ships_and_is_listed() {
        let project = Project::new(&[
            ("config/plain.json", "{}"),
            ("config/service.yaml", "a: 1"),
            ("jobs/mail.js", "require('./missing')"),
            ("jobs/pad.js", "require('node:fs')"),
            ("jobs/notes.md", ""),
            ("public/.DS_Store", "x"),
            ("public/.htaccess", "x"),
            ("public/app.log", "x"),
            ("public/index.html", "<p>"),
            ("public/js/a.js", "0"),
            ("public/node_modules/x/index.js", "0"),
            ("src/words.txt", "a b"),
            ("src/text/one.txt", "1"),
        ]);
        let listed = |lines: &str| format!("note: shipping {lines}");
        for (source, expected) in [
            (
                "readFileSync(join(import.meta.dirname, 'words.txt'))",
                "1 file the program names by path, 3 B:\n  src/words.txt  3 B",
            ),
            (
                "const at = path.join(here, 'text'); var here = dirname(fileURLToPath(import.meta.url));\n\
                 readdirSync(at); readFileSync(`${at}/one.txt`)",
                "1 file the program names by path, 1 B:\n  src/text/  1 file, 1 B",
            ),
            (
                "readdirSync(new URL('./text/', import.meta.url))",
                "1 file the program names by path, 1 B:\n  src/text/  1 file, 1 B",
            ),
            (
                "readFileSync(join(__dirname, '../config', `${name}.json`))",
                "1 file the program names by path, 2 B:\n  config/*.json  1 file, 2 B",
            ),
            (
                "const files = { a: { path: '../config/plain.json' }, b: { path: './words.txt' } };\n\
                 readFileSync(resolve(__dirname, files[id].path))",
                "2 files the program names by path, 5 B:\n  config/plain.json  2 B\n  src/words.txt  3 B",
            ),
            (
                "const load = () => { const at = files.words; readFileSync(resolve(__dirname, at)) };\n\
                 const files = { words: 'words.txt' };",
                "1 file the program names by path, 3 B:\n  src/words.txt  3 B",
            ),
            (
                "console.log(JSON.stringify(parse(readFileSync(join(__dirname, 'words.txt')))))",
                "1 file the program names by path, 3 B:\n  src/words.txt  3 B",
            ),
            (
                "readFileSync(join(module.path, 'words.txt')); readdirSync(join(dirname(module.filename), 'text'));\n\
                 log(__filename)",
                "2 files the program names by path, 4 B:\n  src/text/  1 file, 1 B\n  src/words.txt  3 B",
            ),
            (
                "require(join(__dirname, '../jobs/pad'))",
                "1 file the program names by path, 18 B:\n  jobs/pad.js  18 B",
            ),
            (
                "module.exports = { views: join(__dirname, '../config') }",
                "2 files the program names by path, 6 B:\n  config/  2 files, 6 B",
            ),
            (
                "serve(join(__dirname, '../public'))",
                "2 files the program names by path, 4 B:\n  public/  2 files, 4 B\n  \
                 left out: public/.htaccess, public/app.log, public/node_modules/ (--include ships one)",
            ),
            (
                "fork(join(__dirname, '../jobs', name + '.js'))",
                "2 files the program names by path, 38 B:\n  jobs/*.js  2 files, 38 B\n\
                 note: these scripts run as the files they are, and don't find a module they \
                 import there: jobs/mail.js (./missing)",
            ),
        ] {
            assert_eq!(project.says(source, &[], &[]), listed(expected), "{source}");
        }

        // A list of more names than the source can be followed through one by one.
        let many: Vec<_> = (0..20)
            .map(|n| format!("k{n}: {{ path: '../public/{n}' }}"))
            .collect();
        let source = format!(
            "const files = {{ {} }}; readFileSync(resolve(__dirname, files[id].path))",
            many.join(", ")
        );
        assert!(
            project
                .says(&source, &[], &[])
                .contains("\n  public/  2 files, 4 B\n")
        );

        // A flag wins over all of it, and what one ships isn't listed again.
        let serve = "serve(join(__dirname, '../public'))";
        assert_eq!(
            project.says(serve, &["public/app.log"], &["public/js"]),
            listed(
                "1 file the program names by path, 3 B:\n  public/  1 file, 3 B\n  \
                 left out: public/.htaccess, public/node_modules/ (--include ships one)"
            )
        );
        assert_eq!(project.says(serve, &["public"], &[]), "");
        let words = "readFileSync(join(import.meta.dirname, 'words.txt'))";
        assert_eq!(project.says(words, &["src/words.txt"], &[]), "");
        assert_eq!(project.says(words, &[], &["src/words.txt"]), "");
        assert_eq!(project.says(serve, &[], &["public"]), "");
    }

    /// What runs from its own file gets what a module in the bundle would.
    #[test]
    fn a_script_that_runs_as_written_ships_with_what_it_needs() {
        let guard = "if (require.main === module)";
        let project = Project::new(&[
            (
                "jobs/mail.js",
                "readFileSync(join(__dirname, '../text/a.txt')); fork(join(__dirname, 'more'))",
            ),
            (
                "jobs/more.js",
                &format!(
                    "{guard} {{ require('./two'); require('dep'); require('no'); require('./no') }}"
                ),
            ),
            (
                "jobs/needs.js",
                "require('dep'); require('no'); require('there')",
            ),
            ("jobs/two.js", "require('./steps/' + name)"),
            ("jobs/steps/one.js", "0"),
            (
                "jobs/url.mjs",
                "import.meta.main; readFile(new URL('../text/b.txt', import.meta.url))",
            ),
            (
                "jobs/asks.js",
                "require('./two'); const at = require.resolve('./steps/one'); require(at);",
            ),
            (
                "jobs/asks.mjs",
                "import './two.js'; import.meta.resolve('../text/b.txt')",
            ),
            ("node_modules/dep/index.js", ""),
            ("jobs/typed.mts", "enum Kind { A }"),
            ("text/a.txt", "a"),
            ("text/b.txt", "b"),
        ]);
        let source = "fork(join(__dirname, '../jobs/mail.js'))";
        let ships = |said: &str| -> Vec<String> {
            let lines = said.lines().filter_map(|line| line.strip_prefix("  "));
            let lines = lines.filter(|line| !line.starts_with("To add"));
            let names = lines.filter_map(|line| line.split_whitespace().next());
            names.map(str::to_string).collect()
        };
        let said = project.says(source, &[], &[]);
        assert_eq!(
            ships(&said),
            [
                "jobs/mail.js",
                "jobs/more.js",
                "jobs/steps/",
                "jobs/two.js",
                "text/a.txt"
            ],
            "{said}"
        );
        let without = "note: these scripts run as the files they are, and don't find a module \
                       they import there: jobs/more.js (dep)\n  To add the packages: --unbundled dep";
        assert!(said.ends_with(without), "{said}");
        // Whichever way it ships.
        let said = project.says(source, &["jobs/mail.js"], &[]);
        assert!(
            !ships(&said).contains(&"jobs/mail.js".to_string()),
            "{said}"
        );
        assert!(ships(&said).contains(&"text/a.txt".to_string()), "{said}");
        // Left out by a flag, so there is nothing to say.
        let said = project.says(source, &[], &["jobs/two.js", "node_modules"]);
        assert!(!said.contains("two"), "{said}");
        for source in [
            "fork(join(__dirname, '../jobs/url.mjs'))",
            "require(join(__dirname, '../jobs', x ? 'url.mjs' : 'steps/one.js'))",
        ] {
            let said = project.says(source, &[], &[]);
            assert!(ships(&said).contains(&"text/b.txt".to_string()), "{said}");
        }
        for (script, asked) in [
            ("jobs/asks.js", "jobs/steps/one.js"),
            ("jobs/asks.mjs", "text/b.txt"),
        ] {
            let said = project.says(&format!("fork(join(__dirname, '../{script}'))"), &[], &[]);
            let ships = ships(&said);
            assert!(ships.iter().any(|it| it == script), "{said}");
            assert!(
                ships.iter().any(|it| asked.starts_with(it.as_str())),
                "{said}"
            );
        }
        let said = project.says(
            "console.log(require(join(__dirname, '../jobs/two')))",
            &[],
            &[],
        );
        assert!(ships(&said).contains(&"jobs/two.js".to_string()), "{said}");
        // Its own file, which is in the bundle.
        for source in [
            "spawn(process.execPath, [__filename]); require('../jobs/two')",
            "createRequire(__filename); require('../jobs/two')",
        ] {
            assert_eq!(
                project.says(source, &["src/other.cjs"], &[]),
                "",
                "{source}"
            );
        }
        // What takes it can run it.
        for source in [
            "new Pool({ filename: join(__dirname, '../jobs/mail.js') })",
            "const at = join(__dirname, '../jobs/mail.js'); spawn('node', [at])",
        ] {
            let said = project.says(source, &[], &[]);
            assert!(ships(&said).contains(&"text/a.txt".to_string()), "{said}");
        }
        let said = project.says(
            "new Pool(join(__dirname, '../jobs/needs.js'))",
            &["jobs/two.js"],
            &[],
        );
        let without =
            "import there: jobs/needs.js (dep, no)\n  To add the packages: --unbundled dep";
        assert!(said.ends_with(without), "{said}");
        for (source, runs) in [("new Pool", true), ("readFile", false)] {
            let source = format!("{source}(join(__dirname, '../jobs/typed.mts'))");
            let said = project.says(&source, &[], &[]);
            let unloadable = "Node can't load them like that: jobs/typed.mts\n";
            assert_eq!(said.contains(unloadable), runs, "{said}");
        }
        // Read, and not run.
        let said = project.says("readFile(join(__dirname, '../jobs/mail.js'))", &[], &[]);
        assert_eq!(ships(&said), ["jobs/mail.js"], "{said}");
    }

    #[test]
    fn what_a_program_names_and_does_not_get_is_told_with_the_flag_that_ships_it() {
        let project = Project::new(&[
            ("alone.sqlite", "x"),
            (
                "accounts/billing.json",
                &format!("-----BEGIN PRIVATE KEY-----\\n{KEY}\\n-----END"),
            ),
            ("certs/server.key", "k"),
            ("certs/old/.env.local", "TOKEN=1"),
            ("credentials/token/plain.txt", "x"),
            ("secrets/plain/a.txt", "x"),
            (
                "mail/notes.txt",
                &format!("-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: 1\n\n{KEY}\n-----END"),
            ),
            ("mixed/plain.json", "{}"),
            ("mixed/credentials.json", "{}"),
            ("my data/.env", "TOKEN=1"),
            ("pages/reset-password.html", "x"),
            (
                "pages/js/forge.js",
                "'-----BEGIN PRIVATE KEY-----\\r\\n' + body + '\\r\\n-----END PRIVATE KEY-----'",
            ),
            ("state/app.db", "x"),
            ("uploads/one.txt", "x"),
            ("public/index.html", "x"),
            ("public/up/one.txt", "x"),
        ]);
        let is_held = |name: &str, why: &str, all: &str| {
            format!(
                "note: {name} is named by the program but not in the executable, because {why}. \
                 --include={name} ships {all}"
            )
        };
        let secret = "it can hold a secret";
        let has = "it has files that can hold a secret:";
        let reads = |name: &str| format!("serve(join(__dirname, '../{name}'))");
        for (source, expected) in [
            (reads("alone.sqlite"), is_held("alone.sqlite", "it looks like this machine's own data", "it")),
            (reads("state"), is_held("state", "it looks like this machine's own data", "all of it")),
            (reads("certs/server.key"), is_held("certs/server.key", secret, "it")),
            (reads("secrets/plain"), is_held("secrets/plain", secret, "all of it")),
            (reads("credentials/token"), is_held("credentials/token", secret, "all of it")),
            (
                reads("certs"),
                is_held("certs", &format!("{has} certs/old/.env.local, certs/server.key"), "all of it"),
            ),
            (reads("accounts"), is_held("accounts", &format!("{has} accounts/billing.json"), "all of it")),
            (reads("mail"), is_held("mail", &format!("{has} mail/notes.txt"), "all of it")),
            (reads("mail/notes.txt"), is_held("mail/notes.txt", secret, "it")),
            (
                "readFile(join(__dirname, '../mixed', n + '.json'))".to_string(),
                is_held("mixed", &format!("{has} mixed/credentials.json"), "all of it"),
            ),
            (
                "readFile(join(__dirname, '../mixed', `p${n}.json`))".to_string(),
                "note: shipping 1 file the program names by path, 2 B:\n  mixed/p*.json  1 file, 2 B".to_string(),
            ),
            (
                reads("pages"),
                "note: shipping 2 files the program names by path, 75 B:\n  pages/  2 files, 75 B".to_string(),
            ),
            (
                reads("my data"),
                is_held("my data", &format!("{has} my data/.env"), "all of it")
                    .replace("--include=my data", "\"--include=my data\""),
            ),
            // Written to, in this module or in another one.
            (
                "const up = join(__dirname, '../uploads'); mkdirSync(up); readdirSync(up)".to_string(),
                is_held("uploads", "the program writes to it", "all of it"),
            ),
            (
                "const f = join(__dirname, '../uploads/one.txt'); cpSync(x, f); readFileSync(f)".to_string(),
                is_held("uploads/one.txt", "the program writes to it", "it"),
            ),
            (
                "const Store = require('better-sqlite3'); new Store(join(__dirname, '../uploads/one.txt'));\n\
                 stat(join(__dirname, '../uploads/one.txt'))".to_string(),
                is_held("uploads/one.txt", "the program writes to it", "it"),
            ),
            (
                "const f = join(__dirname, '../uploads/one.txt'); openSync(f, 'a'); readFileSync(f)".to_string(),
                is_held("uploads/one.txt", "the program writes to it", "it"),
            ),
            (
                "serve(join(__dirname, '../public')); rename(x, join(__dirname, '../public/up', name))".to_string(),
                "note: shipping 1 file the program names by path, 1 B:\n  public/  1 file, 1 B\n  \
                 left out: public/up/ (--include ships one)".to_string(),
            ),
            // Only written, printed or asked about, or not there.
            (
                "const f = join(__dirname, '../uploads/one.txt'); writeFileSync(f, x); console.log(f, relative(cwd, f))".to_string(),
                String::new(),
            ),
            ("if (existsSync(join(__dirname, '../uploads'))) dev()".to_string(), String::new()),
            (reads("missing"), String::new()),
            (reads("src"), String::new()),
        ] {
            assert_eq!(project.says(&source, &[], &[]), expected, "{source}");
        }

        let certs = reads("certs");
        assert_eq!(project.says(&certs, &["certs"], &[]), "");
        assert_eq!(project.says(&certs, &[], &["certs"]), "");
        assert_eq!(
            project.says(&certs, &[], &["certs/server.key"]),
            is_held("certs", &format!("{has} certs/old/.env.local"), "all of it")
        );

        for n in 0..1001 {
            project.write(&format!("many/{n}.txt"), "");
        }
        std::fs::create_dir_all(project.path("big")).unwrap();
        let big = std::fs::File::create(project.path("big/data.bin")).unwrap();
        big.set_len(21 << 20).unwrap();
        for name in ["many", "big"] {
            assert_eq!(
                project.says(&reads(name), &[], &[]),
                is_held(name, "the folder is too big to ship unasked", "all of it")
            );
        }
    }

    /// The bundle places a file that a URL names, unless it can hold a secret.
    #[test]
    fn a_secret_named_by_a_url_is_held_too() {
        let project = Project::new(&[
            ("keys/deploy.key", "k"),
            (
                "keys/plain.txt",
                &format!("-----BEGIN PRIVATE KEY-----\n{KEY}\n-----END"),
            ),
            ("secrets/work.js", ""),
            ("state/app.db", "x"),
            ("uploads/one.txt", "x"),
        ]);
        let url = |name: &str| format!("new URL('../{name}', import.meta.url)");
        for name in ["keys/deploy.key", "keys/plain.txt"] {
            let source = format!("readFileSync({})", url(name));
            let held = format!(
                "note: {name} is named by the program but not in the executable, because it can \
                 hold a secret. --include={name} ships it"
            );
            assert_eq!(project.says(&source, &[], &[]), held);
            assert_eq!(project.says(&source, &[name], &[]), "");
            assert_eq!(project.says(&source, &[], &[name]), "");
        }
        for source in [
            format!("readFileSync({})", url("state/app.db")),
            format!(
                "const f = {}; writeFileSync(f, x); readFileSync(f)",
                url("uploads/one.txt")
            ),
            format!("new Worker({}, options)", url("secrets/work.js")),
        ] {
            assert_eq!(project.says(&source, &[], &[]), "", "{source}");
        }
    }

    /// The list of the CAs that a client trusts is a `.pem`, and so is a server's key.
    #[test]
    fn a_pem_file_goes_by_what_is_in_it() {
        let block = |label: &str| {
            format!("Added in 2024\n-----BEGIN {label}-----\n{KEY}\n-----END {label}-----\n")
        };
        let project = Project::new(&[]);
        let one = "readFile(join(__dirname, '../ca/all.pem'))";
        let folder = "serve(join(__dirname, '../ca'))";
        let cut = "-----BEGIN CERTIFICATE-----\nMIIB";
        for (text, ships) in [
            (block("CERTIFICATE") + &block("CERTIFICATE"), true),
            (block("PUBLIC KEY"), true),
            (block("CERTIFICATE") + &block("PRIVATE KEY"), false),
            (
                block("CERTIFICATE") + &block("ENCRYPTED PRIVATE KEY"),
                false,
            ),
            (block("CERTIFICATE") + "-----BEGIN RSA PRIVATE KEY", false),
            (block("CERTIFICATE") + "BEGIN PRIVATE KEY", false),
            (block("OPENSSH PRIVATE KEY"), false),
            (block("SSL SESSION PARAMETERS"), false),
            (block("CERTIFICATE") + cut, false),
            (KEY.to_string(), false),
            (String::new(), false),
        ] {
            project.write("ca/all.pem", &text);
            for source in [one, folder] {
                let said = project.says(source, &[], &[]);
                assert_eq!(
                    said.starts_with("note: shipping 1 file "),
                    ships,
                    "{text}: {said}"
                );
                assert_eq!(said.contains("can hold a secret"), !ships, "{text}: {said}");
            }
        }
    }

    #[test]
    fn nothing_outside_the_project_ships() {
        let outside = Project::new(&[("text/a.txt", "x")]);
        let project = Project::new(&[("public/index.html", "x")]);
        let far = pathdiff::diff_paths(outside.path("text"), project.path("src")).unwrap();
        let far = slash_path(&far);
        let said = project.says(&format!("serve(join(__dirname, '{far}'))"), &[], &[]);
        assert!(
            said.contains("because it is outside the project."),
            "{said}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.path("text"), project.path("link")).unwrap();
            symlink(outside.path("text"), project.path("public/shared")).unwrap();
            symlink(outside.path("text/a.txt"), project.path("public/a.txt")).unwrap();
            symlink(
                project.path("public/index.html"),
                project.path("public/b.html"),
            )
            .unwrap();
            let said = project.says("serve(join(__dirname, '../link'))", &[], &[]);
            assert!(
                said.contains("because it is outside the project."),
                "{said}"
            );
            assert_eq!(
                project.says("serve(join(__dirname, '../public'))", &[], &[]),
                "note: shipping 2 files the program names by path, 2 B:\n  public/  2 files, 2 B\n  \
                 left out: public/a.txt, public/shared (--include ships one)"
            );
            // The name a link leads to counts as the file's own.
            project.write("deploy.key", "k");
            symlink(project.path("deploy.key"), project.path("public/c.txt")).unwrap();
            let said = project.says("serve(join(__dirname, '../public'))", &[], &[]);
            assert!(said.contains("can hold a secret: public/c.txt."), "{said}");
        }
    }

    #[test]
    fn a_path_is_followed_to_the_modules_that_import_it() {
        let dir = "export const dir = dirname(fileURLToPath(import.meta.url));";
        for (paths, uses, shipped) in [
            // As SvelteKit's Node adapter writes it.
            (
                format!("{dir} export const base = '';"),
                "import { dir, base } from '../lib/paths.mjs'; serve(`${dir}/client${base}`)",
                "lib/client",
            ),
            // As Nitro 2 does, and Nitro 3.
            (
                "globalThis._importMeta_={url:import.meta.url,env:process.env};".to_string(),
                "const assets = { a: { path: './client/a.txt' } };\n\
                 readFile(resolve(dirname(fileURLToPath(globalThis._importMeta_.url)), assets[id].path))",
                "lib/client/a.txt",
            ),
            (
                "globalThis.__nitro_main__ = import.meta.url;".to_string(),
                "const assets = { a: { type: 'text/plain', path: './client/a.txt' } };\n\
                 const file = assets[id], main = globalThis.__nitro_main__;\n\
                 readFile(main ? resolve(dirname(fileURLToPath(main)), file.path) : file.path)",
                "lib/client/a.txt",
            ),
            // By the name alone, and from an object that has one of its own.
            (
                "global.root = import.meta.dirname;".to_string(),
                "serve(join(root, 'client'))",
                "lib/client",
            ),
            (
                "const at = { root: import.meta.dirname }; global.app = at;".to_string(),
                "serve(join(global.app.root, 'client'))",
                "lib/client",
            ),
            (
                "globalThis.root = join(import.meta.dirname, '..');".to_string(),
                "readFile(join(root, `lib/client/${name}.txt`))",
                "lib/client",
            ),
            // A variable of that name is another one, and a computed name can be any.
            (
                "globalThis.root = import.meta.dirname;".to_string(),
                "const root = homedir(); serve(join(root, 'client'))",
                "",
            ),
            (
                "globalThis.root = import.meta.dirname;".to_string(),
                "serve(join(globalThis[name], 'client'))",
                "",
            ),
            // The folder of the module that sets it holds code, as the module's own does.
            (
                "globalThis.root = import.meta.dirname;".to_string(),
                "readFile(join(root, name)); serve(root)",
                "",
            ),
            (
                "globalThis.here = new URL('.', import.meta.url);".to_string(),
                "readFile(new URL('client/a.txt', here))",
                "lib/client/a.txt",
            ),
            // Only as high as it says.
            (
                "globalThis.root = import.meta.dirname;\n\
                 while (up) globalThis.root = dirname(globalThis.root);"
                    .to_string(),
                "serve(join(globalThis.root, 'lib/client'))",
                "",
            ),
            // A second copy of a module would have a state of its own.
            (
                "globalThis.root = import.meta.dirname;".to_string(),
                "try { require(join(root, 'paths.mjs')) } catch {}",
                "",
            ),
            (
                "globalThis.main = import.meta.url;".to_string(),
                "const load = createRequire(globalThis.main)",
                "",
            ),
            // What the program writes to stays out, unless it is named without the global.
            (
                "globalThis.root = import.meta.dirname;".to_string(),
                "serve(join(root, 'client')); writeFile(join(root, 'client', name), x)",
                "",
            ),
            (
                "globalThis.root = import.meta.dirname; serve(join(import.meta.dirname, 'client'));"
                    .to_string(),
                "serve(join(root, 'client')); writeFile(join(root, 'client', name), x)",
                "lib/client",
            ),
            (
                "globalThis.data = join(import.meta.dirname, 'client');".to_string(),
                "serve(globalThis.data); writeFile(join(globalThis.data, name), x)",
                "lib/client",
            ),
            (
                dir.to_string(),
                "import { dir as lib } from '../lib/paths.mjs'; readdir(join(lib, 'client'))",
                "lib/client",
            ),
            // Known from its use, not from its export.
            (
                "const f = join(import.meta.dirname, '../src/config.json'); export { f as file };"
                    .to_string(),
                "import { file } from '../lib/paths.mjs'; if (existsSync(file)) readFile(file)",
                "",
            ),
            (
                "export const data = join(import.meta.dirname, 'client');".to_string(),
                "import { data } from '../lib/paths.mjs'; writeFile(join(data, name), x)",
                "",
            ),
            (
                "export const file = join(import.meta.dirname, '../src/config.json');".to_string(),
                "import { file as at } from '../lib/paths.mjs'; if (existsSync(at)) readFile(at)",
                "",
            ),
            // Nothing that is followed uses it.
            (
                "export default join(import.meta.dirname, 'client');".to_string(),
                "import at from '../lib/paths.mjs'; serve(at)",
                "lib/client",
            ),
            (
                "export const data = join(import.meta.dirname, 'client');".to_string(),
                "import * as at from '../lib/paths.mjs'; serve(at.data)",
                "lib/client",
            ),
            (
                "export const data = join(import.meta.dirname, 'client');".to_string(),
                "import '../lib/paths.mjs'",
                "lib/client",
            ),
        ] {
            let project = Project::new(&[
                ("lib/client/a.txt", "x"),
                ("lib/paths.mjs", &paths),
                ("src/config.json", "{}"),
                ("src/main.mjs", uses),
            ]);
            let found = project.found(&["lib/paths.mjs", "src/main.mjs"], &Flags::default());
            let names = found.ship.iter().map(|it| it.named.path.clone());
            let expected = Vec::from_iter((!shipped.is_empty()).then(|| project.path(shipped)));
            assert_eq!(names.collect::<Vec<_>>(), expected, "{paths} {uses}");
        }

        // Through another module.
        let project = Project::new(&[
            ("lib/client/a.txt", "x"),
            ("lib/index.ts", "export { dir } from './paths';"),
            ("lib/paths.ts", dir),
            (
                "src/main.mjs",
                "import { dir } from '../lib/index.js'; serve(`${dir}/client`)",
            ),
        ]);
        let modules = ["lib/index.ts", "lib/paths.ts", "src/main.mjs"];
        let found = project.found(&modules, &Flags::default());
        assert_eq!(found.files().len(), 1);
    }

    /// Nitro compresses its public files when it builds, and picks one for each request.
    #[test]
    fn the_compressed_copies_of_a_listed_file_ship_with_it() {
        let project = Project::new(&[
            ("public/a.js", "x"),
            ("public/a.js.br", "x"),
            ("public/a.js.gz", "x"),
            ("public/other.js", "x"),
            (
                "src/main.mjs",
                "const files = { '/a.js': { path: '../public/a.js' } };\n\
                 const file = files[id];\n\
                 const name = file.path + (encoding ? ENDINGS[encoding] : '');\n\
                 readFile(resolve(import.meta.dirname, name))",
            ),
        ]);
        let found = project.found(&["src/main.mjs"], &Flags::default());
        let expected = ["public/a.js", "public/a.js.br", "public/a.js.gz"];
        assert_eq!(
            found.files(),
            expected.map(|name| project.path(name)).into()
        );
    }

    /// What a framework builds is a package of its own, in the project's.
    #[test]
    fn a_built_server_in_a_package_of_its_own_gets_the_files_beside_it() {
        let project = Project::new(&[
            ("src/package.json", r#"{"name":"built"}"#),
            ("public/index.html", "x"),
        ]);
        let said = project.says("serve(join(__dirname, '../public'))", &[], &[]);
        assert!(said.starts_with("note: shipping 1 file "), "{said}");
        // Another repository around it is another project.
        project.write("src/.git/HEAD", "x");
        let said = project.says("serve(join(__dirname, '../public'))", &[], &[]);
        assert!(said.contains("it is outside the project."), "{said}");
    }

    /// Windows can't hold these, so this system has to.
    #[cfg(unix)]
    #[test]
    fn a_name_the_target_does_not_allow_is_left_out() {
        let project = Project::new(&[
            ("public/a.txt", "x"),
            ("public/aux.txt", "x"),
            (
                "src/main.mjs",
                "serve(join(import.meta.dirname, '../public'))",
            ),
        ]);
        let module = project.path("src/main.mjs");
        let files = |names| {
            let found = find(&Program {
                entry: &module,
                modules: &BTreeSet::from([module.to_str().unwrap()]),
                runtime_dir: None,
                tsconfig: None,
                flags: &Flags::default(),
                names,
                shipped: BTreeSet::new(),
                required: BTreeMap::new(),
            });
            found.files().len()
        };
        assert_eq!(files(Some(NameRules::Windows)), 1);
        assert_eq!(files(None), 2);
    }

    /// Beside the entry and in the project's root folder is where people keep settings.
    #[test]
    fn a_file_a_program_can_do_without_is_left_to_whoever_runs_it() {
        let project = Project::new(&[
            ("config.json", "{}"),
            ("src/config.json", "{}"),
            ("src/deep/config.json", "{}"),
        ]);
        let f = "const f = join(__dirname, 'config.json');";
        for (source, optional) in [
            (format!("{f} readFileSync(f)"), false),
            (format!("{f} if (existsSync(f)) readFileSync(f)"), true),
            (
                format!("{f} const c = fs.existsSync(f) ? readFileSync(f) : {{}}"),
                true,
            ),
            (format!("{f} existsSync(f) && readFileSync(f)"), true),
            (
                format!("{f} if (!existsSync(f)) return {{}}; readFileSync(f)"),
                true,
            ),
            (
                format!("{f} async () => {{ if (await exists(f)) await readFile(f) }}"),
                true,
            ),
            (
                format!("{f} try {{ readFileSync(f) }} catch {{ console.warn('no', f) }}"),
                true,
            ),
            (
                format!(
                    "{f} try {{ readFileSync(f) }} catch (e) {{ if (e.code !== 'ENOENT') throw e; }}"
                ),
                true,
            ),
            (
                format!(
                    "{f} try {{ readFileSync(f) }} catch (e) {{ if (e.code === 'ENOENT') return {{}}; throw e; }}"
                ),
                true,
            ),
            (
                format!(
                    "{f} try {{ require(f) }} catch (e) {{ if (e.code !== 'MODULE_NOT_FOUND') throw e; }}"
                ),
                true,
            ),
            (
                format!(
                    "{f} async () => {{ await readFile(f).then(JSON.parse).catch(() => null) }}"
                ),
                true,
            ),
            (
                format!(
                    "{f} readFile(f).catch(function (e) {{ if (e.code === 'ENOENT') return ''; throw e }})"
                ),
                true,
            ),
            // The program needs it, or what it does without it can't be told.
            (
                format!(
                    "{f} try {{ readFileSync(f) }} catch (e) {{ if (e.code === 'ENOENT') process.exit(1); }}"
                ),
                false,
            ),
            (
                format!(
                    "{f} try {{ readFileSync(f) }} catch (e) {{ if (e.code !== 'EACCES') throw e; }}"
                ),
                false,
            ),
            (
                format!(
                    "{f} try {{ require(f) }} catch (e) {{ if (e.code !== 'ENOENT') throw e; }}"
                ),
                false,
            ),
            (format!("{f} readFile(f).catch(() => setup())"), false),
            (format!("{f} readFile(f).catch(fail)"), false),
            (format!("{f} readFile(f).then(() => null)"), false),
            (
                format!(
                    "{f} if (!existsSync(f)) {{ console.error('no'); process.exit(1) }} readFileSync(f)"
                ),
                false,
            ),
            (
                format!("{f} if (!existsSync(f)) throw 1; readFileSync(f)"),
                false,
            ),
            (
                format!("{f} if (existsSync(f)) readFileSync(f); else fail()"),
                false,
            ),
            (
                format!("{f} if (!existsSync(f)) console.warn('no'); readFileSync(f)"),
                false,
            ),
            (
                format!("{f} try {{ readFileSync(f) }} catch (e) {{ throw e }}"),
                false,
            ),
            (
                format!("{f} try {{ readFileSync(f) }} catch {{ return setup() }}"),
                false,
            ),
            (
                format!("{f} try {{ readFileSync(f) }} catch {{ return Promise.reject() }}"),
                false,
            ),
            (
                format!("{f} try {{ readFileSync(f) }} finally {{ }}"),
                false,
            ),
            (
                format!("{f} try {{ on(() => readFileSync(f)) }} catch {{ }}"),
                false,
            ),
            (format!("{f} if (existsSync(other)) readFileSync(f)"), false),
            // Read plainly somewhere else.
            (
                format!("{f} if (existsSync(f)) readFileSync(f); readFileSync(f)"),
                false,
            ),
        ] {
            let said = project.says(&source, &[], &[]);
            let expected = match optional {
                true => {
                    "note: src/config.json is read when it is there, and isn't in the program. \
                     --include=src/config.json ships it. To read one beside the executable, use \
                     dirname(process.execPath)"
                }
                false => {
                    "note: shipping 1 file the program names by path, 2 B:\n  src/config.json  2 B"
                }
            };
            assert_eq!(said, expected, "{source}");
        }
        for (file, optional) in [
            ("../config.json", true),
            ("../package.json", false),
            ("deep/config.json", false),
        ] {
            let source = format!(
                "import.meta.url; const f = join(import.meta.dirname, '{file}');\n\
                 try {{ readFileSync(f) }} catch {{ }}"
            );
            let said = project.says(&source, &[], &[]);
            assert_eq!(
                said.contains("is read when it is there"),
                optional,
                "{file}: {said}"
            );
        }
    }

    /// The program finds each file by the way it writes, so that is where they go.
    #[test]
    fn a_named_file_keeps_its_place_from_the_module() {
        let project = Project::new(&[("public/a.txt", ""), ("logo.png", "")]);
        project.write(
            "src/main.mjs",
            "serve(join(import.meta.dirname, '../public'))",
        );
        let rels = |include: &[&str]| {
            let (layout, flags) = project.layout(include, &[]);
            let files: Vec<_> = project
                .found(&["src/main.mjs"], &flags)
                .files()
                .into_iter()
                .collect();
            let entry_dir = canonicalize_for_bundler(&project.path("src"));
            let layout = layout.with(&entry_dir, &files).unwrap();
            let rels = layout
                .assets
                .into_iter()
                .map(|it| it.rel)
                .collect::<Vec<_>>();
            (layout.entry_prefix, rels.join(" "))
        };
        assert_eq!(rels(&[]), ("src".to_string(), "public/a.txt".to_string()));
        assert_eq!(
            rels(&["logo.png"]),
            ("src".to_string(), "logo.png public/a.txt".to_string())
        );
    }
}
