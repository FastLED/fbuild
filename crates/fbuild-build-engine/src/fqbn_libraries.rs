//! Library discovery for FQBN builds (FastLED/fbuild#1298, follow-up 4h).
//!
//! A sketch is not only its own tabs: `#include <Wire.h>` names a *library*
//! the builder must find, compile, and put on the include path. Arduino's
//! builder searches, in order, the libraries bundled with the installed
//! package, the user's sketchbook `libraries/` directory, and any extra
//! libraries the caller names. This module is that search, and nothing else:
//! it returns the selected libraries, their compilable sources and their
//! include directories. Planning or running a compile stays in
//! [`crate::fqbn_compile`].
//!
//! The rules implemented are Arduino's, not invented:
//!
//! - **A header is owned by a library** that declares it in
//!   `library.properties` (`includes=Wire.h,…`), else by the library whose
//!   folder name is the header's stem (`Wire/Wire.h`), else by the one library
//!   whose tree holds a file of that name. An ambiguous match (two libraries
//!   own the name at the same precedence) is refused *by name*: silently
//!   compiling the wrong `utility/twi.h` produces a link error nobody can read.
//! - **A header the core or the board's variant provides is not a library
//!   header.** `Arduino.h`, `pins_arduino.h` and the core's own headers resolve
//!   first, exactly as Arduino's include order does, so they are never reported
//!   as unresolved.
//! - **A 1.5-format library is `src/`-rooted**: every source below `src/` is
//!   compiled and `src/` is its only include directory. A 1.0-format library
//!   has its sources at the root (plus `utility/`, which is also an include
//!   directory), and `examples/` and `extras/` are never compiled.
//! - **Transitive**: a library's own headers are scanned for further includes,
//!   so `Wire.h` including `utility/twi.h` selects `Wire` once, and a library
//!   that includes another library's header selects both.
//!
//! Headers an **entry file** includes that nothing provides are collected in
//! [`LibrarySelection::unresolved`] instead of failing the query: the compiler
//! is the authority on whether such a header is missing (`stdint.h` comes from
//! the toolchain, not from a library), and a query that refuses to report the
//! board's properties because a toolchain header is not installed yet would
//! hide the answer the caller asked for.
//!
//! A header *inside* a selected library that nothing provides is not reported:
//! a vendor library's headers guard their other-platform includes with
//! `#ifdef` (`FastLED` names every ESP32, nRF52 and STM32 header it knows), and
//! the preprocessor — not the library resolver — decides whether one is read.
//! Reporting them would bury the sketch's own missing header under hundreds of
//! unreachable ones.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

use crate::fqbn::ResolvedFqbn;
use crate::fqbn_compile::{core_dir, recipe_key_for_source, variant_dir};

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

/// Directory under the Arduino data directory that holds user libraries.
pub const LIBRARIES_DIR: &str = "libraries";
/// Directory that marks a 1.5-format library and roots its sources.
pub const SRC_DIR: &str = "src";
/// Include directory of a 1.0-format library's private headers.
pub const UTILITY_DIR: &str = "utility";
/// The metadata file that declares a library's name and headers.
pub const LIBRARY_PROPERTIES: &str = "library.properties";
/// Key in `library.properties` naming the headers the library provides.
pub const INCLUDES_KEY: &str = "includes";
/// Directories a 1.0-format library keeps but the builder must not compile.
const SKIPPED_DIRS: &[&str] = &["examples", "extras"];

/// What to search, and what is already answered by the core.
pub struct DiscoveryRequest<'a> {
    /// Directories that each hold library directories, in search order.
    pub roots: &'a [NormalizedPath],
    /// The files whose `#include` lines start the search (sketch tabs, headers).
    pub entry_files: &'a [NormalizedPath],
    /// Core and variant directories: a header found here is core-provided.
    pub core_dirs: &'a [NormalizedPath],
}

