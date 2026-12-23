//! A workspace yaml read as the settings it stands for.
//!
//! pnpm 12 can keep settings in other files (`include`), and gives some a
//! second shape (`catalog: { entries, unused }`, `permissions`). A reader gets
//! one mapping of the older settings, which is all the rest of the code knows,
//! and a writer's change goes back to the file and the shape it came from.
//!
//! Sources: pnpm's `crates/workspace/src/include/`, `map_settings.rs` and
//! `crates/config/src/workspace_yaml/permissions/`.

use super::config::{Stamp, stamp_file};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use yaml_serde::{Mapping, Value};

/// A word from each of the shapes [`fold`] and [`Document::read`] look for. A
/// file with none of them already reads as its settings.
const MARKS: [&str; 5] = ["include", "entries", "rules", "path", "permissions"];

/// The pnpm release that began to read each shape. An older one refuses or
/// passes over it, so acting on it there would run builds that pnpm does not.
type Release = (u64, u64, u64);
const PERMISSIONS: Release = (12, 11, 0);
const INCLUDE: Release = (12, 15, 0);
const GROUPS: Release = (12, 24, 0);
const PATCH_DETAILS: Release = (12, 30, 0);

fn reads(shape: Release) -> bool {
    aube_util::engine_context().pnpm_reaches(shape)
}

/// Whether the project's pnpm reads any of them.
fn enabled() -> bool {
    reads(PERMISSIONS)
}

/// Settings that can hold their packages one level down, beside a policy for
/// the ones nothing uses, and the key that level has.
const SECTIONS: [(&str, &str, Release); 4] = [
    ("catalog", "entries", GROUPS),
    ("overrides", "rules", GROUPS),
    ("patchedDependencies", "rules", PATCH_DETAILS),
    ("permissions", "rules", GROUPS),
];

/// Settings that are one path, or a list of them.
const PATHS: [&str; 15] = [
    "cacheDir",
    "globalBinDir",
    "globalDir",
    "globalPnpmfile",
    "globalVirtualStoreDir",
    "lockfileDir",
    "modulesDir",
    "npmrcAuthFile",
    "onlyBuiltDependenciesFile",
    "patchedDependencies",
    "patchesDir",
    "pnpmfile",
    "stateDir",
    "storeDir",
    "virtualStoreDir",
];

pub(super) struct Document {
    /// The workspace yaml, then the files it includes.
    files: Vec<File>,
}

pub(super) struct File {
    pub(super) path: PathBuf,
    /// `None` for a file that is missing or blank.
    pub(super) source: Option<String>,
    /// The settings as written.
    pub(super) written: Mapping,
    /// The same with YAML's merge keys (`<<`) applied, so none hides a setting.
    merged: Mapping,
    /// The slots (see [`slot`]) `include` gives this file, whether it sets them
    /// or not. `None` where it may set any.
    listed: Option<Vec<String>>,
    stamp: Option<Stamp>,
}

impl File {
    fn read(path: PathBuf, listed: Option<Vec<String>>) -> Result<Self, crate::Error> {
        // Taken before the read, so a write in between is seen next time.
        let stamp = stamp_file(&path);
        let source =
            std::fs::read_to_string(&path).map_err(|e| crate::Error::Io(path.clone(), e))?;
        Self::parse(path, source, listed, stamp)
    }

    fn parse(
        path: PathBuf,
        source: String,
        listed: Option<Vec<String>>,
        stamp: Option<Stamp>,
    ) -> Result<Self, crate::Error> {
        let source = Some(source).filter(|source| !source.trim().is_empty());
        let written = match &source {
            Some(source) => match crate::parse_yaml(&path, source.clone())? {
                Value::Mapping(settings) => settings,
                // A file holding only comments.
                Value::Null => Mapping::new(),
                _ => {
                    return Err(crate::Error::YamlParse(
                        path,
                        "top-level yaml must be a mapping".to_string(),
                    ));
                }
            },
            None => Mapping::new(),
        };
        let mut merged = Value::Mapping(written.clone());
        if enabled() {
            merged
                .apply_merge()
                .map_err(|e| crate::Error::YamlParse(path.clone(), e.to_string()))?;
        }
        Ok(Self {
            merged: merged.as_mapping().cloned().unwrap_or_default(),
            path,
            source,
            written,
            listed,
            stamp,
        })
    }

