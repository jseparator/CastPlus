# Project Working Conventions

## Behavioral Constraints

- Do not stage, commit, push, merge, rebase, rewrite history, or publish by default; perform Git operations only after explicit user authorization.
- Do not add explanatory line comments, block comments, doc comments, docstrings, file banners, change logs, or placeholder TODO comments by default; preserve existing valid comments (fixing inaccuracies only within touched scope), licenses, generated markers, required directives, and machine metadata.
- DO NOT send optional commentary. Keep only necessary clarifications, real blockers, final delivery, and runtime-required notices.
- Keep changes strictly within the current task scope and preserve existing user modifications.

## Project Facts

- Purpose: Cross-platform-ready Rust library (`castplus_discovery`) and CLI receiver (`castplus-discovery`) for Huawei Cast+ screen mirroring, implementing CoAP discovery broadcasts (UDP 5684), DMsg TCP session handling, PAKE/key exchange, RTSP negotiation, AES-CTR media depacketization, pluggable `MediaSink` / `Observer` / `Controller` interfaces, MPEG-TS muxing piped to `ffplay`, and UIBC input forwarding.
- Directory responsibilities:
  - `src/main.rs`: Thin CLI frontend using `clap`.
  - `src/app_player.rs` and `src/native_player.rs`: macOS playback selection and the private bidirectional channel for compressed video, audio and input events.
  - `src/lib/touch.rs`: Real-time pointer gesture lifecycle, move coalescing and release on cancellation for UIBC.
  - `macos/`: Swift receiver UI and native VideoToolbox, Metal and AVFoundation player, with mpv and ffplay compatibility playback.
  - `src/lib/`: Cross-platform Rust library (`castplus_discovery`, root `src/lib/mod.rs`), with high-level runtime/abstraction modules (`receiver.rs`, `config.rs`, `observer.rs`, `sink.rs`, `discovery.rs`, `session.rs`, `playback.rs`) and wire-protocol modules under `src/lib/protocol/` (`coap.rs`, `dmsg.rs`, `exchange.rs`, `media_packet.rs`, `pake.rs`, `rtsp.rs`, `transport_stream.rs`, `uibc.rs`).
  - `target/`: Generated Cargo build artifacts.
- Language and version source: Rust edition 2024 declared in `Cargo.toml` (`castplus-discovery` v0.1.0, `publish = false`).
- Dependencies and lockfile: Managed by Cargo in `Cargo.toml` and `Cargo.lock`; keep `Cargo.lock` intact unless dependency changes are required by the task.
- Repository state: SHA-256 Git repository on `main` with `origin` at `git@github.com:jseparator/CastPlus.git`, based on `Uotan-Dev/CastPlus`. The macOS app and Intel/ARM64 build script live in `macos/`. Local tools, build artifacts and application packages in `.local/`, `target/`, `misc/` and `outputs/` are ignored.

## Development Constraints

- Interface and compatibility: Preserve CLI invocation (`castplus-discovery <PC IPv4> <phone IPv4> [display name]`), `FFPLAY` executable override (defaults to `ffplay.exe`), and Huawei Cast+ wire-protocol compatibility.
- Language and style: Follow standard Rust idioms (`rustfmt` and `clippy`); express intent through naming, types, and structure rather than comments.

## Verification

- Unit tests: `cargo test` (covers `coap`, `config`, `discovery`, `dmsg`, `main`, `media_packet`, and `transport_stream`).
- Build and lint checks: `cargo check`, `cargo clippy`, and `cargo fmt --check` (no CI configuration is currently present).
- Special environment: End-to-end streaming verification requires Windows, a Huawei Cast+ handset on the same LAN, and `ffplay.exe` (or `FFPLAY` configured in the environment).
- Clearly distinguish unit/simulated checks, build verification, live-device runs, and unverified scope in reports.

## Files and Documentation

- Clean up only temporary files created during the current turn that are confirmed no longer needed.
- Update documentation (including any future `README.md`) in place only when relevant facts change; never append per-turn work logs or change diaries.
- Update this file only when stable project facts or constraints change.

## Commits

- All Git commits require explicit user authorization.
- Once authorized, use Conventional Commits unless the user specifies another format.
- Local commits, remote pushes, and releases are each gated by their own explicit authorization.
- For CastPlus releases, push the current branch first, then tag the published commit with `v` followed by the macOS app version from `macos/Info.plist` (e.g. `v0.1.23`).
