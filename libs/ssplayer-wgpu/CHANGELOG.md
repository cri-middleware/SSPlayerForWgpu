# Changelog

All notable changes to `ssplayer-wgpu` are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and the package adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [7.0.0] - 2026-12-24

### Changed
- **Independently played instances and effects move only while the character plays.** They kept
  running under a pause, and after track 0 had ended while another track played on. Now they hold
  where they are; `resume` carries them on and `play` starts them over. A paused character with one
  no longer makes its scene rebuild the frame on every update.
- **The start frame's events wait until playback moves.** `pause` right after `play` still fired the
  start frame's user data, signals and audio, and so did `stop`. Now they come once, on the first
  update after `resume`; after `stop` they do not come, and the next `play` brings its own. A game
  that relied on them arriving while paused receives them on `resume`. Seeks are unchanged.
- **Effect particles come out as in the other SpriteStudio players.** An effect part was seeded with
  its index alone, where the others mix in the effect's name, so the same pack scattered its particles
  differently here. An effect whose random seed is locked in SpriteStudio does not change.
- **Built on SpriteStudio-SDK 7.0.0**, up from 7.0.0-beta.1. A pack already converted plays as it is.

### Fixed
- **An effect that changes only in independent playback carries on.** When track 0 crossfaded or
  switched to an animation that keys the same effect part on the same frame, and the two keys
  differed only in independent playback, the effect started over.
- **An `OverwriteOnNextKeyframe` override set on the start frame is kept** when a frame is built
  before the first update. A color or cell override set after `play`, on a start frame that has a
  key, was handed back to the animation at once.

## [7.0.0-beta.2] - 2026-12-02

### Changed
- **The crate and the npm package point to the documentation site** as their homepage. Their READMEs
  install from crates.io and npm, say what SpriteStudio is, and link the docs and the live demo on
  the first screen.

### Fixed
- **The API docs say what turning frame skip off does**, in Rust, C and JavaScript: off never skips a
  frame, and falls behind the clock instead when updates cannot keep up.

## [7.0.0-beta.1] - 2026-11-18

### Added
- **First release.** A wgpu renderer for SpriteStudio animations (`.ssab`), linking the
  SpriteStudio-SDK runtime (`ssruntime`, `ssab`) as Rust crates. One rendering code path covers
  WebGPU, Vulkan, DirectX 12 and Metal.
- **Three faces over one library**: the Rust crate `ssplayer-wgpu`, a C / C++ static library with
  one header, and an npm package that runs the WebGPU renderer as WebAssembly, with a
  `<ss-player-webgpu>` element for the one-character case.
- **Borrow model**: the host owns the wgpu `Device` / `Queue` / `Surface` and lends them per frame,
  so the player draws into the host's own render pass — a `winit` / `egui` / `Slint` renderer.
- **Playback, events, per-part overrides, motion blending and device-loss recovery**, the same on
  every face that exposes them.
- **Documentation**: bilingual (EN/JA) documentation site with a path per face, and a migration
  guide from SS6Player for CPP.
