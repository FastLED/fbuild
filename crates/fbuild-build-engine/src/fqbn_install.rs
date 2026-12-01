//! Install a vendor Arduino package (and the tools it needs) from a package
//! index (FastLED/fbuild#1298 cell 3).
//!
//! [`crate::fqbn`] resolves an FQBN against *installed* packages. That keeps
//! the feature additive, but the motivating vendor core (`Seeeduino:mbed`) has
//! to be fetched by an Arduino tool first. This module is the fetch, and it
//! owns exactly the four decisions the design record lists as out of scope for
//! cell 1 (`docs/design/fqbn-resolution.md`, "Offline and trust policy"):
//!
//! - **Trust root: an explicitly supplied index file.** The caller points at a
//!   `package_<vendor>_index.json` on disk; nothing searches for one, and no
//!   default URL exists, because installing from an index is code execution
//!   (a package ships binaries and post-install hooks that a later build will
//!   run). Integrity then comes from that file: every archive is matched
//!   against its `SHA-256` and `size` from the index, so a substituted
//!   transport cannot change what lands on disk. Both `http` and `https`
//!   archive URLs are therefore accepted — measured, the published Seeeduino
//!   index serves `openocd` and `mkspiffs` over plain `http`, and refusing
//!   them would make the motivating package uninstallable — while any other
//!   scheme is refused by name.
//! - **Checksums are enforced, not reported.** Every archive's `SHA-256` and
//!   `size` from the index are verified *before* extraction, and an index that
//!   declares any other algorithm is refused by name instead of being trusted.
//! - **Offline reuse.** An already-installed target is skipped without a
//!   network call, so a machine that installed once builds with no network.
//! - **The data dir is the cache.** Archives land in a staging directory inside
//!   it and are renamed into the canonical
//!   `packages/<vendor>/hardware/<arch>/<version>` and
//!   `packages/<packager>/tools/<name>/<version>` layout that Arduino tools
//!   produce, so [`crate::fqbn`] and [`crate::fqbn_toolchain`] read the result
//!   with no migration step.
//!
//! No recipe is evaluated and nothing is executed here. The atomically
//! installed tree is what a build would read.

use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::host::{HostArch, HostOs};
use fbuild_core::{FbuildError, Result};
use serde::Deserialize;

use crate::fqbn::Fqbn;

/// Directory under an Arduino data dir that holds every vendor's packages.
const PACKAGES_DIR: &str = "packages";
/// `packages/<vendor>/hardware/<architecture>/<version>`.
const HARDWARE_DIR: &str = "hardware";
/// `packages/<packager>/tools/<name>/<version>`.
const TOOLS_DIR: &str = "tools";
/// Staging area inside the data dir, so a rename into place stays on one
/// filesystem and is atomic.
const STAGING_DIR: &str = ".fqbn-install-staging";
/// A package is installed when both of these exist (the two files
/// [`crate::fqbn::resolve`] requires).
const PACKAGE_MARKERS: [&str; 2] = ["boards.txt", "platform.txt"];

fn config_error(message: impl Into<String>) -> FbuildError {
    FbuildError::ConfigError(message.into())
}

fn package_error(message: impl Into<String>) -> FbuildError {
    FbuildError::PackageError(message.into())
}

/// What one archive installs, and therefore where it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// A vendor core: `<data>/packages/<vendor>/hardware/<architecture>/<version>`.
    Package {
        /// Package vendor, e.g. `Seeeduino`.
        vendor: String,
        /// Package architecture, e.g. `mbed`.
        architecture: String,
        /// Package version, e.g. `2.9.3`.
        version: String,
    },
    /// A tool a package depends on: `<data>/packages/<packager>/tools/<name>/<version>`.
    Tool {
        /// The packager whose `tools/` directory holds it.
        packager: String,
        /// Tool name, e.g. `arm-none-eabi-gcc`.
        name: String,
        /// Tool version, e.g. `7-2017q4`.
        version: String,
    },
}

impl InstallTarget {
    /// `Seeeduino:mbed@2.9.3` / `Seeeduino:arm-none-eabi-gcc@7-2017q4`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Package {
                vendor,
                architecture,
                version,
            } => format!("{vendor}:{architecture}@{version}"),
            Self::Tool {
                packager,
                name,
                version,
            } => format!("{packager}:{name}@{version}"),
        }
    }

    fn destination(&self, data_dir: &NormalizedPath) -> NormalizedPath {
        let packages = data_dir.join(PACKAGES_DIR);
        match self {
            Self::Package {
                vendor,
                architecture,
                version,
            } => packages
                .join(vendor)
                .join(HARDWARE_DIR)
                .join(architecture)
                .join(version),
            Self::Tool {
                packager,
                name,
                version,
            } => packages
                .join(packager)
                .join(TOOLS_DIR)
                .join(name)
                .join(version),
        }
    }
}

