# Changelog

All notable changes to `crater`, derived from `git log` (tags `v0.3.7`, `v0.3.8`
and the commits after them). Entries use the original commit subjects; the
short hash in parentheses is the commit that introduced the change.

## [Unreleased] — after v0.3.8

### Build / release
- Local release flow can build and push Docker Hub and Aliyun ACR images:
  new `scripts/docker-push-local.ps1`, `docker-release` / `docker-release-dry-run`
  `just` recipes for Windows, and `-SkipDocker` / `-DockerHubImage` / `-AcrImage`
  parameters on `scripts/release-local.ps1` (`e6a8ded`).
- `.github/workflows/release.yml` header comment now describes the manual-dispatch
  flow (`e6a8ded`).

## [0.3.8] — 2026-12-20

### Added
- **crater-ir**: batched facts probing, 6 new system builtins and the L3 plugin
  protocol (`29fa99d`).
- **crater-core**: `ProxyJump`, SSH agent, connect/command timeouts, vault,
  signing, locks, diff and dynamic inventory (`5651838`).
- **crater-cli**: wiring for vault, sign, streaming `run`, failure control, JUnit
  XML and dynamic inventory (`597c924`).
- `plan --diff`, L3 plugin discovery, `verify` webhook alerts and a Windows facts
  fallback (`21cae48`).
- Supply-chain verify gates, `copy` / `blockinfile` diff, Windows PowerShell core
  builtins, an L3 end-to-end test and docs (`1e0bd54`).

### Fixed
- L3 plugins are now allowed by `lint`; Windows remote paths use PowerShell file
  operations (`06b867b`).

### Docs / chore
- `crater-core` example version bumped to 0.3.8 (`710c434`).
- Release commit `chore(release): v0.3.8` (`798557c`).

## [0.3.7] — 2026-12-19

### Added
- **crater-core**: `HostKeyPolicy::Custom` and `Executor::run_streaming` (`2f23a9a`).
- **crater-core**: Cargo features `ssh`, `oci`, `http`, `state-turso`, with the
  default set keeping all of them on (`72520a6`).

### Changed
- Dependencies aligned to `russh 0.65.4`, `reqwest 0.13` and `oci-client 0.19`
  with pure-Rust `ring` TLS (`5522102`).

### Fixed
- `release-local.ps1` reads `Cargo.toml` as UTF-8 (`725f80d`).

### Chore
- Release commit `chore(release): v0.3.7` (`ff8360a`).