    /// The directory this file's relative paths count from.
    fn dir(&self) -> PathBuf {
        let path = std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone());
        normalize(path.parent().unwrap_or(&path))
    }

    fn sets(&self, slot: &str) -> bool {
        slots(&self.merged).iter().any(|set| set == slot)
    }

    fn lists(&self, slot: &str) -> bool {
        self.listed
            .iter()
            .flatten()
            .any(|listed| listed == slot || listed == "catalogs" && slot.starts_with("catalogs."))
    }

    fn error(&self, says: String) -> crate::Error {
        crate::Error::YamlParse(self.path.clone(), says)
    }
}

impl Document {
    /// The workspace yaml at `path`, empty when there is none, with the files
    /// it includes.
    pub(super) fn read(path: &Path) -> Result<Self, crate::Error> {
        let root = if path.exists() {
            File::read(path.to_path_buf(), None)?
        } else {
            File::parse(path.to_path_buf(), String::new(), None, None)?
        };
        let invalid = || {
            crate::Error::YamlParse(
                path.to_path_buf(),
                "`include` must map each file to `'*'` or a list of the settings it holds"
                    .to_string(),
            )
        };
        let include = root.merged.get("include").filter(|_| reads(INCLUDE));
        let include = match include.cloned().unwrap_or(Value::Null) {
            Value::Mapping(include) => include,
            Value::Null => Mapping::new(),
            _ => return Err(invalid()),
        };
        let mut files = vec![root];
        for (file, listed) in &include {
            let Some(file) = file.as_str().filter(|file| !is_package(file)) else {
                continue;
            };
            let listed = match listed {
                Value::String(any) if any == "*" => None,
                Value::Sequence(settings) => Some(
                    settings
                        .iter()
                        .map(|setting| setting.as_str().map(slot).ok_or_else(invalid))
                        .collect::<Result<_, _>>()?,
                ),
                _ => return Err(invalid()),
            };
            let dir = path.parent().unwrap_or(Path::new(""));
            files.push(File::read(dir.join(file), listed)?);
        }
        Ok(Self { files })
    }

    /// The document at `path`, whose text is `source`, unless it already reads
    /// as its settings.
    pub(super) fn in_new_shapes(path: &Path, source: &str) -> Result<Option<Self>, crate::Error> {
        if !MARKS.iter().any(|mark| source.contains(mark)) {
            return Ok(None);
        }
        let document = Self::read(path)?;
        let plain = document.files.len() == 1 && document.settings()? == document.files[0].written;
        Ok((!plain).then_some(document))
    }

    /// The files this one includes, as they were when read.
    pub(super) fn included(&self) -> impl Iterator<Item = &Stamp> {
        self.files[1..]
            .iter()
            .filter_map(|file| file.stamp.as_ref())
    }

    /// Every file's settings together. A relative path counts from the
    /// workspace root, whichever file it is in.
    pub(super) fn settings(&self) -> Result<Mapping, crate::Error> {
        self.check_owners()?;
        let root = self.files[0].dir();
        let mut all = Mapping::new();
        for file in &self.files {
            let dir = file.dir();
            check_permissions(file)?;
            for (key, mut value) in fold(file.merged.clone()) {
                rebase(key.as_str().unwrap_or_default(), &mut value, &dir, &root);
                match (all.get_mut(&key), value) {
                    // The one setting files share, a catalog each.
                    (Some(Value::Mapping(catalogs)), Value::Mapping(more))
                        if key.as_str() == Some("catalogs") =>
                    {
                        catalogs.extend(more);
                    }
                    (_, value) => {
                        all.insert(key, value);
                    }
                }
            }
        }
        Ok(all)
    }

    /// pnpm's rules for which file sets what: a file sets only what `include`
    /// lists for it, where it lists anything, and no other file does, nor is
    /// listed for it. Without them a file listed for its catalog could allow a
    /// build.
    fn check_owners(&self) -> Result<(), crate::Error> {
        let mut set_in: BTreeMap<String, usize> = BTreeMap::new();
        for (at, file) in self.files.iter().enumerate() {
            let listed = file.listed.iter().flatten().cloned();
            for slot in slots(&file.merged).into_iter().chain(listed) {
                let meant_for = (self.files.iter().enumerate())
                    .find(|(other, file)| *other != at && file.lists(&slot));
                if file.listed.is_some() && !file.lists(&slot) {
                    return Err(file.error(format!(
                        "`include` does not list `{slot}` among the settings of this file"
                    )));
                }
                if let Some((_, other)) = meant_for {
                    let other = other.path.display();
                    return Err(file.error(format!("`include` gives `{slot}` to {other}")));
                }
                let first = *set_in.entry(slot.clone()).or_insert(at);
                if first != at {
                    let other = self.files[first].path.display();
                    return Err(file.error(format!("`{slot}` is already set in {other}")));
                }
            }
        }
        Ok(())
    }