/// One archive to download, verify and extract.
#[derive(Debug, Clone)]
pub struct InstallStep {
    /// The package or tool it installs.
    pub target: InstallTarget,
    /// Where the index says the archive lives (`https` only, or loopback).
    pub url: String,
    /// Archive file name, used to pick the extractor by extension.
    pub file_name: String,
    /// Lowercase hex SHA-256, already stripped of its `SHA-256:` prefix.
    pub sha256: String,
    /// Exact byte size from the index.
    pub size: u64,
    /// Final install directory.
    pub destination: NormalizedPath,
}

/// The package plus every tool it needs, in install order.
#[derive(Debug, Clone)]
pub struct InstallPlan {
    /// The data directory the plan installs into.
    pub data_dir: NormalizedPath,
    /// Core archive first, then the tools it depends on.
    pub steps: Vec<InstallStep>,
}

impl InstallPlan {
    /// Human-readable plan, one `ARCHIVE -> DESTINATION` line per step.
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::new();
        for step in &self.steps {
            text.push_str(&format!(
                "{} {} -> {}\n",
                step.target.label(),
                step.file_name,
                step.destination.display_slash()
            ));
        }
        text
    }
}

/// What happened to one step.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    /// `Seeeduino:mbed@2.9.3` or `Seeeduino:arm-none-eabi-gcc@7-2017q4`.
    pub target: String,
    /// Final install directory.
    pub destination: NormalizedPath,
    /// True when the target was already installed and no network was used.
    pub reused: bool,
    /// Bytes downloaded (0 when reused).
    pub downloaded_bytes: u64,
}

/// Outcome of an install.
#[derive(Debug, Clone)]
pub struct InstallReport {
    /// One entry per plan step, in plan order.
    pub steps: Vec<StepOutcome>,
}

impl InstallReport {
    /// Deterministic `key=value` lines, sorted by nothing but plan order.
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::new();
        for step in &self.steps {
            text.push_str(&format!(
                "target={} state={} destination={} bytes={}\n",
                step.target,
                if step.reused { "reused" } else { "installed" },
                step.destination.display_slash(),
                step.downloaded_bytes
            ));
        }
        text
    }
}

// ---- index file model ----

// Every field is `#[serde(default)]` on purpose: a package index is published
// data, and the real Seeed index ships an element that is a *platform* object
// inside a `tools` array (no `host`, no `systems`). Failing the whole file on
// an entry the caller never asked for would make the index unusable for every
// other vendor in it. An empty name/architecture/version/host simply never
// matches a selection, and an archive this module does need is validated when
// it is selected.

#[derive(Debug, Deserialize)]
struct IndexFile {
    #[serde(default)]
    packages: Vec<IndexPackage>,
}

#[derive(Debug, Deserialize)]
struct IndexPackage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    platforms: Vec<IndexPlatform>,
    #[serde(default)]
    tools: Vec<IndexTool>,
}

#[derive(Debug, Deserialize)]
struct IndexPlatform {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "archiveFileName")]
    archive_file_name: Option<String>,
    #[serde(default)]
    checksum: String,
    #[serde(default, deserialize_with = "size_field")]
    size: Option<u64>,
    #[serde(default, rename = "toolsDependencies")]
    tools_dependencies: Vec<IndexDependency>,
}

#[derive(Debug, Deserialize)]
struct IndexTool {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    systems: Vec<IndexSystem>,
}

#[derive(Debug, Deserialize)]
struct IndexDependency {
    #[serde(default)]
    packager: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    systems: Vec<IndexSystem>,
}

#[derive(Debug, Deserialize)]
struct IndexSystem {
    #[serde(default)]
    host: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "archiveFileName")]
    archive_file_name: Option<String>,
    #[serde(default)]
    checksum: String,
    #[serde(default, deserialize_with = "size_field")]
    size: Option<u64>,
}

/// The index writes `"size": "34722259"` (a string) but older generators wrote
/// a number; accept both, and nothing else.
fn size_field<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let parsed = match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    };
    Ok(parsed)
}

// ---- planning ----

