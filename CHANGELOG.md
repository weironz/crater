# Changelog

All notable changes to `crater`, derived from `git log` (tags `v0.3.7`, `v0.3.8`
and the commits after them). Entries use the original commit subjects; the
short hash in parentheses is the commit that introduced the change.

## [Unreleased]

## [0.3.9] — 2026-12-25

### Added
- **crater-core**: `SshExecutor::reboot_and_wait` (boot_id change + reconnect polling) and `SshExecutor::commit_confirmed` (target-side auto-rollback timer with fresh-SSH confirmation) (`c58662c`), exposed on the `Executor` trait (`6ae2293`).
- **crater-ir**:
  - `cmd.exe`-safe Windows PowerShell dispatch (`ps_exec` UTF-16LE `-EncodedCommand` / `ps_cmd_safe`) plus Windows branches for `blockinfile`, `hosts_entry`, and `sync_dir` (`b725cdd`).
  - `systemd_unit` inline `content:` with SHA-256 observe/diff, `shell` `script:` (local/material) and `raw: true`, `CRATER_RESULT:` / `#crater:` structured output protocol, `time_sync` runtime verification (`timedatectl show-timesync` / `chronyc`), and `kernel_cmdline` (`GRUB_CMDLINE_LINUX` + `reboot_required`) (`343eb79`).
  - Enforced `deps:` DAG (cycle/missing lint, topological ordering, precise `upstream_changed` isolation), `validate:` + `backup: true` on file-writing builtins, resource-level `retries`/`retry_delay` and `tags`, `reboot`, `authorized_key` (Linux + Windows OpenSSH), `limits`, `modprobe_opts`, `package` `latest`/`hold`, hardware `substrate.*` facts (`cpu_cores`, `mem_mb`, `efi`, `virtualization`), and remaining Windows builtin branches (`copy.destroy`, `lineinfile`, `unarchive`, `fetch`, `wait`) (`1a93f5b`).
- **crater-cli**:
  - Native PowerShell branches and unified `ps_cmd_safe` dispatch in `MaterialCtx` (`14776a0`).
  - `shell.script` placement, `CRATER_RESULT:` NDJSON event emission, `systemd_unit` `plan --diff`, and `reboot_required` plan hint (`1ce0581`).
  - `--tags` / `--skip-tags` filtering, `template` `src:`/`content:` diff, and `RemoteCtx` forwarding for `reboot_and_wait` / `commit_confirmed` (`3fa1cb0`).
- **Build / CI / Docs**:
  - Local Docker Hub + Aliyun ACR image build/push (`scripts/docker-push-local.ps1`, `scripts/docker-push-local.sh`, `just docker-release`), `.github/workflows/ci.yml` (Linux + Windows), and optional `deploy` toggle on `release.yml` (`e6a8ded`, `2e9bd6b`).
  - Windows OpenSSH prerequisites guide, `CHANGELOG.md`, and runnable `examples/l3-plugin-demo/` (`019391e`, `ab0ef1c`).

### Fixed
- **crater-core**: `--become` file promotion now restores `0644` for new files (preserving existing modes on overwrite) instead of leaving `0600` from `/tmp` staging (`c58662c`).
- **crater-ir**: `template: { src: ... }` and `template: { content: ... }` now render templates instead of falling back to raw copy (`1a93f5b`).
- **crater-cli**: Discover L3 plugins before `destroy` and `procedure` (`5ae1412`), and isolate per-test `HOME` in `apply_cli` tests (`891c46f`).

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