    /// The files that change when [`Self::settings`], which gave `before`,
    /// become `after`, each with what it then holds.
    pub(super) fn changes(&self, before: &Mapping, after: &Mapping) -> Vec<(&File, Mapping)> {
        let root = self.files[0].dir();
        let mut new: Vec<Mapping> = self.files.iter().map(|f| f.written.clone()).collect();
        for key in changed(Some(before), Some(after)) {
            let setting = key.as_str().unwrap_or_default();
            let value = after.get(key);
            if setting == "catalogs" && self.files.len() > 1 {
                let was = before.get(key).and_then(Value::as_mapping);
                let is = value.and_then(Value::as_mapping);
                for name in changed(was, is) {
                    let at = self.owner(&format!("catalogs.{}", name.as_str().unwrap_or_default()));
                    let mut catalog = is.and_then(|is| is.get(name)).cloned();
                    if let Some(catalog) = &mut catalog {
                        rebase("catalog", catalog, &root, &self.files[at].dir());
                    }
                    let mut held = match new[at].get(key) {
                        Some(Value::Mapping(held)) => held.clone(),
                        _ => Mapping::new(),
                    };
                    set(&mut held, name, catalog);
                    let held = (!held.is_empty()).then_some(Value::Mapping(held));
                    set(&mut new[at], key, held);
                }
                continue;
            }
            let at = self.owner(&slot(setting));
            if setting == "allowBuilds" && new[at].contains_key("permissions") && enabled() {
                let was = before.get(key).and_then(Value::as_mapping);
                unfold_builds(&mut new[at], was, value.and_then(Value::as_mapping));
                continue;
            }
            let mut value = value.cloned();
            if let Some(value) = &mut value {
                rebase(setting, value, &root, &self.files[at].dir());
            }
            unfold(&mut new[at], key, value);
        }
        self.files
            .iter()
            .zip(new)
            .filter(|(file, new)| file.written != *new)
            .collect()
    }

    /// The file a change to `slot` goes to: the one that sets it, else the one
    /// it is meant for, else the workspace yaml.
    fn owner(&self, slot: &str) -> usize {
        let position = |has: &dyn Fn(&File) -> bool| self.files.iter().position(has);
        position(&|file| file.sets(slot))
            .or_else(|| position(&|file| file.lists(slot)))
            .unwrap_or(0)
    }
}

/// Whether an entry of `include` names a config dependency, which only pnpm
/// installs.
fn is_package(source: &str) -> bool {
    !source.starts_with("./") && !source.starts_with("../")
}

/// What a setting, or a name in a list of `include`, stands for: pnpm's one
/// name for it, or `catalogs.<name>` for one catalog.
fn slot(name: &str) -> String {
    match name {
        "catalog" => "catalogs.default",
        "catalog.mode" => "catalogMode",
        "catalog.defaultSaveTarget" => "saveCatalogName",
        "catalog.unused" | "cleanupUnusedCatalogs" => "catalogPrune",
        "permissions" => "allowBuilds",
        "allowUnusedPatches" => "patchedDependencies.unused",
        "warnUnusedOverrides" => "overrides.unused",
        "auditConfig" | "auditLevel" => "audit",
        "updateConfig" => "update",
        "namedRegistries" => "registries",
        "enableGlobalVirtualStore" => "virtualStoreType",
        "nodeExperimentalPackageMap" | "nodePackageMapType" => "nodePackageMap",
        "noproxy" => "noProxy",
        "proxy" => "httpsProxy",
        "maxsockets" => "maxSockets",
        name => name,
    }
    .to_string()
}

/// Everything `settings` sets, each as its [`slot`].
fn slots(settings: &Mapping) -> Vec<String> {
    let mut slots = Vec::new();
    for (key, value) in settings {
        let setting = key.as_str().unwrap_or_default();
        match setting {
            "$schema" => {}
            "catalogs" => {
                let names = value.as_mapping().into_iter().flat_map(Mapping::keys);
                slots.extend(names.filter_map(|name| Some(format!("catalogs.{}", name.as_str()?))));
            }
            _ => slots.push(slot(setting)),
        }
        if level(settings, setting).is_some() {
            let options = ["unused", "mode", "defaultSaveTarget"];
            let options = options.iter().filter(|option| value.get(option).is_some());
            slots.extend(options.map(|option| slot(&format!("{setting}.{option}"))));
        }
    }
    slots
}