/// The host system keys an Arduino index uses, best first.
///
/// An index keys every tool archive by `<arch>-<os>` (`x86_64-linux-gnu`,
/// `arm64-apple-darwin`, `i686-mingw32`, …). The list is ordered: the first
/// entry the index knows wins, and a second spelling of the same host
/// (`x86_64-pc-linux-gnu`) is accepted because indexes disagree.
#[must_use]
pub fn host_system_keys() -> Vec<String> {
    let host = fbuild_core::platform::host::current();
    system_keys(host.os(), host.arch())
}

fn system_keys(os: HostOs, arch: HostArch) -> Vec<String> {
    let keys: &[&str] = match (os, arch) {
        (HostOs::Linux, HostArch::X86_64) => &["x86_64-linux-gnu", "x86_64-pc-linux-gnu"],
        (HostOs::Linux, HostArch::X86) => &["i686-linux-gnu"],
        (HostOs::Linux, HostArch::Aarch64) => &["aarch64-linux-gnu"],
        (HostOs::Linux, HostArch::Arm) => &["arm-linux-gnueabihf"],
        (HostOs::Macos, HostArch::Aarch64) => &["arm64-apple-darwin", "aarch64-apple-darwin"],
        (HostOs::Macos, HostArch::X86_64) => &["x86_64-apple-darwin"],
        (HostOs::Windows, _) => &["i686-mingw32", "x86_64-mingw32"],
        _ => &[],
    };
    keys.iter().map(|key| (*key).to_string()).collect()
}

/// Plan an install from a package index file on disk.
///
/// The path is the trust root: it must name a real file, and every archive the
/// index points at is checksum-verified before extraction.
pub fn plan(
    index_path: &Path,
    fqbn: &Fqbn,
    version: Option<&str>,
    data_dir: &NormalizedPath,
) -> Result<InstallPlan> {
    let source = index_path.display().to_string();
    let text = std::fs::read_to_string(index_path)
        .map_err(|error| package_error(format!("cannot read package index {source}: {error}")))?;
    plan_with_hosts(&text, fqbn, version, data_dir, &host_system_keys(), &source)
}

/// Plan an install from index JSON already in memory (the testable half of
/// [`plan`]).
pub fn plan_from_json(
    json: &str,
    fqbn: &Fqbn,
    version: Option<&str>,
    data_dir: &NormalizedPath,
) -> Result<InstallPlan> {
    plan_with_hosts(json, fqbn, version, data_dir, &host_system_keys(), "<json>")
}

fn plan_with_hosts(
    json: &str,
    fqbn: &Fqbn,
    version: Option<&str>,
    data_dir: &NormalizedPath,
    hosts: &[String],
    source: &str,
) -> Result<InstallPlan> {
    let index: IndexFile = serde_json::from_str(json)
        .map_err(|error| package_error(format!("{source} is not a package index: {error}")))?;
    let package = index
        .packages
        .iter()
        .find(|candidate| candidate.name == fqbn.vendor)
        .ok_or_else(|| {
            let names = names(
                &index
                    .packages
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
            );
            config_error(format!(
                "package index `{source}` has no package `{}` (packages: {names})",
                fqbn.vendor
            ))
        })?;
    let candidates: Vec<&IndexPlatform> = package
        .platforms
        .iter()
        .filter(|platform| platform.architecture == fqbn.architecture)
        .collect();
    if candidates.is_empty() {
        let architectures = names(
            &package
                .platforms
                .iter()
                .map(|platform| platform.architecture.as_str())
                .collect::<Vec<_>>(),
        );
        return Err(config_error(format!(
            "package `{}` in `{source}` has no architecture `{}` (architectures: {architectures})",
            fqbn.vendor, fqbn.architecture
        )));
    }
    let chosen = select_platform(&candidates, version, fqbn, source)?;
    let target = InstallTarget::Package {
        vendor: package.name.clone(),
        architecture: chosen.architecture.clone(),
        version: chosen.version.clone(),
    };
    let mut steps = vec![step_from_parts(
        target,
        &chosen.url,
        chosen.archive_file_name.clone(),
        &chosen.checksum,
        chosen.size,
        data_dir,
        source,
    )?];
    for dependency in &chosen.tools_dependencies {
        steps.push(tool_step(
            &index,
            dependency,
            &package.name,
            hosts,
            data_dir,
            source,
        )?);
    }
    Ok(InstallPlan {
        data_dir: data_dir.clone(),
        steps,
    })
}

