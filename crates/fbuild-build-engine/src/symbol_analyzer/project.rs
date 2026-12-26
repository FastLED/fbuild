//! Finds the ELF of a project directory, and the environment an ELF belongs
//! to, from `build_info.json` and the build directories (FastLED/fbuild#2660).
//!
//! `build_info.json` holds absolute paths. After a project is copied or moved
//! they name the original, so files inside the given directory come first.

use std::collections::BTreeMap;
use std::path::Path;

use fbuild_core::path::{NormalizedPath, canonicalize_existing};
use fbuild_core::{BuildProfile, FbuildError, Result};
use serde::Deserialize;

/// What the analyzer reads of one environment. PlatformIO's `aliases` lack the
/// other fields of a native `BuildInfo`, so nothing here is required.
#[derive(Debug, Default, Deserialize)]
pub struct EnvMetadata {
    #[serde(default)]
    prog_path: String,
    #[serde(default)]
    nm_path: String,
    #[serde(default)]
    cppfilt_path: String,
    #[serde(default)]
    objdump_path: String,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
}

impl EnvMetadata {
    /// The path of `nm`, `c++filt` or `objdump`.
    pub fn tool(&self, name: &str) -> Option<NormalizedPath> {
        let direct = match name {
            "nm" => self.nm_path.as_str(),
            "c++filt" => self.cppfilt_path.as_str(),
            "objdump" => self.objdump_path.as_str(),
            _ => "",
        };
        let path = match direct {
            "" => self.aliases.get(name)?.as_str(),
            path => path,
        };
        (!path.is_empty()).then(|| NormalizedPath::new(path))
    }
}

/// One `build_info.json` or `build_info_<env>.json`.
#[derive(Debug)]
pub struct BuildInfoFile {
    path: NormalizedPath,
    environments: BTreeMap<String, EnvMetadata>,
}

/// An ELF that a `prog_path` leads to.
struct Located {
    elf: NormalizedPath,
    /// It is in the directory of the `build_info.json`.
    inside: bool,
}

