# Native installers

Native installers are built, signed, verified, hashed, and attached directly to each GitHub Release by `.github/workflows/installers.yml`.

## Release integration & manual backfill

- **Automatic on release**: `.github/workflows/release-auto.yml` invokes `.github/workflows/installers.yml` via `workflow_call` immediately after publishing a GitHub Release (`publish-installers` job).
- **Manual dispatch / backfill**: dispatch `Native installers` from `main` with an optional `tag` input (e.g. `v2.5.58`; omit to target the latest stable release). Uploads use `gh release upload --clobber` so re-runs are idempotent and existing portable archives stay intact.

## Supported platforms

- **Windows (`windows-x64.msi`, `windows-arm64.msi`)**: Built from the verified release ZIPs using WiX (`windows.wxs`), Authenticode-signed and RFC3161-timestamped via the repository Azure OIDC identity. The x64 MSI is natively install/version/uninstall-verified on `windows-2025`; the ARM64 MSI is natively install/version/uninstall-verified on `windows-11-arm`. Installs `fbuild.exe` and `fbuild-daemon.exe` into `Program Files\fbuild` and registers `PATH`.
- **macOS (`macos-arm64.dmg`, `macos-x64.dmg`)**: Built on `macos-15` (Apple silicon) and `macos-15-intel` (Intel) via `mac.sh` inside the main-only `fbuild-mac-signing` environment (`MACOS_SIGNING_CERT`, `MACOS_SIGNING_CERT_PASSWORD`, `APPLE_NOTARY_USER`, `APPLE_NOTARY_PASSWORD`). Signed with Developer ID Application, notarized, stapled, Gatekeeper-verified, and tested via `install.sh`. Installs `fbuild` and `fbuild-daemon` into `~/.local/bin` and optionally updates the login shell profile.
- **Linux (`linux-install.sh`)**: POSIX `sh` installer served at `https://fbuild.dev/install.sh` (`curl -fsSL https://fbuild.dev/install.sh | sh`). Detects `x86_64`/`aarch64`, downloads the matching `unknown-linux-musl` tarball and `SHA256SUMS.txt`, verifies the SHA-256 digest, and atomically installs `fbuild` and `fbuild-daemon` into `~/.local/bin`. Smoke-tested on `ubuntu-24.04` against the published release.
- **Checksums (`fbuild-<tag>-installers-SHA256SUMS.txt`)**: Generated deterministically across all four signed installer packages and attached alongside them on the GitHub Release.
