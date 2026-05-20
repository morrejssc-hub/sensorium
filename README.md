# sensorium

Local-first multi-source life-signal collector. Captures signals
(monitor-level screenshots, focused-window events, and hotkey-driven
quickcaptures from the desktop shell) into an append-only local spool,
then fans them out to one or more sinks (filesystem, optionally S3 or an
HTTP backend). Ships with a minimal web viewer for the filesystem sink.

See [docs/DESIGN.md](docs/DESIGN.md) for the architecture and the longer rationale. Other notes live under [`docs/`](docs/).

Binaries:

- `sensoriumd`           — the capture daemon
- `sensorium-view`       — local web viewer over an fs-sink directory (axum HTTP, open in browser)
- `sensorium-view-tauri` — desktop viewer (Tauri WebView around the same SPA); lives in the `tauri-viewer` workspace member

## Build from source

Prerequisites: a recent stable Rust toolchain (`rustup` recommended).

```bash
cargo build --release --bin sensoriumd --bin sensorium-view
```

The default feature set is
`source-screenshot,source-active-window,source-quickcapture,viewer`.
`sink-s3` and `sink-backend` are off by default and can be enabled with
`--features sink-s3,sink-backend`. To compile a slimmer build (e.g. just
the viewer, or a single source), pass `--no-default-features` and pick
the features you want explicitly.

### Linux system deps

The screenshot source (`xcap`) and a couple of transitive crates need:

```
pkg-config clang
libwayland-dev libxkbcommon-dev
libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev libxcb-xfixes0-dev
libpipewire-0.3-dev libspa-0.2-dev
```

On Debian/Ubuntu:

```bash
sudo apt-get install -y pkg-config clang \
  libwayland-dev libxkbcommon-dev \
  libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev libxcb-xfixes0-dev \
  libpipewire-0.3-dev libspa-0.2-dev
```

### Desktop viewer (Tauri) on Linux

`sensorium-view-tauri` wraps the same SPA in a native WebView. Building it
adds WebKitGTK / GTK3 / libsoup / dbus system deps on top of the screenshot
ones above.

Debian/Ubuntu:

```bash
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev \
  libdbus-1-dev libglib2.0-dev libssl-dev librsvg2-dev \
  libayatana-appindicator3-dev patchelf
```

Fedora:

```bash
sudo dnf install -y webkit2gtk4.1-devel gtk3-devel libsoup3-devel \
  dbus-devel glib2-devel openssl-devel librsvg2-devel \
  file-devel libappindicator-gtk3-devel patchelf
```

Build & run:

```bash
cargo build --release -p sensorium-tauri-viewer
./target/release/sensorium-view-tauri /path/to/fs-sink
# or via env var:
SENSORIUM_FS_ROOT=/path/to/fs-sink ./target/release/sensorium-view-tauri
```

To produce an installable bundle (.deb / AppImage):

```bash
cargo install tauri-cli --version '^2'
cd tauri-viewer
cargo tauri build       # bundles land in ../target/release/bundle/
```

(Add `"rpm"` to `bundle.targets` in `tauri-viewer/tauri.conf.json` if you
also want an `.rpm`.)

Note: `tauri-viewer/icons/icon.png` is a 1×1 placeholder. Replace it (or
run `cargo tauri icon path/to/source.png` to generate a full icon set)
before shipping a real build.

### Quickcapture hotkey

While `sensorium-view-tauri` is running it registers a global hotkey
(**Ctrl+Alt+Q**). The popup that opens reads the system clipboard:

- Clipboard contains an image → previews it; submit forwards the bytes to
  the daemon's quickcapture endpoint (no full-screen capture).
- Clipboard is empty / non-image → the popup falls back to asking the
  daemon for a fresh full-screen shot.
- The note field (optional) rides along on whichever shot is emitted, or
  is stored as a standalone `quickcapture.note` envelope if you uncheck
  "include image" and only type text.

Submit with `Enter`, newline with `Shift+Enter`, cancel with `Esc`. The
popup POSTs to `<base>/capture`, where `<base>` defaults to
`http://127.0.0.1:7733`. To point it elsewhere, set
`SENSORIUM_QUICKCAPTURE_URL` to the **base URL only** (e.g.
`http://192.168.1.10:7733`) — the client appends `/capture` itself.

