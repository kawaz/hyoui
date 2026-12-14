# Changelog

All notable user-visible changes are recorded here, one section per version. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and version numbers follow [Semantic Versioning](https://semver.org/). Versions up to 0.16.4 are not listed.

## [Unreleased]

## [0.17.0] - 2026-12-14

### Added

- Attached clients now learn the PTY size: the handshake response carries the current size, and a `resize.notify` message follows every change (capability `resize-notify-v1`).
- web: the session page sizes its terminal to the PTY and fits it into the frame (centered at 1:1 when it fits, scaled down when it does not). Vertical swipes scroll on touch devices.
- web: the session list can be filtered with a query box. Matching text and the cells that contain it are highlighted.

### Changed

- web: the session list is fetched only when the page is opened or refreshed by hand. No column is hidden; the table area scrolls horizontally instead.
- web: the session page no longer forwards mouse events to the TUI. It only handles scrolling and text selection. The auto-resize toggle and the automatic screen re-fetch are gone.
- Unix socket bind / connect are delegated to [sockat](https://crates.io/crates/sockat), which opens sockets with long paths without forking.
- macOS release binaries are signed with a Developer ID certificate (hardened runtime) and notarized.
- The minimum supported Rust version is now 1.89.

### Fixed

- When the child exited at the same moment the daemon received SIGCONT, the daemon could lose track of the child, fail to exit, and lose the exit code.
- Upgrading the daemon after a resize reset the screen state to the startup size, out of sync with the real PTY.
- web: the 6-digit device registration code field triggered password managers' one-time-code autofill.

### Security

- Updated webauthn-rs-core / webauthn-authenticator-rs to 0.6.2 (RUSTSEC-2026-0387).
- Updated rsa to 0.10.0 through crypto-glue 0.2.3, which resolves RUSTSEC-2023-0071 without an ignore entry.
- Updated p521, ecdsa, serde_json, url, pin-project-lite and rustix within their semver-compatible ranges (RUSTSEC-2026-0662 / 0650 / 0649 / 0659 / 0592 / 0486).