impl BuildInfoFile {
    pub async fn read(path: &Path) -> Result<Self> {
        let fail = |e: String| {
            FbuildError::BuildFailed(format!("cannot use build info {}: {e}", path.display()))
        };
        let bytes = fbuild_core::fs::read(path)
            .await
            .map_err(|e| fail(e.to_string()))?;
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| fail(e.to_string()))?;
        let environments = if json.get("prog_path").is_some_and(|p| p.is_string()) {
            // A single environment, without its name.
            serde_json::from_value(json).map(|only| BTreeMap::from([(String::new(), only)]))
        } else {
            serde_json::from_value(json)
        }
        .map_err(|e| fail(e.to_string()))?;
        if environments.is_empty() {
            return Err(fail("no environments".into()));
        }
        Ok(Self {
            path: NormalizedPath::new(path),
            environments,
        })
    }

    /// An error that lists what the file offers and how to choose.
    pub fn error(&self, reason: impl std::fmt::Display) -> FbuildError {
        FbuildError::BuildFailed(format!(
            "{}: {reason}\nenvironments: {}\npass -e <environment>, --build-info <file>, or --nm <tool> \
             (its siblings are used too)",
            self.path,
            self.describe()
        ))
    }

    fn describe(&self) -> String {
        let list: Vec<String> = self
            .environments
            .iter()
            .map(|(name, env)| {
                let name = if name.is_empty() { "(unnamed)" } else { name };
                match env.prog_path.as_str() {
                    "" => format!("{name} (no prog_path)"),
                    prog => format!("{name} (prog_path {prog})"),
                }
            })
            .collect();
        list.join(", ")
    }

    fn directory(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// The environment that built `elf`, and a note when that is a guess.
    pub async fn environment_of(
        &self,
        elf: &Path,
        wanted: Option<&str>,
    ) -> Result<(&EnvMetadata, Option<String>)> {
        if let Some(name) = wanted {
            return match self.environments.get(name) {
                Some(env) => Ok((env, None)),
                None => Err(self.error(format!("no environment named {name}"))),
            };
        }
        for moved in [false, true] {
            let mut matching = Vec::new();
            for env in self.environments.values() {
                if self.names_elf(env, elf, moved).await {
                    matching.push(env);
                }
            }
            match matching[..] {
                [] => {}
                [env] => return Ok((env, None)),
                _ => {
                    return Err(self.error(format!("several environments name {}", elf.display())));
                }
            }
        }
        let from_directory = elf_environment(elf);
        if let Some(env) = from_directory.and_then(|name| self.environments.get(name)) {
            return Ok((env, None));
        }
        match (from_directory, self.environments.iter().next()) {
            (None, Some((name, env))) if self.environments.len() == 1 => {
                let note = (!env.prog_path.is_empty()).then(|| {
                    format!(
                        "note: {} names {}, not {}; using the tools of its only environment, {name}",
                        self.path,
                        env.prog_path,
                        elf.display()
                    )
                });
                Ok((env, note))
            }
            _ => Err(self.error(format!("no environment matches {}", elf.display()))),
        }
    }

    /// Whether `env`'s program is `elf`: under its own path, or (`moved`) under
    /// the end of that path in this directory.
    async fn names_elf(&self, env: &EnvMetadata, elf: &Path, moved: bool) -> bool {
        if env.prog_path.is_empty() {
            return false;
        }
        let programs = if moved {
            self.moved_programs(&env.prog_path)
        } else {
            let named = Path::new(&env.prog_path);
            // As written too: a relative path may be meant from the working
            // directory, like the ELF on the command line.
            vec![
                NormalizedPath::new(named),
                NormalizedPath::new(self.directory().join(named)),
            ]
        };
        let elf_file = canonicalize_existing(elf).await.ok();
        for program in programs {
            for candidate in [program.clone(), beside(&program)] {
                if candidate == NormalizedPath::new(elf) {
                    return true;
                }
                let file = canonicalize_existing(&candidate).await.ok();
                if file.is_some() && file == elf_file {
                    return true;
                }
            }
        }
        false
    }

    /// `prog_path` in this directory, if the project was built elsewhere:
    /// `/old/project/build/uno/firmware.hex` is `build/uno/firmware.hex` here.
    /// Longest first.
    fn moved_programs(&self, prog_path: &str) -> Vec<NormalizedPath> {
        // The file may have been written on another operating system.
        let parts: Vec<&str> = prog_path
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .collect();
        let absolute = prog_path.starts_with(['/', '\\']) || prog_path.contains(':');
        let first = usize::from(!absolute);
        (first..parts.len())
            .filter(|&start| !parts[start..].contains(&".."))
            .map(|start| NormalizedPath::new(self.directory().join(parts[start..].join("/"))))
            .collect()
    }

    async fn locate_elf(&self, env: &EnvMetadata) -> Option<Located> {
        if env.prog_path.is_empty() {
            return None;
        }
        let named = existing_elf(&NormalizedPath::new(self.directory().join(&env.prog_path)));
        if let Some(elf) = &named {
            if is_inside(elf, self.directory()).await {
                return named.map(|elf| Located { elf, inside: true });
            }
        }
        let moved = self.moved_programs(&env.prog_path);
        match moved.iter().find_map(existing_elf) {
            Some(elf) => Some(Located { elf, inside: true }),
            None => named.map(|elf| Located { elf, inside: false }),
        }
    }
}

/// The ELF the linker leaves beside a flashable image (FastLED/fbuild#2614).
fn beside(program: &Path) -> NormalizedPath {
    NormalizedPath::new(program.with_extension("elf"))
}

/// The ELF behind a program path: the file itself, or the ELF beside the
/// `firmware.bin` or `.hex` that `prog_path` names (FastLED/fbuild#1144).
fn existing_elf(program: &NormalizedPath) -> Option<NormalizedPath> {
    let is_elf = program
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("elf"));
    let candidates = [
        is_elf.then(|| program.clone()),
        Some(beside(program)),
        program
            .parent()
            .map(|dir| NormalizedPath::new(dir.join("firmware.elf"))),
    ];
    candidates.into_iter().flatten().find(|path| path.is_file())
}

async fn is_inside(file: &Path, directory: &Path) -> bool {
    let directory = match directory.as_os_str().is_empty() {
        true => Path::new("."),
        false => directory,
    };
    match (
        canonicalize_existing(file).await,
        canonicalize_existing(directory).await,
    ) {
        (Ok(file), Ok(directory)) => file.relative_to(&directory).is_some(),
        _ => false,
    }
}