## Windows

Pre-built Windows binaries are not currently published — please build from
source. The native screenshot path uses Win32 APIs (via the `windows` crate)
and `rusqlite` is statically linked, so no extra runtime libraries are
needed on the target machine.

### 1. Install the toolchain

Install Rust via [rustup](https://www.rust-lang.org/tools/install). The
default MSVC toolchain works; you also need the
**"Desktop development with C++"** workload from the Visual Studio Build
Tools (the rustup installer will prompt for it).

```powershell
rustup default stable
rustup target add x86_64-pc-windows-msvc   # usually already the default
```

### 2. Build

From a `cmd` or PowerShell prompt in the repo root:

```powershell
cargo build --release --bin sensoriumd --bin sensorium-view
```

(The default features above pull in all three sources plus the viewer.
Use `--no-default-features --features source-screenshot,viewer` if you
want a stripped-down build.)

The two binaries will land in `target\release\`:

```
target\release\sensoriumd.exe
target\release\sensorium-view.exe
```

### 3. Configure

Copy `config.toml.example` to `config.toml` and adjust the paths. The
example uses Linux-style locations under `~/.local/share/sensorium`; on
Windows you probably want something under `%LOCALAPPDATA%`:

```toml
[spool]
db_path   = "C:/Users/<you>/AppData/Local/sensorium/spool.sqlite"
blob_root = "C:/Users/<you>/AppData/Local/sensorium/blobs"

[sinks.fs]
enabled = true
path = "C:/Users/<you>/AppData/Local/sensorium/fs-sink"
id = "fs"
```

Forward slashes work fine in TOML on Windows. `~` is also expanded
(`USERPROFILE`), but a fully-qualified `%LOCALAPPDATA%` path is clearer.

### 4. Run

```powershell
target\release\sensoriumd.exe config.toml
```

Stop with `Ctrl-C`. The daemon writes a SQLite spool plus blobs under the
paths configured above, and the fs sink mirrors delivered envelopes into
its own directory.

To browse the captured frames:

```powershell
target\release\sensorium-view.exe "C:\Users\<you>\AppData\Local\sensorium\fs-sink" --port 8765
```

Then open <http://127.0.0.1:8765/> in a browser.

### 5. Desktop viewer (Tauri) on Windows

`sensorium-view-tauri` uses the system **WebView2** runtime, which is
preinstalled on Windows 11 and on up-to-date Windows 10. If it's missing,
grab the Evergreen installer from Microsoft once. No GTK / libsoup setup is
needed on Windows — the MSVC + "Desktop development with C++" toolchain
from step 1 is enough.

Build:

```powershell
cargo build --release -p sensorium-tauri-viewer
```

The bin lands at `target\release\sensorium-view-tauri.exe`.

Run (fs-sink root as the first argument or via env):

```powershell
target\release\sensorium-view-tauri.exe "C:\Users\<you>\AppData\Local\sensorium\fs-sink"
# or:
$env:SENSORIUM_FS_ROOT = "C:\Users\<you>\AppData\Local\sensorium\fs-sink"
target\release\sensorium-view-tauri.exe
```

To produce an installer (MSI/NSIS):

```powershell
cargo install tauri-cli --version "^2"
cd tauri-viewer
cargo tauri build       # bundles land in ..\target\release\bundle\
```

Replace the placeholder icon (`tauri-viewer\icons\icon.png`) before
shipping a real build — see the Linux section for `cargo tauri icon`.

### Windows notes

- On multi-monitor setups `xcap` captures each monitor; the screenshot
  source picks the primary by default.
- DPI scaling is handled by the OS; captured images are pixel-accurate at
  the monitor's native resolution.
- Antivirus / SmartScreen may flag a freshly-built unsigned `.exe` the
  first time it runs — that's expected for unsigned local builds.

## macOS

Untested but should build via `cargo build --release` with the default
toolchain. Screen capture will prompt for the **Screen Recording**
permission the first time `sensoriumd` runs.

## Configuration reference

See `config.toml.example` for the full set of options and inline comments.

## License

Dual-licensed under MIT or Apache-2.0 at your option.
