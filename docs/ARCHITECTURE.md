# GitKwaken architecture

GitKwaken's one rule: **the UI thread never touches the repository.** It renders immutable
snapshots that background threads publish, and it asks for anything expensive (diffs, commit
details, searches) through non-blocking loaders that answer `Loading` until the result is ready.

## Crates

```
gk-app ──► gk-core ──► gk-status ──► gk-cli
  │           │  └────► gk-graph
  │           └───────► gk-diff
  ├──► gk-lore ──► gk-core / gk-status / gk-diff / gk-cli
  ├──► gk-dx11      (window + D3D11 renderer; eframe fallback off Windows)
  ├──► gk-settings  (TOML settings + per-repo UI state)
  ├──► gk-askpass   (credential prompts from git/ssh into the GUI)
  └──► gk-update    (self-update)
gk-bench ──► gk-core / gk-status / gk-graph   (measurements on real repos)
```

| Crate | Responsibility |
|---|---|
| `gk-cli` | Spawns the system `git` (blocking or line-streaming), parses progress, cancellation via Windows job objects, global log of executed commands (git console). |
| `gk-status` | Status data model, gitoxide and git-CLI engines, incremental merge of partial results, file-system watcher. |
| `gk-graph` | Topological, date-ordered sort and lane assignment on dense `u32` commit indices (git.git: 1.7 MB). |
| `gk-diff` | Display diffs, word-level highlighting, partial patches, in-process line staging. |
| `gk-core` | `Repo` (refs, history, ops, advanced features) and `Session` (threads + snapshots). |
| `gk-lore` | Lore repositories: `Lore` (one `lore --json` process per call), `LoreSession` (threads + snapshots). |
| `gk-dx11` | Event-driven winit loop, Direct3D 11 flip-model swap chain, WARP fallback, device-lost recovery. |
| `gk-update` | Update manifest check, SHA-256-verified download, exe self-replace. |
| `gk-app` | `gitkwaken.exe`: tabs, views, dialogs. Also the askpass helper when launched by git. |

### Deviations from the design document

- **Object reads in process first; the long-lived `git cat-file --batch` is the fallback.**
  Blobs, trees and commits are read through gitoxide (`gix`, one handle per thread): it
  reads packs and the commit-graph directly and is 4.7x faster per object than the pipe
  (`gk-bench objects`, `docs/BENCHMARKS.md`). The design's reader exists as
  `gk_cli::CatFile` (one `git cat-file --batch-command` process: `--batch` and
  `--batch-check` replies, restarted when it dies, killed on drop) behind a per-repository
  pool of up to 4. `Repo::find_object` / `find_commit` / `find_tree` and the `content`
  readers (blobs, `<tree>:<path>`, tree diffs with rename detection, commit details,
  history row metadata) fall back to it whenever gitoxide fails to read an object, and
  `GITKWAKEN_OBJECT_READER=cli` (or `Repo::with_object_reader(ObjectReader::Cli)`) routes
  every such read through it; Optimize › Diagnostics shows the active reader. A repository
  gitoxide cannot open at all (SHA-256 object format: gix 0.89 is built SHA-1-only) fails in
  `Repo::open`, before any fallback. The git CLI stays the tool for writes, network and
  anything with filters git must run (LFS, `ident`, `working-tree-encoding`).
- **Status engine.** The default full scan is `git status --porcelain=v2` (faster on Windows
  with `core.fscache`, and it talks to the fsmonitor daemon); the gitoxide engine is an
  option. The watcher fast path always works in process on the gix index.
