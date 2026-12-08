# Changelog

## [Unreleased]

### Fixed

- support multiline changelog entries
- `release` now only inserts the new version heading and advances the `[Unreleased]` compare link, instead of rewriting the file: heading brackets, link definitions and prose under the unreleased heading are kept
- `fmt` and `add` no longer strip heading brackets, delete link definitions, or drop prose before the first `###` section, and refuse to write if formatting would lose a line
- `add --attribute-pr` fails when it cannot find the GitHub repository or the commit's PR, instead of adding the entry without credit
- regenerated compare links keep an existing link for a release, and compare `[Unreleased]` and stable releases with the previous stable release rather than a prerelease
- `add` no longer shows the previous last entry as removed and re-added in its diff

## [1.0.0] - 2025-02-17

### Changed

- Make '--type' flag required on add command

### Added

- support for shell completions

## [0.1.3] - 2025-02-17

### Fixed

- fix some of the builds by removing dependency on openssl-sys

## [0.1.2] - 2025-02-16

### Fixed

- update urls if they are incorrect
- prevent duplicate markdown link definitions for a release

### Changed

- use https:// scheme urls instead of // ones

## [0.1.1] - 2025-02-15

### Fixed

- Preserve changelog header

### Added

- Conditionally add GitHub links in changelog generation

## [0.1.0]

### Changed

- Initial implementation

[Unreleased]: https://github.com/schpet/changelog/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/schpet/changelog/compare/v0.1.3...v1.0.0
[0.1.3]: https://github.com/schpet/changelog/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/schpet/changelog/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/schpet/changelog/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/schpet/changelog/releases/tag/v0.1.0
