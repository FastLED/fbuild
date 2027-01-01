//! Download, verify, unpack and validate one package into its staging directory.

use std::sync::Arc;

use fbuild_core::install_status::{self, InstallPhase, InstallRole};
use fbuild_paths::long_paths::current_resolution;

use crate::unpack_task::{self, InstallWorkspace};
use crate::variants::SliceFetch;
use crate::{BoxedValidate, PackageBase, ape_perms, downloader, submodules};

impl PackageBase {
    pub(crate) async fn extract_and_validate(
        &self,
        workspace: &Arc<InstallWorkspace>,
        slice: Option<&SliceFetch>,
        validate: BoxedValidate<'_>,
    ) -> fbuild_core::Result<()> {
        let staging_path = workspace.staging();
        let label = format!("{} {}", self.name, self.version);
        // Download (a published chip slice when one exists) with progress.
        let (archive_path, from_slice) = self.acquire_archive(slice, staging_path).await?;

        // Verify checksum. A slice was already verified against its own
        // published digest; `self.checksum` pins the whole archive, so applying
        // it here rejects every slice (FastLED/fbuild#1944).
        if let Some(expected) = self.checksum.as_ref().filter(|_| !from_slice) {
            install_status::publish_install_status(install_status::status(
                &self.name,
                Some(&self.version),
                InstallPhase::Verifying,
                InstallRole::Installer,
                format!("verifying {} {}", self.name, self.version),
                None::<String>,
            ));
            let (archive, expected) = (archive_path.clone(), expected.clone());
            unpack_task::run(
                InstallPhase::Verifying,
                &label,
                &archive_path,
                workspace,
                self.unpack_timing,
                move |monitor| downloader::verify_checksum_monitored(&archive, &expected, monitor),
            )
            .await?;
        }

        // Extract
        install_status::publish_install_status(install_status::status(
            &self.name,
            Some(&self.version),
            InstallPhase::Extracting,
            InstallRole::Installer,
            format!("extracting {} {}", self.name, self.version),
            None::<String>,
        ));
        tracing::info!("extracting {} v{}", self.name, self.version);
        let compact = self.uses_compact_windows_install(current_resolution());
        let (archive, staging) = (archive_path.clone(), staging_path.to_path_buf());
        unpack_task::run(
            InstallPhase::Extracting,
            &label,
            &archive_path,
            workspace,
            self.unpack_timing,
            move |monitor| Self::extract_install_archive(compact, &archive, &staging, monitor),
        )
        .await?;

        // Remove the archive after extraction
        let _ = std::fs::remove_file(&archive_path);

        // A core whose archive dropped its submodules extracts to something
        // that looks complete. Catch it here rather than letting the compiler
        // report a missing header from inside the core (FastLED/fbuild#1380,
        // #1400), after filling or excusing what the package's plan covers.
        submodules::prepare_submodules(
            &self.name,
            &self.url,
            staging_path,
            &self.submodules,
            workspace,
        )
        .await?;

        // Zip entries without Unix attributes extract as 0644; restore the
        // exec bit on APE host tools so one `tool.com` runs on every host.
        ape_perms::mark_fresh(staging_path)?;

        // Validate
        validate(staging_path)
    }
}