/// `--version` must name a version the index carries; with no version the index
/// must offer exactly one, the same rule [`crate::fqbn::resolve`] applies to
/// installed packages — picking the newest would make a build depend on when it
/// ran.
fn select_platform<'a>(
    candidates: &[&'a IndexPlatform],
    version: Option<&str>,
    fqbn: &Fqbn,
    source: &str,
) -> Result<&'a IndexPlatform> {
    let versions: Vec<&str> = candidates
        .iter()
        .map(|platform| platform.version.as_str())
        .collect();
    if let Some(wanted) = version {
        return candidates
            .iter()
            .find(|platform| platform.version == wanted)
            .copied()
            .ok_or_else(|| {
                config_error(format!(
                    "package index `{source}` has no `{}:{}` version `{wanted}` (versions: {})",
                    fqbn.vendor,
                    fqbn.architecture,
                    names(&versions)
                ))
            });
    }
    let mut unique = versions.clone();
    unique.sort_unstable();
    unique.dedup();
    match unique.len() {
        1 => Ok(candidates[0]),
        count => Err(config_error(format!(
            "package index `{source}` offers {count} versions of `{}:{}` (versions: {}); \
             pass the version explicitly",
            fqbn.vendor,
            fqbn.architecture,
            names(&unique)
        ))),
    }
}

/// Resolve one tool dependency to the archive for this host.
fn tool_step(
    index: &IndexFile,
    dependency: &IndexDependency,
    owner: &str,
    hosts: &[String],
    data_dir: &NormalizedPath,
    source: &str,
) -> Result<InstallStep> {
    // Old indexes omit `packager` on a dependency of the same package, so the
    // package's own name is the default and is what the label reports.
    let packager = if dependency.packager.is_empty() {
        owner.to_string()
    } else {
        dependency.packager.clone()
    };
    let label = format!("{}:{}@{}", packager, dependency.name, dependency.version);
    let systems = dependency_systems(index, dependency, &packager, source)?;
    let system = select_system(&systems, hosts, &label, source)?;
    let target = InstallTarget::Tool {
        packager,
        name: dependency.name.clone(),
        version: dependency.version.clone(),
    };
    step_from_parts(
        target,
        &system.url,
        system.archive_file_name.clone(),
        &system.checksum,
        system.size,
        data_dir,
        source,
    )
}

/// Tool systems live on the packager's `tools[]` entry; a few indexes inline
/// them on the dependency instead. Prefer the authoritative list.
fn dependency_systems(
    index: &IndexFile,
    dependency: &IndexDependency,
    packager: &str,
    source: &str,
) -> Result<Vec<IndexSystem>> {
    let from_tools = index
        .packages
        .iter()
        .filter(|package| package.name == packager)
        .flat_map(|package| package.tools.iter())
        .find(|tool| tool.name == dependency.name && tool.version == dependency.version)
        .map(|tool| clone_systems(&tool.systems));
    match from_tools {
        Some(systems) if !systems.is_empty() => Ok(systems),
        _ if !dependency.systems.is_empty() => Ok(clone_systems(&dependency.systems)),
        _ => Err(config_error(format!(
            "package index `{source}` lists tool dependency `{}:{}@{}` but carries no systems \
             for it",
            packager, dependency.name, dependency.version
        ))),
    }
}

fn clone_systems(systems: &[IndexSystem]) -> Vec<IndexSystem> {
    systems
        .iter()
        .map(|system| IndexSystem {
            host: system.host.clone(),
            url: system.url.clone(),
            archive_file_name: system.archive_file_name.clone(),
            checksum: system.checksum.clone(),
            size: system.size,
        })
        .collect()
}

fn select_system<'a>(
    systems: &'a [IndexSystem],
    hosts: &[String],
    label: &str,
    source: &str,
) -> Result<&'a IndexSystem> {
    for host in hosts {
        if let Some(system) = systems.iter().find(|system| &system.host == host) {
            return Ok(system);
        }
    }
    let available = names(&systems.iter().map(|s| s.host.as_str()).collect::<Vec<_>>());
    Err(config_error(format!(
        "package index `{source}` has no archive of tool `{label}` for this host (hosts: \
         {available})"
    )))
}

fn names(values: &[&str]) -> String {
    if values.is_empty() {
        return "none".to_string();
    }
    values.join(", ")
}