/// One library the sketch needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedLibrary {
    /// The library's identity: its directory name.
    pub name: String,
    /// The library directory.
    pub root: NormalizedPath,
    /// `-I` directories, in Arduino's order (`src/`, or the root then `utility/`).
    pub include_dirs: Vec<NormalizedPath>,
    /// Every compilable source below the include roots, sorted.
    pub sources: Vec<NormalizedPath>,
}

impl SelectedLibrary {
    /// True when the library ships nothing to compile (`header-only`).
    #[must_use]
    pub fn is_header_only(&self) -> bool {
        self.sources.is_empty()
    }
}

/// The libraries a sketch needs, plus the headers nothing provides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibrarySelection {
    /// Selected libraries, sorted by name then root.
    pub libraries: Vec<SelectedLibrary>,
    /// Headers an entry file includes that neither the core nor a library
    /// provides.
    pub unresolved: Vec<String>,
}

impl LibrarySelection {
    /// Every selected library's include directories, in selection order.
    #[must_use]
    pub fn include_dirs(&self) -> Vec<NormalizedPath> {
        self.libraries
            .iter()
            .flat_map(|library| library.include_dirs.iter().cloned())
            .collect()
    }

    /// Every selected library's compilable sources, in selection order.
    #[must_use]
    pub fn sources(&self) -> Vec<NormalizedPath> {
        self.libraries
            .iter()
            .flat_map(|library| library.sources.iter().cloned())
            .collect()
    }
}

/// Discover the libraries `request.sketch` needs — the production entry point.
///
/// Roots are the package's bundled `libraries/` first, then the data
/// directory's `libraries/`, then the caller's extra roots. A root that does not
/// exist is normal for the two defaults (a package may bundle none, a fresh data
/// directory has none) and an error for an explicitly named one.
pub fn plan_for_sketch(
    data_dir: &Path,
    resolved: &ResolvedFqbn,
    sketch: &Path,
    extra_roots: &[NormalizedPath],
) -> Result<LibrarySelection> {
    if !sketch.is_file() {
        return Err(config_error(format!(
            "FQBN `{}`: sketch {} does not exist",
            resolved.fqbn,
            sketch.display()
        )));
    }
    let sketch_dir = NormalizedPath::new(sketch.parent().ok_or_else(|| {
        config_error(format!(
            "sketch {} has no parent directory",
            sketch.display()
        ))
    })?);
    let mut roots = default_roots(data_dir, resolved);
    for root in extra_roots {
        if !root.as_path().is_dir() {
            return Err(config_error(format!(
                "FQBN `{}`: library directory {} does not exist",
                resolved.fqbn,
                root.display_slash()
            )));
        }
        roots.push(root.clone());
    }
    dedup_roots(&mut roots);
    let entries = sketch_files(&sketch_dir)?;
    let core = core_include_dirs(resolved)?;
    plan(&DiscoveryRequest {
        roots: &roots,
        entry_files: &entries,
        core_dirs: &core,
    })
}

/// The package's bundled libraries, then the data directory's.
#[must_use]
pub fn default_roots(data_dir: &Path, resolved: &ResolvedFqbn) -> Vec<NormalizedPath> {
    let bundled = resolved.package.root().join(LIBRARIES_DIR);
    let user = NormalizedPath::new(data_dir).join(LIBRARIES_DIR);
    [bundled, user]
        .into_iter()
        .filter(|root| root.as_path().is_dir())
        .collect()
}

/// The core directory and the board's variant directory, in Arduino's order.
pub fn core_include_dirs(resolved: &ResolvedFqbn) -> Result<Vec<NormalizedPath>> {
    let mut dirs = vec![core_dir(resolved)?];
    if let Some(variant) = variant_dir(resolved)? {
        dirs.push(variant);
    }
    Ok(dirs)
}