/// The keys whose values differ.
fn changed<'a>(before: Option<&'a Mapping>, after: Option<&'a Mapping>) -> Vec<&'a Value> {
    let get = |map: Option<&'a Mapping>, key: &Value| map.and_then(|map| map.get(key));
    let added = (after.into_iter())
        .flat_map(Mapping::keys)
        .filter(|key| get(before, key).is_none());
    (before.into_iter())
        .flat_map(Mapping::keys)
        .chain(added)
        .filter(|key| get(before, key) != get(after, key))
        .collect()
}

fn set(map: &mut Mapping, key: &Value, value: Option<Value>) {
    match value {
        Some(value) => {
            map.insert(key.clone(), value);
        }
        None => {
            map.shift_remove(key);
        }
    }
}

fn text(text: &str) -> Value {
    Value::String(text.to_string())
}

/// The key `setting` has its packages under, when they sit one level down.
fn level(settings: &Mapping, setting: &str) -> Option<&'static str> {
    let (_, field, since) = SECTIONS.iter().find(|(name, ..)| *name == setting)?;
    let section = settings.get(setting)?.as_mapping()?;
    let packages = section.get(*field)?.as_mapping()?;
    // Here `rules` can also be a package, with permissions of its own.
    let is_section = setting != "permissions"
        || packages.values().all(Value::is_mapping)
            && section.keys().all(|key| key == "rules" || key == "unused");
    (is_section && reads(*since)).then_some(*field)
}

/// The packages of `setting`, whichever shape it is in.
fn packages<'a>(settings: &'a mut Mapping, setting: &str) -> Option<&'a mut Mapping> {
    let level = level(settings, setting);
    let value = settings.get_mut(setting)?;
    match level {
        Some(field) => value.get_mut(field)?.as_mapping_mut(),
        None => value.as_mapping_mut(),
    }
}

/// pnpm 12's shapes as the settings they stand for.
fn fold(mut settings: Mapping) -> Mapping {
    if !enabled() {
        return settings;
    }
    for (setting, ..) in SECTIONS {
        if level(&settings, setting).is_none() {
            continue;
        }
        let packages = packages(&mut settings, setting).map(std::mem::take);
        let packages = Value::Mapping(packages.unwrap_or_default());
        let policy = settings.insert(text(setting), packages);
        let policy = |field: &str| policy.as_ref().and_then(|section| section.get(field));
        let unused = policy("unused").and_then(Value::as_str);
        match (setting, unused) {
            ("catalog", unused) => {
                if let Some(mode) = policy("mode") {
                    settings.insert(text("catalogMode"), mode.clone());
                }
                if let Some(target) = policy("defaultSaveTarget") {
                    settings.insert(text("saveCatalogName"), target.clone());
                }
                if let Some(unused) = unused {
                    settings.insert(text("catalogPrune"), Value::Bool(unused == "prune"));
                }
            }
            ("patchedDependencies", Some(unused)) => {
                settings.insert(text("allowUnusedPatches"), Value::Bool(unused != "error"));
            }
            // For `unenforced_settings`: no older setting says it of both.
            ("overrides" | "permissions", Some("warn")) => {
                settings.insert(text(&format!("{setting}.unused")), text("warn"));
            }
            _ => {}
        }
    }
    if let Some(Value::Mapping(patches)) = settings.get_mut("patchedDependencies")
        && reads(PATCH_DETAILS)
    {
        for (_, patch) in patches.iter_mut() {
            if let Some(path) = patch.get("path").cloned() {
                *patch = path;
            }
        }
    }
    let builds: Vec<(Value, Value)> = settings
        .get("permissions")
        .and_then(Value::as_mapping)
        .into_iter()
        .flatten()
        // `allowBuilds` takes a pattern, which pnpm reads as a name here.
        .filter(|(package, _)| !is_pattern(package))
        .filter_map(|(package, allowed)| Some((package.clone(), allowed.get("build")?.clone())))
        // Text is a decision nobody has made yet.
        .filter(|(_, build)| build.is_bool())
        .collect();
    if !builds.is_empty() {
        let allowed = settings
            .entry(text("allowBuilds"))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if allowed.is_null() {
            *allowed = Value::Mapping(Mapping::new());
        }
        if let Value::Mapping(allowed) = allowed {
            allowed.extend(builds);
        }
    }
    settings
}

