# Changelog

All notable changes to `ssplayer-bevy` are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and the package adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [7.0.0] - 2026-12-24

### Changed
- **Draws with `ssplayer-wgpu` 7.0.0**, up from 7.0.0-beta.2. What changes in a Bevy app is below; the
  adapter's own API is the same.
- **Independently played instances and effects move only while the character plays.** They kept
  running while `SsPlayback::playing` was off, and after track 0 had ended while another track played
  on. Now they hold where they are, and carry on when `playing` is turned back on.
- **The start frame's events wait until playback moves.** A character paused or stopped right after it
  started still sent its start frame's `SsEventMessage`s. Now they come once, on the first update
  after `playing` is turned back on; after an `SsStop` they do not come, and the next play brings its own.
- **Effect particles come out as in the other SpriteStudio players.** The same pack scattered them
  differently here. An effect whose random seed is locked in SpriteStudio does not change.

### Fixed
- **An effect that changes only in independent playback carries on** when track 0 crossfades or
  switches to an animation that keys the same effect part on the same frame. It used to start over.

## [7.0.0-beta.2] - 2026-12-02

### Fixed
- An app no longer logs `animation_section (-1, -1) on "" refused (NotLoaded)` once at startup
  while its pack is still loading.

## [7.0.0-beta.1] - 2026-11-18

### Added
- **First release.** The Bevy adapter over `ssplayer-wgpu`: the player draws into Bevy's 2D pass.