/// Every file in the sketch directory that can carry an `#include`: the tabs
/// and headers at the top level, plus `src/` recursively when a sketch keeps
/// its own sources there.
pub fn sketch_files(sketch_dir: &NormalizedPath) -> Result<Vec<NormalizedPath>> {
    let mut found = Vec::new();
    let entries = std::fs::read_dir(sketch_dir.as_path()).map_err(|error| {
        config_error(format!(
            "sketch directory {} cannot be read: {error}",
            sketch_dir.display_slash()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "sketch directory {} cannot be read: {error}",
                sketch_dir.display_slash()
            ))
        })?;
        let path = NormalizedPath::new(entry.path());
        if entry.path().is_dir() {
            if entry.file_name().to_string_lossy() == SRC_DIR {
                collect_files(&path, &mut found, &[])?;
            }
            continue;
        }
        if carries_includes(entry.path().as_path()) {
            found.push(path);
        }
    }
    found.sort_by(|left, right| left.as_path().cmp(right.as_path()));
    Ok(found)
}

/// Discover libraries from already-enumerated files — the testable half.
pub fn plan(request: &DiscoveryRequest<'_>) -> Result<LibrarySelection> {
    let catalog = Catalog::scan(request.roots)?;
    // `true` marks a header the sketch itself asked for: only those are
    // reported when nothing provides them (see the module docs).
    let mut queue: VecDeque<(String, bool)> = VecDeque::new();
    for file in request.entry_files {
        if !file.as_path().is_file() {
            return Err(config_error(format!(
                "include source {} does not exist",
                file.display_slash()
            )));
        }
        for name in includes_of(file.as_path()) {
            queue.push_back((name, true));
        }
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    let mut selected: BTreeSet<usize> = BTreeSet::new();
    while let Some((name, from_entry)) = queue.pop_front() {
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        if catalog.is_core_header(request.core_dirs, &name) {
            continue;
        }
        match catalog.owner(&name)? {
            None => {
                if from_entry {
                    unresolved.insert(name);
                }
            }
            Some(index) => {
                if selected.insert(index) {
                    for header in &catalog.libraries[index].headers {
                        for nested in includes_of(header.as_path()) {
                            queue.push_back((nested, false));
                        }
                    }
                }
            }
        }
    }
    let mut libraries: Vec<SelectedLibrary> = selected
        .into_iter()
        .map(|index| catalog.libraries[index].selected())
        .collect();
    libraries.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.root.as_path().cmp(right.root.as_path()))
    });
    Ok(LibrarySelection {
        libraries,
        unresolved: unresolved.into_iter().collect(),
    })
}

fn dedup_roots(roots: &mut Vec<NormalizedPath>) {
    let mut seen: Vec<NormalizedPath> = Vec::new();
    roots.retain(|root| {
        if seen.iter().any(|other| other.as_path() == root.as_path()) {
            return false;
        }
        seen.push(root.clone());
        true
    });
}

/// One library directory as the search sees it.
struct CatalogLibrary {
    name: String,
    root: NormalizedPath,
    /// Index of the search root this library was found under: a header two
    /// roots both provide resolves to the earlier root, as Arduino does.
    root_index: usize,
    declared: Vec<String>,
    include_dirs: Vec<NormalizedPath>,
    sources: Vec<NormalizedPath>,
    headers: Vec<NormalizedPath>,
}

impl CatalogLibrary {
    /// `None` for a directory that is not a library.
    fn scan(root: &NormalizedPath, root_index: usize) -> Result<Option<Self>> {
        let name = root
            .as_path()
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.is_empty() || name.starts_with('.') || SKIPPED_DIRS.contains(&name.as_str()) {
            return Ok(None);
        }
        let declared = declared_includes(root)?;
        let src = root.join(SRC_DIR);
        let (include_dirs, scan_roots, skip): (Vec<NormalizedPath>, Vec<NormalizedPath>, &[&str]) =
            if src.as_path().is_dir() {
                (vec![src.clone()], vec![src], &[])
            } else {
                let utility = root.join(UTILITY_DIR);
                let mut include_dirs = vec![root.clone()];
                if utility.as_path().is_dir() {
                    include_dirs.push(utility);
                }
                (include_dirs, vec![root.clone()], SKIPPED_DIRS)
            };
        let mut sources = Vec::new();
        let mut headers = Vec::new();
        for scan_root in &scan_roots {
            collect_sources(scan_root, &mut sources, skip)?;
            collect_headers(scan_root, &mut headers, skip)?;
        }
        if sources.is_empty() && headers.is_empty() {
            return Ok(None);
        }
        sources.sort_by(|left, right| left.as_path().cmp(right.as_path()));
        headers.sort_by(|left, right| left.as_path().cmp(right.as_path()));
        Ok(Some(Self {
            name,
            root: root.clone(),
            root_index,
            declared,
            include_dirs,
            sources,
            headers,
        }))
    }