fn is_pattern(package: &Value) -> bool {
    package
        .as_str()
        .is_some_and(|package| package.contains('*'))
}

/// An error for a `permissions` that pnpm refuses as well: passing over an
/// entry could run a script the project meant to deny.
fn check_permissions(file: &File) -> Result<(), crate::Error> {
    let Some(permissions) = file.merged.get("permissions").filter(|_| enabled()) else {
        return Ok(());
    };
    let decided = |allowed: &Value| match allowed.get("build") {
        Some(build) => build.is_bool() || build.is_string(),
        None => allowed.is_mapping(),
    };
    let section = level(&file.merged, "permissions");
    let packages = section.map_or(Some(permissions), |field| permissions.get(field));
    let valid = match packages {
        Some(Value::Mapping(packages)) => packages.values().all(decided),
        packages => packages.is_none_or(Value::is_null),
    };
    if !valid {
        return Err(file.error(
            "`permissions` must map each package to what it may do, such as `build: true`"
                .to_string(),
        ));
    }
    let rules = permissions.get("rules").and_then(Value::as_mapping);
    let split = |rules: &Mapping| !rules.is_empty() && rules.values().all(Value::is_mapping);
    if section.is_none() && rules.is_some_and(split) && reads(GROUPS) {
        return Err(file.error("`permissions.rules` must hold every package".to_string()));
    }
    Ok(())
}

/// What `settings`, a workspace yaml, says to no effect in the shapes pnpm 12
/// added. Some of it is meant to restrict a package, so each is worth a warning.
pub fn unenforced_settings(settings: &BTreeMap<String, Value>) -> Vec<String> {
    let mut unenforced = Vec::new();
    for (setting, since) in [("permissions", PERMISSIONS), ("include", INCLUDE)] {
        if settings.contains_key(setting) && !reads(since) {
            let (major, minor, _) = since;
            unenforced.push(format!(
                "`{setting}` is not read; it needs pnpm {major}.{minor}, and the project declares an older one"
            ));
        }
    }
    let packages = settings.get("permissions").filter(|_| enabled());
    for (package, allowed) in packages.and_then(Value::as_mapping).into_iter().flatten() {
        let name = package.as_str().unwrap_or_default();
        for what in allowed.as_mapping().into_iter().flat_map(Mapping::keys) {
            match what.as_str().unwrap_or_default() {
                // Nothing here gives a coding agent the skills packages ship.
                "skills" => {}
                "build" if !is_pattern(package) => {}
                "build" => unenforced.push(format!(
                    "`permissions` takes package names, so `{name}` matches no package"
                )),
                what => unenforced.push(format!(
                    "`permissions['{name}'].{what}` is not enforced; only `build` is"
                )),
            }
        }
    }
    for policy in ["overrides.unused", "permissions.unused"] {
        if settings.contains_key(policy) {
            unenforced.push(format!(
                "`{policy}: warn` is not enforced; an entry that matches no dependency gets no warning"
            ));
        }
    }
    let sources = settings.get("include").filter(|_| reads(INCLUDE));
    let sources = sources.and_then(Value::as_mapping);
    let sources = sources.into_iter().flat_map(Mapping::keys);
    unenforced.extend(
        sources
            .filter_map(Value::as_str)
            .filter(|source| is_package(source))
            .map(|source| {
                format!("the settings `include` takes from the package `{source}` are not read")
            }),
    );
    unenforced
}

/// Give `key` a new value in the shape `settings` has it in, undoing [`fold`].
fn unfold(settings: &mut Mapping, key: &Value, mut value: Option<Value>) {
    if !enabled() {
        return set(settings, key, value);
    }
    let setting = key.as_str().unwrap_or_default();
    let level = level(settings, setting);
    if setting == "patchedDependencies"
        && let Some(patches) = value.as_mut().and_then(Value::as_mapping_mut)
    {
        let written = packages(settings, setting).cloned().unwrap_or_default();
        for (package, patch) in patches.iter_mut() {
            if let Some(Value::Mapping(detailed)) = written.get(package)
                && patch.is_string()
            {
                let mut detailed = detailed.clone();
                detailed.insert(text("path"), patch.clone());
                *patch = Value::Mapping(detailed);
            }
        }
    }
    match packages(settings, setting) {
        Some(packages) if level.is_some() => {
            *packages = match value {
                Some(Value::Mapping(value)) => value,
                _ => Mapping::new(),
            };
        }
        _ => set(settings, key, value),
    }
}

