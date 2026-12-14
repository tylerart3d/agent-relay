# Bundled llama-swap

Agent Relay pins [llama-swap v282](https://github.com/mostlygeek/llama-swap/releases/tag/v282), commit `d7950a9`, built December 12, 2026.

Included targets:

- `llama-swap-x86_64-pc-windows-msvc.exe` from `llama-swap_282_windows_amd64.zip` (archive SHA-256 `d5d2eea487f06311119a2add87243cb5d2e309ae0ecf199813d6cdaa76f26ef4`)
- `llama-swap-aarch64-apple-darwin` from `llama-swap_282_darwin_arm64.tar.gz` (archive SHA-256 `28ee6005c9907585d308364da6c04a66b4322bd9d36e24fcd615e90aace7f7c2`)

Tauri selects the target-specific file from the shared `binaries/llama-swap` sidecar declaration. Update both artifacts together and verify them against the upstream checksum manifest.

The first-party `agentrelayctl` sidecar is staged for the current Rust host target
by `npm run cli:stage`. Unlike `llama-swap`, it is built from this repository;
generated CLI binaries are ignored by Git. Do not copy a CLI binary between
Windows x64 and macOS Apple Silicon packages.