    fn selected(&self) -> SelectedLibrary {
        SelectedLibrary {
            name: self.name.clone(),
            root: self.root.clone(),
            include_dirs: self.include_dirs.clone(),
            sources: self.sources.clone(),
        }
    }

    fn declares(&self, header: &str) -> bool {
        self.declared.iter().any(|declared| declared == header)
    }

    fn is_namesake(&self, header: &str) -> bool {
        let stem = Path::new(header)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        stem.eq_ignore_ascii_case(&self.name)
    }

    fn holds(&self, header: &str) -> bool {
        let wanted = Path::new(header)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        self.headers.iter().any(|path| {
            path.as_path()
                .file_name()
                .is_some_and(|name| name.to_string_lossy() == wanted)
        })
    }
}

struct Catalog {
    libraries: Vec<CatalogLibrary>,
}

impl Catalog {
    fn scan(roots: &[NormalizedPath]) -> Result<Self> {
        let mut libraries = Vec::new();
        for (root_index, root) in roots.iter().enumerate() {
            if !root.as_path().is_dir() {
                continue;
            }
            for path in sorted_entries(root)? {
                if !path.as_path().is_dir() {
                    continue;
                }
                if let Some(library) = CatalogLibrary::scan(&path, root_index)? {
                    libraries.push(library);
                }
            }
        }
        Ok(Self { libraries })
    }

    fn is_core_header(&self, core_dirs: &[NormalizedPath], header: &str) -> bool {
        core_dirs
            .iter()
            .any(|dir| dir.join(header).as_path().is_file())
    }

    /// The library that owns `header`, or `None`, or an error when two own it.
    fn owner(&self, header: &str) -> Result<Option<usize>> {
        for rule in [
            CatalogLibrary::declares,
            CatalogLibrary::is_namesake,
            CatalogLibrary::holds,
        ] {
            let matches: Vec<usize> = self
                .libraries
                .iter()
                .enumerate()
                .filter(|(_, library)| rule(library, header))
                .map(|(index, _)| index)
                .collect();
            if matches.is_empty() {
                continue;
            }
            // The earliest search root wins, exactly as Arduino's `-I` order
            // does; only two libraries inside the SAME root are ambiguous.
            let first_root = matches
                .iter()
                .map(|index| self.libraries[*index].root_index)
                .min()
                .expect("matches is not empty");
            let matches: Vec<usize> = matches
                .into_iter()
                .filter(|index| self.libraries[*index].root_index == first_root)
                .collect();
            match matches.as_slice() {
                [only] => return Ok(Some(*only)),
                many => {
                    let names: Vec<String> = many
                        .iter()
                        .map(|index| {
                            format!(
                                "{} ({})",
                                self.libraries[*index].name,
                                self.libraries[*index].root.display_slash()
                            )
                        })
                        .collect();
                    return Err(config_error(format!(
                        "header `{header}` is provided by more than one library: {}; \
                         remove or rename one of them, because compiling the wrong one \
                         is not visible until the link",
                        names.join(", ")
                    )));
                }
            }
        }
        Ok(None)
    }
}