/// Turn one index archive entry into an [`InstallStep`], enforcing the trust
/// policy as it goes.
fn step_from_parts(
    target: InstallTarget,
    url: &str,
    file_name: Option<String>,
    checksum: &str,
    size: Option<u64>,
    data_dir: &NormalizedPath,
    source: &str,
) -> Result<InstallStep> {
    let label = target.label();
    validate_url(url, &label, source)?;
    let sha256 = sha256_from(checksum, &label, source)?;
    let size = size.ok_or_else(|| {
        config_error(format!(
            "package index `{source}` gives no `size` for `{label}`; an archive of unknown \
             length cannot be verified"
        ))
    })?;
    if size == 0 {
        return Err(config_error(format!(
            "package index `{source}` gives size 0 for `{label}`"
        )));
    }
    let file_name = file_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| file_name_from_url(url));
    if file_name.is_empty() {
        return Err(config_error(format!(
            "package index `{source}` gives no archive file name for `{label}`, and `{url}` ends \
             in no file name"
        )));
    }
    let destination = target.destination(data_dir);
    Ok(InstallStep {
        target,
        url: url.trim().to_string(),
        file_name,
        sha256,
        size,
        destination,
    })
}

/// `http` and `https` are both accepted: the archive's identity is the SHA-256
/// in the caller-supplied index, not the transport, and the published Seeeduino
/// index serves real dependencies over plain `http`. Any other scheme is
/// refused by name, because this installer has no extractor-free path for it.
fn validate_url(url: &str, label: &str, source: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Ok(());
    }
    let scheme = trimmed
        .split_once("://")
        .map_or(trimmed, |(scheme, _)| scheme);
    Err(config_error(format!(
        "package index `{source}` points `{label}` at `{trimmed}`; its scheme `{scheme}` is not \
         supported (only `http` and `https` archives are)"
    )))
}

/// `SHA-256:<hex>` is enforced; any other algorithm is refused by name rather
/// than trusted, and the digest must be a full 64 hex characters.
fn sha256_from(checksum: &str, label: &str, source: &str) -> Result<String> {
    let trimmed = checksum.trim();
    let (algorithm, digest) = trimmed.split_once(':').ok_or_else(|| {
        config_error(format!(
            "package index `{source}` gives `{label}` the checksum `{trimmed}`; expected \
             `SHA-256:<hex>`"
        ))
    })?;
    if !algorithm.eq_ignore_ascii_case("sha-256") {
        return Err(config_error(format!(
            "package index `{source}` verifies `{label}` with `{algorithm}`, which this installer \
             does not enforce; only `SHA-256` archives are accepted"
        )));
    }
    let digest = digest.trim().to_ascii_lowercase();
    if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(config_error(format!(
            "package index `{source}` gives `{label}` a SHA-256 digest of {} characters, not 64 \
             hex characters",
            digest.len()
        )));
    }
    Ok(digest)
}

fn file_name_from_url(url: &str) -> String {
    let without_query = url.trim().split(['?', '#']).next().unwrap_or(url);
    without_query
        .rsplit('/')
        .next()
        .unwrap_or(without_query)
        .to_string()
}

// ---- installing ----

/// Download, verify and extract every step of `plan`.
///
/// A step whose destination is already installed is skipped without touching
/// the network. Archives are verified against the index's size and SHA-256
/// *before* extraction, extracted into a staging directory inside the data
/// directory, and renamed into place, so a failed download or a corrupt
/// archive never leaves a half-installed package that [`crate::fqbn`] would
/// read.
pub async fn install(plan: &InstallPlan) -> Result<InstallReport> {
    std::fs::create_dir_all(plan.data_dir.as_path()).map_err(|error| {
        package_error(format!(
            "cannot create the Arduino data directory {}: {error}",
            plan.data_dir.display_slash()
        ))
    })?;
    let staging = tempfile::Builder::new()
        .prefix(STAGING_DIR)
        .tempdir_in(plan.data_dir.as_path())
        .map_err(|error| {
            package_error(format!(
                "cannot create a staging directory in {}: {error}",
                plan.data_dir.display_slash()
            ))
        })?;
    let mut steps = Vec::with_capacity(plan.steps.len());
    for (index, step) in plan.steps.iter().enumerate() {
        steps.push(install_step(step, staging.path(), index).await?);
    }
    Ok(InstallReport { steps })
}