/// The environment a build directory is named after:
/// `build/<environment>[/<profile>]/firmware.elf`. A profile right under
/// `build` is not an environment.
fn elf_environment(elf: &Path) -> Option<&str> {
    let directory = elf.parent()?.ancestors().find(|directory| {
        directory
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "build")
    })?;
    let profiles = [BuildProfile::Release, BuildProfile::Quick].map(|p| p.as_dir_name());
    let name = directory.file_name()?.to_str()?;
    (!profiles.contains(&name)).then_some(name)
}

/// `build_info_<env>.json` files of `directory`, by name.
fn per_environment_files(directory: &Path) -> Vec<NormalizedPath> {
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| NormalizedPath::new(entry.path()))
        .filter(|path| path.is_file() && environment_in_name(path).is_some())
        .collect();
    files.sort();
    files
}

fn environment_in_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_prefix("build_info_")?
        .strip_suffix(".json")
}

fn file_for(directory: &Path, environment: &str) -> NormalizedPath {
    NormalizedPath::new(directory.join(format!("build_info_{environment}.json")))
}

/// The build info of the project `elf` was built in: the nearest file in the
/// directories above it.
pub fn find_build_info(elf: &Path, wanted: Option<&str>) -> Result<Option<NormalizedPath>> {
    for directory in elf.parent().into_iter().flat_map(Path::ancestors) {
        if let Some(environment) = wanted.or_else(|| elf_environment(elf)) {
            let file = file_for(directory, environment);
            if file.is_file() {
                return Ok(Some(file));
            }
        }
        let generic = NormalizedPath::new(directory.join("build_info.json"));
        if generic.is_file() {
            return Ok(Some(generic));
        }
        let mut files = per_environment_files(directory);
        if files.len() > 1 {
            return Err(FbuildError::BuildFailed(format!(
                "several environments were built in {}: {}\npass -e <environment> or --build-info <file>",
                directory.display(),
                names(&files)
            )));
        }
        if let Some(file) = files.pop() {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

fn names(files: &[NormalizedPath]) -> String {
    let names: Vec<_> = files
        .iter()
        .filter_map(|f| environment_in_name(f))
        .collect();
    names.join(", ")
}

/// The ELF of a project directory.
#[derive(Debug)]
pub struct ProjectElf {
    pub elf: NormalizedPath,
    /// The environment it was built for, when `build_info.json` tells.
    pub environment: Option<String>,
    /// For stderr: what was chosen when there was a choice.
    pub notes: Vec<String>,
}

struct Hit {
    environment: String,
    located: Located,
    source: NormalizedPath,
}

/// Find the ELF of the project in `directory`, for `wanted` or for the
/// environment built last. In order: `build_info.json`, the build directories
/// of fbuild and PlatformIO, any ELF in the directory, and last an ELF outside
/// the directory that `build_info.json` names.
pub async fn find_project_elf(directory: &Path, wanted: Option<&str>) -> Result<ProjectElf> {
    let mut notes = Vec::new();
    let mut read = Vec::new();
    let mut outside = Vec::new();
    let generic = NormalizedPath::new(directory.join("build_info.json"));
    let others = per_environment_files(directory);
    let stages = match wanted {
        Some(name) => [vec![file_for(directory, name)], vec![generic]],
        None => [vec![generic], others.clone()],
    };
    for (stage, files) in stages.into_iter().enumerate() {
        let mut hits = Vec::new();
        for path in files.iter().filter(|path| path.is_file()) {
            let info = match BuildInfoFile::read(path).await {
                Ok(info) => info,
                Err(e) => {
                    notes.push(format!("WARNING: {e}"));
                    continue;
                }
            };
            for (name, env) in &info.environments {
                if wanted.is_some_and(|wanted| wanted != name) {
                    continue;
                }
                if let Some(located) = info.locate_elf(env).await {
                    hits.push(Hit {
                        environment: name.clone(),
                        located,
                        source: info.path.clone(),
                    });
                }
            }
            read.push(info);
        }
        let (inside, elsewhere): (Vec<_>, Vec<_>) =
            hits.into_iter().partition(|hit| hit.located.inside);
        outside.extend(elsewhere);
        if let Some(hit) = only_choice(directory, inside)? {
            let rest: Vec<_> = others
                .iter()
                .filter(|file| environment_in_name(file) != Some(hit.environment.as_str()))
                .cloned()
                .collect();
            if stage == 0 && wanted.is_none() && !rest.is_empty() {
                notes.push(format!(
                    "note: using environment {}, built last; -e selects another: {}",
                    hit.environment,
                    names(&rest)
                ));
            }
            return Ok(hit.into_elf(notes));
        }
    }
    if let Some(elf) = elf_in_build_directories(directory, wanted, !read.is_empty(), &mut notes) {
        if let Some(hit) = outside.first() {
            notes.push(format!(
                "WARNING: {} names {}, which is outside {}; using {elf}",
                hit.source,
                hit.located.elf,
                directory.display()
            ));
        }
        return Ok(ProjectElf {
            elf,
            environment: wanted.map(str::to_string),
            notes,
        });
    }
    if let Some(hit) = only_choice(directory, outside)? {
        notes.push(format!(
            "WARNING: using {}, which is outside {}; {} names it",
            hit.located.elf,
            directory.display(),
            hit.source
        ));
        return Ok(hit.into_elf(notes));
    }
    Err(no_elf(directory, wanted, &read))
}

impl Hit {
    fn into_elf(self, notes: Vec<String>) -> ProjectElf {
        ProjectElf {
            elf: self.located.elf,
            environment: Some(self.environment).filter(|name| !name.is_empty()),
            notes,
        }
    }
}

/// The hit, if all hits are the same ELF; an error if there is a choice.
fn only_choice(directory: &Path, hits: Vec<Hit>) -> Result<Option<Hit>> {
    let same = hits
        .windows(2)
        .all(|pair| pair[0].located.elf == pair[1].located.elf);
    if same {
        return Ok(hits.into_iter().next());
    }
    let list: Vec<_> = hits
        .iter()
        .map(|hit| format!("{} ({})", hit.environment, hit.located.elf))
        .collect();
    Err(FbuildError::BuildFailed(format!(
        "several environments were built in {}: {}\npass -e <environment> or the ELF itself",
        directory.display(),
        list.join(", ")
    )))
}

fn no_elf(directory: &Path, wanted: Option<&str>, read: &[BuildInfoFile]) -> FbuildError {
    let environment = wanted.map_or_else(String::new, |name| format!(" for environment {name}"));
    let mut message = format!(
        "no ELF found{environment} under {} (looked for build_info.json's prog_path, \
         {}/{}, .pio/build, and *.elf); build the project first, or pass the ELF itself",
        directory.display(),
        fbuild_paths::FBUILD_DIR_NAME,
        fbuild_paths::BUILD_DIR_NAME
    );
    for info in read {
        message.push_str(&format!("\n{}: {}", info.path, info.describe()));
    }
    FbuildError::BuildFailed(message)
}

fn elf_in_build_directories(
    directory: &Path,
    wanted: Option<&str>,
    has_info: bool,
    notes: &mut Vec<String>,
) -> Option<NormalizedPath> {
    let fbuild = directory
        .join(fbuild_paths::FBUILD_DIR_NAME)
        .join(fbuild_paths::BUILD_DIR_NAME);
    let mut roots = vec![fbuild, directory.join(".pio/build")];
    let not_a_project = !has_info && !roots.iter().any(|root| root.exists());
    if let Some(name) = wanted {
        roots.iter_mut().for_each(|root| root.push(name));
    }
    if wanted.is_none() || not_a_project {
        roots.push(directory.to_path_buf());
    }
    roots.iter().find_map(|root| {
        let mut found = Vec::new();
        collect_elfs(root, 0, &mut found);
        let count = found.len();
        let (_, newest) = found.into_iter().max()?;
        if count > 1 {
            notes.push(format!(
                "note: {count} ELF files under {}; using the newest, {newest}",
                root.display()
            ));
        }
        Some(newest)
    })
}

/// Six levels are enough for `.fbuild/build/<env>/<profile>/firmware.elf`.
const MAX_DEPTH: usize = 6;

fn collect_elfs(
    directory: &Path,
    depth: usize,
    found: &mut Vec<(std::time::SystemTime, NormalizedPath)>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_elfs(&path, depth + 1, found);
        } else if path.extension().is_some_and(|e| e == "elf") {
            if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) {
                found.push((modified, NormalizedPath::new(path)));
            }
        }
    }
}