fn sorted_entries(dir: &NormalizedPath) -> Result<Vec<NormalizedPath>> {
    let entries = std::fs::read_dir(dir.as_path()).map_err(|error| {
        config_error(format!(
            "library directory {} cannot be read: {error}",
            dir.display_slash()
        ))
    })?;
    let mut paths: Vec<NormalizedPath> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            config_error(format!(
                "library directory {} cannot be read: {error}",
                dir.display_slash()
            ))
        })?;
        paths.push(NormalizedPath::new(entry.path()));
    }
    paths.sort_by(|left, right| left.as_path().cmp(right.as_path()));
    Ok(paths)
}

/// A library directory's declared headers: `includes=a.h,b.h` in
/// `library.properties`, or nothing when the file or the key is absent.
fn declared_includes(root: &NormalizedPath) -> Result<Vec<String>> {
    let properties = root.join(LIBRARY_PROPERTIES);
    let text = match std::fs::read_to_string(properties.as_path()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(config_error(format!(
                "library metadata {} cannot be read: {error}",
                properties.display_slash()
            )));
        }
    };
    Ok(text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == INCLUDES_KEY).then(|| {
                value
                    .split(',')
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .collect::<Vec<String>>()
            })
        })
        .next()
        .unwrap_or_default())
}

/// Whether a file can carry an include directive: a sketch tab or a header.
fn carries_includes(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            matches!(
                extension,
                "ino" | "h" | "hh" | "hpp" | "hxx" | "c" | "cpp" | "cc" | "cxx" | "S"
            )
        })
}

fn collect_sources(
    dir: &NormalizedPath,
    found: &mut Vec<NormalizedPath>,
    skip: &[&str],
) -> Result<()> {
    collect_files_into(dir, found, skip, &|path| {
        recipe_key_for_source(path.as_path()).is_ok()
    })
}

fn collect_headers(
    dir: &NormalizedPath,
    found: &mut Vec<NormalizedPath>,
    skip: &[&str],
) -> Result<()> {
    collect_files_into(dir, found, skip, &|path| {
        path.as_path()
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|extension| matches!(extension, "h" | "hh" | "hpp" | "hxx" | "inc"))
    })
}

fn collect_files(
    dir: &NormalizedPath,
    found: &mut Vec<NormalizedPath>,
    skip: &[&str],
) -> Result<()> {
    collect_files_into(dir, found, skip, &|_| true)
}

fn collect_files_into(
    dir: &NormalizedPath,
    found: &mut Vec<NormalizedPath>,
    skip: &[&str],
    accept: &dyn Fn(&NormalizedPath) -> bool,
) -> Result<()> {
    for path in sorted_entries(dir)? {
        if path.as_path().is_dir() {
            let name = path
                .as_path()
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.starts_with('.') || skip.contains(&name.as_str()) {
                continue;
            }
            collect_files_into(&path, found, skip, accept)?;
        } else if accept(&path) {
            found.push(path);
        }
    }
    Ok(())
}

/// The `#include` names in a file, in source order, both `<…>` and `"…"` forms.
///
/// A directive is read from its `#` to the end of the line: `# include <x.h>`
/// and `#include "x.h" // comment` both parse, and a name that is empty or
/// absolute is dropped (it cannot name a library header).
fn includes_of(file: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(file) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    text.lines().filter_map(include_name).collect()
}

fn include_name(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix('#')?.trim_start();
    let rest = rest.strip_prefix("include")?;

    let (opening, closing) = match rest.trim_start().chars().next()? {
        '<' => ('<', '>'),
        '"' => ('"', '"'),
        _ => return None,
    };
    let rest = rest.trim_start().strip_prefix(opening)?;
    let (name, _) = rest.split_once(closing)?;
    let name = name.trim();
    // `/x.h` is rooted on every host, but Windows' `is_absolute` wants a drive.
    if name.is_empty() || name.starts_with(['/', '\\']) || Path::new(name).is_absolute() {
        return None;
    }
    Some(name.to_string())
}

#[cfg(test)]
#[path = "fqbn_libraries_tests.rs"]
mod tests;
