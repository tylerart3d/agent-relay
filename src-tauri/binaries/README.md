# Bundled llama-swap

Agent Relay pins [llama-swap v287](https://github.com/mostlygeek/llama-swap/releases/tag/v287), commit `8f0cfef`, built December 29, 2026.

Included targets:

- `llama-swap-x86_64-pc-windows-msvc.exe` from `llama-swap_287_windows_amd64.zip` (archive SHA-256 `f1ce350c8848e7d88c9437b1e6c5fda0d9d0d71e989ed36254a4b99058ba14b5`)
- `llama-swap-aarch64-apple-darwin` from `llama-swap_287_darwin_arm64.tar.gz` (archive SHA-256 `b122303ccc7d7439f928d9ba6a7e4835e8b9a65baa27f6016713c8f620883137`)

Tauri selects the target-specific file from the shared `binaries/llama-swap` sidecar declaration. Update both artifacts together and verify them against the upstream checksum manifest.

The first-party `agentrelayctl` sidecar is staged for the current Rust host target
by `npm run cli:stage`. Unlike `llama-swap`, it is built from this repository;
generated CLI binaries are ignored by Git. Do not copy a CLI binary between
Windows x64 and macOS Apple Silicon packages.
