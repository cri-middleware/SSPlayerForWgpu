# Changelog

All notable changes to `ssplayer-bevy` are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and the package adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [7.0.0-beta.2] - 2026-12-02

### Fixed
- An app no longer logs `animation_section (-1, -1) on "" refused (NotLoaded)` once at startup
  while its pack is still loading.

## [7.0.0-beta.1] - 2026-11-18

### Added
- **First release.** The Bevy adapter over `ssplayer-wgpu`: the player draws into Bevy's 2D pass.