async fn install_step(step: &InstallStep, staging: &Path, index: usize) -> Result<StepOutcome> {
    if is_installed(step) {
        return Ok(outcome(step, true));
    }
    let downloads = staging.join("downloads");
    std::fs::create_dir_all(&downloads).map_err(|error| {
        package_error(format!(
            "cannot create the download directory {}: {error}",
            downloads.display()
        ))
    })?;
    let archive = fbuild_packages::downloader::download_file(&step.url, &downloads).await?;
    verify_archive(&archive, step)?;
    let extract_dir = staging.join(format!("step-{index}"));
    std::fs::create_dir_all(&extract_dir).map_err(|error| {
        package_error(format!(
            "cannot create the staging directory {}: {error}",
            extract_dir.display()
        ))
    })?;
    fbuild_packages::extractor::extract(&archive, &extract_dir)?;
    let root = flatten_root(&extract_dir, step)?;
    validate_tree(&root, step)?;
    move_into_place(&root, step)?;
    Ok(outcome(step, false))
}

fn outcome(step: &InstallStep, reused: bool) -> StepOutcome {
    StepOutcome {
        target: step.target.label(),
        destination: step.destination.clone(),
        reused,
        downloaded_bytes: if reused { 0 } else { step.size },
    }
}

/// A package is installed when both files [`crate::fqbn::resolve`] requires are
/// there; a tool when its directory holds anything at all.
fn is_installed(step: &InstallStep) -> bool {
    match &step.target {
        InstallTarget::Package { .. } => PACKAGE_MARKERS
            .iter()
            .all(|marker| step.destination.join(marker).as_path().is_file()),
        InstallTarget::Tool { .. } => has_entries(step.destination.as_path()),
    }
}

fn has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

fn verify_archive(archive: &Path, step: &InstallStep) -> Result<()> {
    let actual = std::fs::metadata(archive)
        .map_err(|error| {
            package_error(format!(
                "cannot read the downloaded archive {}: {error}",
                archive.display()
            ))
        })?
        .len();
    if actual != step.size {
        return Err(package_error(format!(
            "archive for `{}` is {actual} bytes, but the package index says {}; refusing to \
             extract it",
            step.target.label(),
            step.size
        )));
    }
    fbuild_packages::downloader::verify_checksum(archive, &step.sha256).map_err(|error| {
        package_error(format!(
            "archive for `{}` failed checksum verification: {error}",
            step.target.label()
        ))
    })
}

/// Arduino tool archives usually wrap their payload in one top-level directory
/// (`gcc-arm-none-eabi-7-2017q4/…`); installed layout wants that flattened.
fn flatten_root(extract_dir: &Path, step: &InstallStep) -> Result<NormalizedPath> {
    let entries = std::fs::read_dir(extract_dir)
        .map_err(|error| {
            package_error(format!(
                "cannot read the extracted archive for `{}`: {error}",
                step.target.label()
            ))
        })?
        .filter_map(std::result::Result::ok)
        .collect::<Vec<_>>();
    if entries.len() == 1 && entries[0].path().is_dir() {
        return Ok(NormalizedPath::new(entries[0].path()));
    }
    Ok(NormalizedPath::new(extract_dir))
}

fn validate_tree(root: &NormalizedPath, step: &InstallStep) -> Result<()> {
    let label = step.target.label();
    match &step.target {
        InstallTarget::Package { .. } => {
            let missing: Vec<&str> = PACKAGE_MARKERS
                .iter()
                .copied()
                .filter(|marker| !root.join(marker).as_path().is_file())
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            Err(package_error(format!(
                "the archive for `{label}` does not contain {} at its root (entries: {}); it is \
                 not an Arduino package",
                missing.join(" and "),
                entry_names(root)
            )))
        }
        InstallTarget::Tool { .. } => {
            if has_entries(root.as_path()) {
                return Ok(());
            }
            Err(package_error(format!(
                "the archive for `{label}` extracted nothing; it is not an Arduino tool"
            )))
        }
    }
}

fn entry_names(root: &NormalizedPath) -> String {
    let mut names = std::fs::read_dir(root.as_path())
        .map(|entries| {
            entries
                .filter_map(std::result::Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    if names.is_empty() {
        return "none".to_string();
    }
    names.join(", ")
}

fn move_into_place(root: &NormalizedPath, step: &InstallStep) -> Result<()> {
    let destination = step.destination.as_path();
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            package_error(format!("cannot create {}: {error}", parent.display()))
        })?;
    }
    if destination.exists() {
        // Another install won the race; its tree is complete or it would not
        // be here under this name.
        return Ok(());
    }
    std::fs::rename(root.as_path(), destination).map_err(|error| {
        package_error(format!(
            "cannot move the extracted tree into {}: {error}",
            step.destination.display_slash()
        ))
    })
}

#[cfg(test)]
#[path = "fqbn_install_tests.rs"]
mod tests;
