//! Publisher-owned installed packages shared by Linux runners through read-only mounts.

use std::io::ErrorKind;
use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::platform::host;
use fbuild_core::{FbuildError, Result};
use sha2::{Digest, Sha256};

use crate::unpack_task::InstallWorkspace;
use crate::{BoxedValidate, PackageBase, disk_cache::Kind, install_lock};

const SEED_LAYOUT: &str = "installed-v1";
const SEED_MARKER: &str = ".seed-complete";

#[derive(Clone)]
enum SeedSource {
    Read(NormalizedPath),
    Publish(NormalizedPath),
}

#[derive(Clone)]
pub(crate) struct SharedSeed {
    source: SeedSource,
    validate: fn(&Path) -> Result<()>,
}

pub(crate) struct SeedEntry<'a> {
    seed: &'a SharedSeed,
    path: NormalizedPath,
    identity: String,
}

impl PackageBase {
    /// Allow this package's installed files to be used directly from a trusted,
    /// read-only Linux package seed. Only callers that never modify the
    /// installed tree may opt in.
    pub fn with_shared_seed(mut self, validate: fn(&Path) -> Result<()>) -> Self {
        if host::is_linux() {
            let source = absolute_env_path("FBUILD_PACKAGE_SEED_PUBLISH_DIR")
                .map(SeedSource::Publish)
                .or_else(|| absolute_env_path("FBUILD_PACKAGE_SEED_DIR").map(SeedSource::Read));
            self.shared_seed = source.map(|source| SharedSeed { source, validate });
        }
        self
    }

    pub(crate) fn seed_entry(&self) -> Option<SeedEntry<'_>> {
        let seed = self.shared_seed.as_ref()?;
        if self.slice_chip.is_some()
            || self.submodules != crate::submodules::SubmodulePlan::default()
        {
            return None;
        }
        let digest = self.checksum.as_deref()?;
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let root = match &seed.source {
            SeedSource::Read(root) | SeedSource::Publish(root) => root,
        };
        let host = host::current();
        let mut hash = Sha256::new();
        for field in [
            SEED_LAYOUT,
            Kind::from(self.cache_subdir).as_str(),
            &self.name,
            &self.version,
            host.os_name(),
            host.arch_name(),
            &digest.to_ascii_lowercase(),
        ] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        let identity = format!("{:x}", hash.finalize());
        Some(SeedEntry {
            seed,
            path: root.join(SEED_LAYOUT).join(&identity),
            identity,
        })
    }
}

fn absolute_env_path(name: &str) -> Option<NormalizedPath> {
    let value = std::env::var_os(name)?;
    let path = Path::new(&value);
    path.is_absolute().then(|| NormalizedPath::new(path))
}

impl SeedEntry<'_> {
    pub(crate) fn publishing(&self) -> bool {
        matches!(self.seed.source, SeedSource::Publish(_))
    }

    /// `lookup`, plus one info line naming the package served in place.
    pub(crate) fn lookup_logged(&self, name: &str, version: &str) -> Option<NormalizedPath> {
        let hit = self.lookup()?;
        tracing::info!(
            package = name,
            version,
            path = %hit.display(),
            "using shared read-only package seed (no download, no extract)"
        );
        Some(hit)
    }

    pub(crate) fn lookup(&self) -> Option<NormalizedPath> {
        match self.verify() {
            Ok(()) => Some(self.path.clone()),
            Err(error) => {
                // An absent key is a normal cold miss. A present but
                // incomplete key is a publisher or storage problem.
                if !matches!(self.path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
                {
                    tracing::warn!(path = %self.path.display(), %error, "ignoring invalid installed package seed");
                }
                None
            }
        }
    }

    fn verify(&self) -> Result<()> {
        let marker = self.path.join(SEED_MARKER);
        if !self.path.symlink_metadata()?.is_dir()
            || !marker.symlink_metadata()?.is_file()
            || std::fs::read_to_string(marker)? != self.identity
        {
            return Err(FbuildError::PackageError(
                "installed package seed identity mismatch".into(),
            ));
        }
        (self.seed.validate)(&self.path)
    }

    pub(crate) async fn publish(
        &self,
        package: &PackageBase,
        validate: BoxedValidate<'_>,
    ) -> Result<NormalizedPath> {
        let parent = self.path.parent().expect("seed key has a layout directory");
        std::fs::create_dir_all(parent)?;
        let lock =
            install_lock::acquire_for_install(&self.path, &package.name, &package.version).await?;
        if let Some(hit) = self.lookup() {
            return Ok(hit);
        }
        match self.path.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(FbuildError::PackageError(format!(
                    "invalid seed entry at {}; remove it before republishing",
                    self.path.display()
                )));
            }
        }
        let staging = package.install_staging_path(&self.path);
        if staging.exists() {
            std::fs::remove_dir_all(&staging)?;
        }
        std::fs::create_dir_all(&staging)?;
        let workspace = InstallWorkspace::new(staging.clone(), lock);
        // A seed is one tree for every consumer, so never a chip slice.
        package
            .extract_and_validate(&workspace, None, validate)
            .await?;
        let marker = staging.join(SEED_MARKER);
        match marker.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(FbuildError::PackageError(
                    "archive contains a reserved seed marker".into(),
                ));
            }
        }
        std::fs::write(marker, self.identity.as_bytes())?;
        fbuild_core::platform::fs::rename_path(staging.as_path(), &self.path)?;
        tracing::info!(path = %self.path.display(), "published installed package seed");
        Ok(self.path.clone())
    }
}

#[cfg(test)]
#[path = "shared_seed_tests.rs"]
mod tests;