- **UI toolkit.** egui on a custom Direct3D 11 host (`gk-dx11`) instead of GPUI — decided after the M0 spike and recorded in the design doc (no longer a deviation from the approved plan).
- **Packaging.** The release (`packaging/build-release.ps1`, `.github/workflows/release.yml`)
  ships a portable zip (also the self-update payload, with `update.json`), an Inno Setup
  installer and a WiX v6 MSI (`packaging/wix/gitkwaken.wxs`), plus winget manifests. Both
  installers are per-user (`%LOCALAPPDATA%\Programs\GitKwaken`, HKCU context menu and App
  Paths) because the self-updater swaps `gitkwaken.exe` in place and needs a user-writable
  folder; the MSI has no per-machine variant, so no "disable self-update" marker is needed.
  cargo-dist 0.33.0 is configured (`dist-workspace.toml`) and builds the zip + sha256, but it
  is not the release pipeline and its own `msi` installer is not enabled: dist generates MSIs
  only through cargo-wix with a WiX v3 template (per-machine Program Files + PATH; "WiX v4
  isn't yet supported"), which would be a second, conflicting installer definition. dist's
  GitHub CI is not generated either: it always writes `.github/workflows/release.yml` (tag
  push), which would replace or race ours.
  The MSI's Explorer integration (folder verbs, App Paths) is written by `gitkwaken.exe
  --register-shell-integration [--context-menu]` from deferred, impersonated custom actions
  (`crates/gk-app/src/shell_integration.rs`), and removed by `--unregister-shell-integration`
  before RemoveFiles. On Windows 11 Insider build 26300 every registry and file write made
  from inside the msiexec session to these exact keys was dropped (other key names and the
  Inno installer were fine), so the app also re-creates them on start when
  `HKCU\Software\GitKwaken\Installer` says it was installed by the MSI with the context menu.
- **Linux packaging.** A second job in `release.yml` builds
  `GitKwaken-<ver>-x86_64-linux.tar.gz` with `packaging/build-linux.sh` on `ubuntu-22.04`, the
  oldest hosted runner, so the binary only needs glibc 2.35 and runs on newer distributions
  (Manjaro/Arch included). The tarball holds `gitkwaken` (debug info stripped), the licenses,
  `THIRD-PARTY-LICENSES.txt` (`scripts/third-party-licenses.ps1 -Target
  x86_64-unknown-linux-gnu`, run with `pwsh`), `gitkwaken.desktop` and hicolor icons 16-512 px.
  The binary links only glibc/libgcc; winit and wgpu `dlopen` X11/Wayland, xkbcommon and
  Vulkan or EGL at run time. The same job writes a `PKGBUILD` (`packaging/arch/PKGBUILD` with
  the version and tarball checksum filled in) that is attached to the release next to the
  tarball; a separate `publish-linux` job uploads both after the Windows job has created the
  release, since two jobs creating one release in parallel race. The window's Wayland app id /
  X11 `WM_CLASS` is `gitkwaken` (`gk_dx11::Options::app_id`), matching the desktop file, so
  docks show the right icon. CI (`ci.yml`) builds the same tarball on every push, launches it
  under Xvfb with Mesa software rendering (`scripts/linux-smoke.sh`: first frame with history
  rows, 10 s alive, close by `WM_DELETE_WINDOW` with exit 0 and settings saved, restart with
  the tab restored, `SIGTERM`), then builds and installs the `PKGBUILD` with
  `makepkg`/`pacman` in an `archlinux` container and runs the same test on the installed
  package. `release.yml` also has a `dry_run` dispatch input that builds every package from a
  branch as workflow artifacts without publishing.
  No self-update on Linux (or macOS): the in-app updater is off
  (`update::SELF_UPDATE = cfg!(windows)`), Help › Check for updates points to the package
  manager / release page, and `update.json` stays Windows-only. A Linux channel would need a
  second manifest and a tar.gz swap, and would fight package managers that own `/usr/bin`.

## Threads

One `Session` per open repository tab. Per session:

```
            file system                       user actions (dialogs, buttons)
                 │                                         │
          ┌──────▼──────┐  watch::Event       ┌────────────▼───────────┐
          │  gk-watch   │────────────┐        │        gk-ops          │
          │ (gk-status) │            │        │ serialized op queue:   │
          └─────────────┘     ┌──────▼─────┐  │ commit, fetch, push,   │
                              │ gk-events  │  │ rebase... one at a     │
                              │ → Refresh  │  │ time, cancellable,     │
                              └──────┬─────┘  │ streams last line      │
                                     │        └───────┬──────┬─────────┘
                              ┌──────▼──────┐         │      │ refresh after op
                              │ gk-refresh  │◄────────┼──────┘
                              │ status/refs │         │
                              │ /history    │         │
                              └──────┬──────┘         │
                                     │ write          │ write (op progress, messages)
                              ┌──────▼────────────────▼──┐
                              │  RwLock<Snapshot>        │  Arc<Status>, Arc<Refs>,
                              │  (generation counter)    │  Arc<History>, op, messages
                              └──────────────┬───────────┘
                                             │ clone (cheap: Arcs)
       rayon pool ──────────────┐     ┌──────▼──────┐
       diffs, commit details,   │────►│  UI thread  │ egui frame: reads snapshot,
       commit metas, search     │     │  (gk-dx11)  │ lays out visible rows only
       (results into Load<T>    │◄────│             │ requests Load<T> values
        slots + repaint)        │     └─────────────┘
```

- **UI thread** (`gk-dx11` event loop, egui). Each frame calls `Session::snapshot()`, which clones
  a struct of `Arc`s under a read lock, so it never waits on git. Lists and the graph only build
  the rows that are on screen. The loop is event driven: an idle window sleeps until input or a
  `request_repaint` from a worker.
- **`gk-refresh`** drains and coalesces `Refresh` requests (full status, specific worktree paths,
  refs, history), runs them, and swaps new `Arc`s into the snapshot. A newer full-status request
  interrupts one that is still running.
- **`gk-ops`** runs mutating operations strictly one at a time (`run_op` / `run_index_op`), with a
  `CancelToken`, progress (`last_line`) published into the snapshot, and conflict detection.
  Finishing an op schedules the refreshes it needs.
- **`gk-watch`** (in `gk-status`) turns raw OS notifications into debounced events: worktree paths
  (re-check only those), `.git` changes (index / refs / HEAD / state), or `Overflow` when a burst is
  too large (one full refresh). **`gk-events`** maps those events to `Refresh` requests.
- **rayon pool**: lazily computed values: file diffs (keyed by target + `status_gen` + options),
  commit details, history search, and batches of commit metadata for visible graph rows. Each
  `Load<T>` slot holds a ticket, so a stale result (user already moved on) is dropped; completion
  calls the repaint callback.
- **`gk-syntax`** (per shown diff, `views/diff/syntax.rs`): syntax highlighting of the visible
  lines only. The diff body publishes its visible line range (± 200 lines) each frame; the worker
  highlights the 128-line windows of the hunks it intersects (visible ones first), resuming from
  parser checkpoints saved at window boundaries, and hands spans back in batches that the UI merges
  (repaint per batch). A jump far into a huge hunk first shows provisional colors (parse from a
  fresh state) while the exact forward parse catches up; the forward parse yields to a newer
  scroll at each window. The worker exits when the wanted range is done and is restarted on demand;
  a replaced diff stops it. `gk-syntax-warm` loads the syntax of a file type while its diff loads.

App-wide (not per session):

- **askpass** (`gk-askpass`): a loopback TCP server (`askpass-accept`, one `askpass-conn` per
  prompt). git/ssh launch `gitkwaken.exe` as `GIT_ASKPASS`/`SSH_ASKPASS`; that process forwards the
  prompt to the GUI, which shows a dialog and returns the answer.
- **update check** (`gk-update`): one short-lived background thread at startup (`check`), and
  `download_and_stage` when the user accepts; `apply_on_exit` runs after the window closes.

## Data flow of a typical action

1. User clicks *Stage* on a hunk. The view builds a partial patch with `gk-diff` and calls
   `session.run_index_op(...)`.
2. `gk-ops` applies it, then requests a status refresh for the touched paths.
3. `gk-refresh` recomputes just those paths, merges them into a new `Arc<Status>`, bumps
   `status_gen` / `generation`, and calls repaint.
4. The next UI frame sees the new snapshot; the diff for the selected file has a new cache key
   (`status_gen`), so it is recomputed on the rayon pool and shown as soon as it lands.

## Lore repositories

Lore is another version control system, not another git backend: a tab is either
`Tab::Git(RepoTab)` or `Tab::Lore(LoreTab)` (`crates/gk-app/src/tab.rs`), and nothing in the git
path asks which one it is. The Lore views (`crates/gk-app/src/lore/`) reuse the widgets: file
lists, diff view, table, toolbar buttons, dialogs. `gk_lore::wants_lore` decides when a folder is
opened; `.git` wins.

- `gk_lore::Lore` runs the command line tool with `--json --non-interactive` and reads one event
  per line. The exit code decides about success; unknown events and fields are ignored, missing
  ones read as empty. Paths go through a targets file, so their number does not matter.
- `gk_lore::LoreSession` has one thread for local state (`--offline`), one for the server (status,
  branches, locks: on open, after operations, on request and every "auto fetch" interval) and one
  for write operations. A server that is down therefore never delays the status. Diffs and
  revision details load lazily, as in `Session`.
- A fourth thread keeps `lore notification subscribe` running (`Lore::listen`) and asks the server
  again on its notices; while it runs (`LoreSnapshot::live`) the interval is not used. A lost
  connection is tried again after 2 to 60 seconds, and ends a check of the server that still
  runs: such a command can hang. The process ends with the tab and the app.
- `LoreSession::unmergeable` tells which changed files cannot be merged and what decided it.
  `lore file unmergeable show` fails for all paths when one is not in the staged revision, so
  deleted and unstaged new files are left out (`unmergeable::has_rule`). `lore/unmergeable.rs` has
  the badge, the menu and the row about locks; it never locks anything without a click.
- `gk_lore::View` is what `.lore/view` says: everything, some folders with exceptions, or rules
  that are not shown as folders. The folder tree (`lore/folders.rs`) reads each folder with
  `repository dump` when it is opened; before a clone it reads a temporary `clone --bare`, which
  has the tree but no files. Lore's `clone --root-file` is not used: nothing in such a copy says
  that it is partial, and `status` reports every other file as deleted. For the same reason
  "Stage all" asks first when it would stage 50 or more deletions.
- `lore/keep.rs` turns chosen files into a view: `file dependency list` finds what they need
  (before a clone in a temporary `clone --bare`), and the view names every one of them. Lore
  leaves out what a view does not name, so new files in such a copy are not seen.
- The protection of a branch is metadata of the branch (`protect`). No notice tells about it, so
  `gk_lore::branches::Protection` asks again: for the current and new branches in every round, for
  all of them now and then and after a change made here.
- Revisions go to Lore as hashes, never as numbers: numbers are counted per branch.
  `revision restore` commits and pushes in one step, so its dialog checks first that the branch is
  the same here and on the server. `revision amend` is offered only for the newest revision while
  it is not on the server.
- A server answers `branch list` for everybody from one read of its store for a second
  (`gk_lore::client::LIST_SHARED`), so a list can miss what was pushed just before. The session
  reads the branches once more after that time, and `Lore::amend` asks for single branches with
  `branch info`, which is always current.
- Lore keeps no state of a bisect: it only goes to the middle of a range. The range lives in the
  tab (`lore/revision_ops.rs`) and is gone with it.
- Nothing is committed on top of missing tracked folders
  (`gk_lore::revisions::in_missing_folders`): after a merge, revert or cherry-pick Lore could
  delete them for everybody. New folders without files to commit are left out of `Files`, except
  staged ones and those of a merge; deleted tracked folders stay, as this rule needs them.
- Workspaces (`lore/workspaces.rs`) are Lore's instances. `instance clone --dry-run --allow-copy`
  tells what a new one costs; moving and deleting run from the parent folder, after the tab is
  closed and `gk_lore::client::wait_idle` saw the last command there end.
- `gk_lore::tool` decides which program runs (`GITKWAKEN_LORE`, Settings, own copy, `PATH`) and
  names the one release that may be downloaded, with its SHA-256. `gk_update::install_files`
  downloads and verifies it; the folder appears complete or not at all.
- An operation refused for want of a login is parked (`LoreSnapshot::waits_for_login`); the login
  dialog runs `lore login --no-browser`, opens the page itself, and `login_finished` runs the
  operation again, once. Operations are therefore `FnMut` and must not repeat finished steps.
- Tests: recorded output in `crates/gk-lore/tests/fixtures`, `crates/gk-lore/tests/server.rs` and
  `scripts/run-e2e-lore.sh` against a real server on 127.0.0.1. `scripts/fetch-lore.sh` downloads
  the tools into `target/lore-bin`; without them these tests are skipped, and
  `GITKWAKEN_REQUIRE_LORE=1` (CI) makes that a failure. The login runs against a small OpenID
  provider of the tests (`crates/gk-lore/tests/issuer`).

## Rendering

`gk-dx11` hosts egui on a winit window with a Direct3D 11 flip-model swap chain (legacy blit model
as fallback, WARP if no hardware device, full re-creation on device loss). Measured: 117 FPS with
vsync (display-limited) and > 900 FPS unlocked on a 1M-row list. Off Windows the same `Options` /
`run` API is implemented on top of `eframe` (wgpu: Vulkan, else OpenGL/EGL; X11 or Wayland).

## Self-update

`update.json` (published with every GitHub release by `packaging/build-release.ps1`) holds
`version`, `notes`, `url` and `sha256` of the portable zip. The app compares semver, downloads
to `%TEMP%\gitkwaken-update`, verifies the hash, extracts `gitkwaken.exe`, and on exit renames the
running exe to `gitkwaken.exe.old` (allowed while running), moves the new one in, and deletes
`.old` on the next start (`cleanup_old`). Windows only; see Linux packaging above.
