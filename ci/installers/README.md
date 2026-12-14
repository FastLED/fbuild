# Native installers

Dispatch Native installers from main after publishing a stable release. The workflow uses the latest stable GitHub release, verifies its archive hashes, and saves signed installers as run artifacts. Download both artifacts, verify their SHA-256 hashes, and attach the installers and a separate installer checksum list to that release. Existing release assets stay intact.

Windows uses the repository Azure OIDC identity. WiX installs the CLI and daemon into Program Files and registers PATH. Remove fbuild in Installed apps.

The macOS job uses the main-only fbuild-mac-signing environment. It requires MACOS_SIGNING_CERT (base64 Developer ID Application P12), MACOS_SIGNING_CERT_PASSWORD, APPLE_NOTARY_USER and APPLE_NOTARY_PASSWORD. Open the DMG and double-click Install fbuild. It installs both executables in ~/.local/bin and offers to add that directory to the login shell path. Remove those two files to uninstall.
