# diskseek

A standalone filename index and search tool for whole disks.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

English | [中文](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.zh-CN.md) | [日本語](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.ja.md) | [한국어](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.ko.md) | [Español](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.es.md) | [Français](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.fr.md) | [Deutsch](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.de.md) | [Русский](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.ru.md) | [Português (BR)](https://github.com/LingChen-tsjmdlc/diskseek/blob/main/docs/readme/README.pt-BR.md)

```powershell
diskseek search --text readme
```

## Features

- **Double-click and search** — A single Windows exe reuses or starts the index service, and the window follows the system light/dark theme.
- **Results as you type** — Paged results, column sorting, a type filter and a right-click menu to open or copy a path.
- **Every drive in one list** — All configured volumes share one index; Windows covers local fixed drives by default.
- **CLI and scripts included** — Seven actions for build, serve, search, status, rescan, shutdown and bench, over the same local channel.
- **Honest status** — Two-decimal progress, a live object count, and the collector mode, degradation reason and elevation state in `status`.
- **Open source and buildable** — MIT / Apache-2.0, with the desktop app and CLI sharing one codebase; CLI and service cover Windows, macOS and Linux, the desktop app is Windows for now.
- **Names only** — File contents are never read; this is not full-text search.

## Quick start

On Windows, double-click `diskseek-ui.exe`. It reuses a running index service,
or starts one in the background. You can type while the first index is being
built; results appear when it is ready. The window follows the Windows light
and dark theme without a restart. Closing the window leaves the index service
running.

From a terminal:

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build` writes the first index, `serve` keeps it fresh and answers queries, and
`search` connects to the running service. Without a running service, `search`
reports `SERVICE_NOT_RUNNING` instead of silently returning stale data.

## The seven actions

| Action     | What it does                                             |
| ---------- | -------------------------------------------------------- |
| `build`    | Walks the roots and writes an index snapshot             |
| `serve`    | Runs in the background, watches changes, answers queries |
| `search`   | Runs one query                                           |
| `status`   | Reports state, progress, index size and collector mode   |
| `rescan`   | Requests a fresh reconciliation                          |
| `shutdown` | Stops the resident service                               |
| `bench`    | Times repeated queries                                   |

Two more commands are **experimental** and only on Windows: `index-lab` builds
or inspects an on-disk SQLite index, and `serve-disk-preview` starts a separate
service that uses it. They use their own socket and data directory and do not
replace the default service.

## Configuration

The default file lives at `~/.diskseek/config.toml`. `~` means the current
user's home directory.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| Key                       | Default                             | Meaning                                              |
| ------------------------- | ----------------------------------- | ---------------------------------------------------- |
| `roots`                   | empty (Windows: local fixed drives) | Directories to index                                 |
| `excludes`                | `**/.git/**`, `**/node_modules/**`  | Patterns to skip                                     |
| `snapshot_path`           | `~/.diskseek/index/index.snap`      | Index snapshot, with an A/B slot                     |
| `socket_path`             | `~/.diskseek/diskseek.sock`         | Local channel between UI, CLI and service            |
| `service_record_path`     | `~/.diskseek/changes.log`           | Change journal outside the snapshot                  |
| `state_dir`               | `~/.diskseek/state`                 | Working state                                        |
| `reconcile_interval_secs` | `300`                               | Background reconciliation interval                   |
| `poll_interval_secs`      | `2`                                 | Poll interval for the fallback collector             |
| `low_priority`            | `true`                              | Put scan threads in Windows background mode          |
| `mft_first`               | `true`                              | Prefer the NTFS master file table for the first scan |
| `native_collector`        | `true`                              | Use OS change notifications                          |
| `index_extra_fields`      | `false`                             | Store size and modification time                     |
| `default_limit`           | `100`                               | Result page size                                     |

Use `--config <path>` to point at another file, and `--socket <path>` to attach
to an existing service without starting one.

## How the index stays fresh

The first scan prefers the Windows **master file table** (a quick list of names
the NTFS volume already maintains). File attributes are read in batches per
directory, and directory reading is layered and concurrent. If a volume cannot
be read that way, only that volume falls back to walking directories.

After that, each NTFS volume has its own **change journal**. A volume whose
journal is intact replays only what changed; a volume with a broken journal, a
swapped disk, or an unresolvable change rescans only its own roots. The journal
position is stored in the same snapshot as the index. On macOS the collector
uses file system events; on Linux it listens on mount points. `status` tells you
which collector is active through `collector_mode` and `degraded_reason`.

The executable requests `highestAvailable` on Windows. With enough rights it
reads the master file table; a standard user falls back to directory walking.
`status` reports the actual state in `elevated`.

## Status and errors

| Field or code         | Meaning                                                    |
| --------------------- | ---------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded` or `failed` |
| `fresh`               | Whether the index has caught up with change notifications  |
| `progress`            | Current stage and a two-decimal percentage                 |
| `file_count`          | Number of indexed objects, refreshed from the live index   |
| `SERVICE_NOT_RUNNING` | No resident service on the channel                         |
| `INDEX_BUILDING`      | The first index is not ready yet                           |
| `NEED_FULL_RESCAN`    | The journal can no longer prove a safe catch-up            |

More detail on fields and checks: [Interface notes](docs/接口说明.md).

## Windows desktop app

The window has a search box, a result table and a status bar. The result table
supports paging, sorting by column, a type filter (all / files / folders), and
a right-click menu to open or copy a path. The status bar shows the live object
count without reloading the table, so scrolling and selection survive indexing
updates.

Build it from source at the repository root:

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

The UI is a separate crate (`ui/`) that links the same `diskseek` library as
the CLI. It depends on `gpui-kit` 0.12.0.

## Building from source

| Need    | Version                                |
| ------- | -------------------------------------- |
| Rust    | edition 2024 (stable toolchain)        |
| Windows | MSVC build tools for the CLI and UI    |
| CMake   | Only for the UI's bundled dependencies |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

Offline builds and dependency rules are described in
[Build and contribution guide](docs/构建与贡献.md).

## Measured performance

Windows release build, same machine, `C:` on an SSD. The default mode avoids
disturbing foreground work; turning `low_priority` off runs at full speed.

| Scope              | Objects | Default | `low_priority = false` |
| ------------------ | ------- | ------- | ---------------------- |
| Home directory `~` | 1.711 M | 53.0 s  | 26.6 s                 |
| Whole `C:/`        | 2.450 M | 89.9 s  | 33.4 s                 |

With `low_priority = true`, the average system disk queue length during a scan
was 0.17, against 0.50 at normal priority and 0.00 when idle. These are
first-scan numbers; catch-up after a restart is much shorter when the journal
is intact.

## Project layout

```
src/
  core/       JSON, regex, progress, errors, local socket
  config/     configuration and data directory
  scan/       scanning, change records, collectors, volume groups
  index/      in-memory index, snapshot, on-disk index
  platform/   Windows / macOS / Linux specific code
  serve/      resident service and the disk-index preview
  main.rs     CLI
ui/           Windows desktop app
docs/         build guide and interface notes
```

## Documentation

- [Build and contribution guide](docs/构建与贡献.md) — setup, offline builds, benchmarks, acceptance
- [Interface notes](docs/接口说明.md) — configuration, progress and daily commands

## License

Dual licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT).