/// Give each package whose build decision changed its new one in `permissions`,
/// which outranks `allowBuilds`, and there alone, as pnpm does. The builds
/// nobody has decided on and the patterns stay: [`fold`] leaves them out.
fn unfold_builds(settings: &mut Mapping, was: Option<&Mapping>, is: Option<&Mapping>) {
    let mut allowed = match settings.get("allowBuilds") {
        Some(Value::Mapping(allowed)) => allowed.clone(),
        _ => Mapping::new(),
    };
    for package in changed(was, is) {
        let mut build = is.and_then(|is| is.get(package)).cloned();
        if !is_pattern(package)
            && let Some(permissions) = packages(settings, "permissions")
        {
            match (permissions.get_mut(package), build.take()) {
                (Some(Value::Mapping(allowed)), build) => set(allowed, &text("build"), build),
                (_, Some(build)) => {
                    let allowed = Mapping::from_iter([(text("build"), build)]);
                    permissions.insert(package.clone(), Value::Mapping(allowed));
                }
                (_, None) => {}
            }
        }
        set(&mut allowed, package, build);
    }
    let allowed = (!allowed.is_empty()).then_some(Value::Mapping(allowed));
    set(settings, &text("allowBuilds"), allowed);
}

/// Rewrite the relative paths in `value`, the value of `setting`, to count
/// from `to` instead of `from`.
fn rebase(setting: &str, value: &mut Value, from: &Path, to: &Path) {
    if from == to {
        return;
    }
    let path = |value: &str| relative(value, from, to);
    let spec = |value: &str| {
        let dotted = |path: &str| {
            let mut parts = path.split('/');
            matches!(parts.next(), Some("." | ".."))
        };
        for protocol in ["file:", "link:"] {
            if let Some(tail) = value.strip_prefix(protocol) {
                return Some(format!("{protocol}{}", path(tail)?));
            }
        }
        let tail = value.strip_prefix("workspace:").unwrap_or(value);
        let protocol = &value[..value.len() - tail.len()];
        let moved = path(tail).filter(|_| dotted(tail))?;
        // Without the dot it would read as a version.
        let dot = if dotted(&moved) { "" } else { "./" };
        Some(format!("{protocol}{dot}{moved}"))
    };
    match setting {
        "catalog" | "overrides" => each(value, &spec),
        "catalogs" => {
            for (_, catalog) in value.as_mapping_mut().into_iter().flatten() {
                each(catalog, &spec);
            }
        }
        "packages" => each(value, &|glob| match glob.strip_prefix('!') {
            Some(glob) => Some(format!("!{}", path(glob)?)),
            None => path(glob),
        }),
        // A bare name is looked up on `PATH`, so a path must not become one.
        "scriptShell" => each(value, &|shell| {
            let moved = path(shell).filter(|_| shell.contains(['/', '\\']))?;
            let dot = if moved.contains('/') { "" } else { "./" };
            Some(format!("{dot}{moved}"))
        }),
        _ if PATHS.contains(&setting) => each(value, &path),
        _ => {}
    }
}

/// Rewrite a text, or every text in a list or a mapping's values.
fn each(value: &mut Value, rewrite: &dyn Fn(&str) -> Option<String>) {
    match value {
        Value::String(text) => {
            if let Some(new) = rewrite(text) {
                *text = new;
            }
        }
        Value::Sequence(items) => items.iter_mut().for_each(|item| each(item, rewrite)),
        Value::Mapping(map) => map.values_mut().for_each(|item| each(item, rewrite)),
        _ => {}
    }
}

/// `path`, which counts from `from`, counted from `to`. `None` when it doesn't
/// count from anywhere: absolute, in the home directory, or in a variable.
fn relative(path: &str, from: &Path, to: &Path) -> Option<String> {
    let drive = path.as_bytes().get(1) == Some(&b':');
    if path.is_empty() || path.starts_with(['/', '\\', '~', '$']) || drive {
        return None;
    }
    let target = normalize(&from.join(path));
    let target: Vec<Component> = target.components().collect();
    let to: Vec<Component> = to.components().collect();
    let shared = target.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = vec!["..".to_string(); to.len() - shared];
    out.extend(
        target[shared..]
            .iter()
            .map(|part| part.as_os_str().to_string_lossy().into_owned()),
    );
    let out = match out.join("/") {
        out if out.is_empty() => ".".to_string(),
        out => out,
    };
    Some(if path.starts_with("./") && !out.starts_with("../") {
        format!("./{out}")
    } else {
        out
    })
}

/// `path` without its `.` and `..`, read from the text alone.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests;
