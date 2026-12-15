<p align="center">
  <img src="packaging/diskmon.png" alt="diskMon Logo" width="88" height="88">
</p>

<h1 align="center">diskMon</h1>

<p align="center">
  <strong>See where your computer's memory goes.</strong><br>
  Every process grouped into workloads, mapped in a live treemap, with rule-based diagnostic alerts.
</p>

<p align="center">
  <a href="https://github.com/antcybersec/diskMon/releases/latest"><img src="https://img.shields.io/github/v/release/antcybersec/diskMon?color=f08a3c&label=release" alt="Latest Release"></a>
  <a href="https://diskmon.vercel.app"><img src="https://img.shields.io/badge/web_simulator-diskmon.vercel.app-f2ae3d" alt="Web Simulator"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey" alt="Platforms">
  <img src="https://img.shields.io/badge/built_with-Rust-orange" alt="Built with Rust">
</p>

<p align="center">
  <a href="#download">Downloads</a> •
  <a href="#walkthrough">Walkthrough</a> •
  <a href="https://diskmon.vercel.app">Interactive Simulator</a> •
  <a href="#what-it-does">Features</a> •
  <a href="#keyboard-shortcuts">Shortcuts</a> •
  <a href="#build-from-source">Build</a>
</p>

---

## Walkthrough

<p align="center">
  <a href="https://diskmon.vercel.app">
    <img src="packaging/diskmon-demo.gif" alt="diskMon Live Walkthrough Demo" width="100%">
  </a>
</p>

<p align="center">
  <em>Live process tree drill-down, memory treemap navigation, and memory leak diagnostics.</em><br>
  <strong><a href="diskkmon.mp4">▶ Watch Full 4K Video (60 fps)</a></strong> &nbsp;•&nbsp; 
  <strong><a href="https://diskmon.vercel.app">🌐 Try the Live Interactive Simulator</a></strong>
</p>

---

## Download

| Platform | Download |
| --- | --- |
| macOS 11+ (Apple Silicon and Intel) | [diskMon-macos-universal.dmg](https://github.com/antcybersec/diskMon/releases/latest/download/diskMon-macos-universal.dmg) |
| Windows 10 and 11 (64-bit) | [diskMon-windows-x64.exe](https://github.com/antcybersec/diskMon/releases/latest/download/diskMon-windows-x64.exe) |
| Linux x86_64, any distro | [diskMon-linux-x86_64.AppImage](https://github.com/antcybersec/diskMon/releases/latest/download/diskMon-linux-x86_64.AppImage) |
| Ubuntu 22.04+ / Debian 12+ | [diskMon-linux-amd64.deb](https://github.com/antcybersec/diskMon/releases/latest/download/diskMon-linux-amd64.deb) |

The apps are not code-signed yet, so your system asks you to confirm the first launch:

- **macOS:** open the `.dmg`, drag diskMon to Applications and open it. When macOS blocks it, go to **System Settings → Privacy & Security** and click **Open Anyway**.
- **Windows:** if SmartScreen warns you, click **More info → Run anyway**. It is a single `.exe` with nothing to install.
- **Linux (AppImage):** `chmod +x diskMon-linux-x86_64.AppImage` and run it. If it doesn't start, run it with `--appimage-extract-and-run`.
- **Linux (.deb):** `sudo apt install ./diskMon-linux-amd64.deb`, then open diskMon from your app menu or run `diskmon`.

## What it does

- **Groups processes into apps.** Helpers are folded into the app bundle they belong to, and about 45 well-known workloads are recognised: browsers, IDEs, AI coding agents (Claude Code, Codex and MCP servers), dev servers (Next.js, Vite, Node.js), language servers, Docker, WSL, Ollama, databases, build tools, Java and system processes. Dev tools are split per project, such as "Next.js · shop" or "Claude Code · diskMon", and the shells and helpers they start count towards them. You can [add your own rules](#your-own-grouping-rules).
- **Nested treemap.** Each app is a tile with its processes inside. Size it by memory, CPU or disk I/O, zoom into any app, and filter by name.
- **Alerts that say what to do.** Every alert comes with a suggested action:
  - an app using 25% or more of your RAM (critical at 40%);
  - a memory spike: an app's share of RAM rising by 10 points or more within 3 minutes (critical at 20);
  - steady growth: memory climbing at a steady pace for a minute or more, with its rate and how soon it would use up the memory still available. Other growth of at least 500 MB (or 3% of RAM, if more) within 5 minutes is flagged with the time of the biggest jump;
  - memory pressure of 75% or more, naming the apps that grew the most (by how much, and since when) and the largest ones. On Linux diskMon also reads real memory pressure from `/proc/pressure/memory` and alerts when tasks spend 10% or more of their time waiting for memory;
  - sustained CPU at a full core or more for about 30 seconds, and 30 or more new processes in about 20 seconds.

  Loading isn't a problem: a process that just started, whether it opens an app or joins one already running, gets 2 minutes to load before its memory counts towards a spike or growth, and an app you just opened isn't checked for CPU or new processes for those 2 minutes either. The share of RAM and memory pressure alerts still apply straight away.
- **Worth a look.** A short list of the apps most worth checking right now, with the reason.
- **Memory meter.** Used, cached and free memory, swap and memory pressure; on macOS also wired and compressed memory, and on Linux memory stalls.
- **Its own cost, on show.** The footer shows diskMon's own CPU and memory, measured like every other app. See [Overhead](#overhead).
- **Reports.** Export a Markdown incident report to your Downloads folder, with alerts, suggested actions and your home folder path redacted.
- **Recording and timeline.** While diskMon runs, also with its window closed, it records memory use and alerts. The timeline shows the biggest apps over the last hour, day or week, and what was running at any moment. See [Recording and timeline](#recording-and-timeline).

Everything is collected and analysed on your computer. diskMon makes no network connections. To tell dev tools apart it reads the working folder of your own command-line processes and the command line of runtimes such as node, python and java. These stay in memory: they are never shown, recorded, kept in history or written to reports.

### Your own grouping rules

Put rules in `groups.toml` in diskMon's config folder. They are checked before the built-in rules, so they can also override them:

| OS | File |
| --- | --- |
| macOS | `~/Library/Application Support/diskmon/groups.toml` |
| Linux | `~/.config/diskmon/groups.toml` |
| Windows | `%APPDATA%\diskmon\groups.toml` |

```toml
[[group]]
key = "billing_api"
name = "Billing API"
category = "DevServer"
args = ["billing-server.js"]   # part of the command line of node, python, java…

[[group]]
key = "renderfarm"
name = "Render farm"
category = "UserApplication"
exact_names = ["blender"]
by_project = true              # one group per working folder
```

A rule matches on `names` (part of the process name), `exact_names`, `paths` (part of the executable's path) or `args`, all case-insensitive. `by_project = true` splits it per project folder, and `children = true` adds its unrecognised child processes. The [built-in rules](crates/resource-core/src/grouping/builtin_rules.toml) show every option and the categories. diskMon reads the file when it starts; if it can't use it, the header says why and the built-in rules apply.

### Recording and timeline

Every 2 seconds diskMon records the memory available, memory pressure, swap used and, on Linux, memory stalls. For each app using at least 10 MB or 1% CPU (up to 60 apps) it records the app's memory, CPU and number of processes; the rest are added up as "Other apps". Alerts are recorded too, the same alert at the same severity at most once every 5 minutes.

Older data is kept in less detail: the 2-second samples for an hour, 1-minute averages for 24 hours and 10-minute averages for 14 days. The file is kept under 50 MB by deleting the oldest data first; two weeks of 60 apps per sample come to about 15 MB, so this rarely happens. While diskMon runs, SQLite also keeps a write-ahead log of up to about 4 MB next to it.

| OS | File |
| --- | --- |
| macOS | `~/Library/Application Support/diskmon/history.sqlite3` |
| Linux | `~/.local/share/diskmon/history.sqlite3` |
| Windows | `%LOCALAPPDATA%\diskmon\history.sqlite3` |

To clear the history, quit diskMon from its menu (and stop `resource-cli record`), then delete `history.sqlite3` and any `history.sqlite3-wal` and `history.sqlite3-shm` next to it; deleting it while diskMon runs doesn't clear it. The file holds only app names, their ids (the rule name, plus the project folder's name for dev tools), categories, alert titles and numbers: never command lines, paths or working folders, which can hold secrets such as API keys.

**Closing the window keeps diskMon recording.** It stays in the menu bar on macOS and in the tray on Windows and Linux, with a menu to show the window again, pause or resume recording, and quit. On macOS closing minimises the window, so clicking diskMon in the Dock also brings it back; on Windows and Linux it hides it. Pausing live updates with `p` only freezes the view; recording carries on. On Linux the tray needs a desktop that shows StatusNotifierItem icons, such as KDE Plasma, or GNOME with the AppIndicator extension; without one, and on Wayland, which doesn't let apps hide or restore their windows, closing the window quits diskMon as before.

Only one diskMon records at a time. A second copy of the app says so and runs without recording, trying again every minute; `resource-cli record` refuses to start while the app is recording.

**The timeline** (press `t` or click Timeline) draws the memory of the 8 biggest apps over the last 1 hour, 24 hours or 7 days, coloured by category, with alerts as markers along the top. The hour uses the 2-second samples, the day 1-minute averages and the week 10-minute averages, so the latest minutes of the day and week appear once their average is written. Hover to read the values at a moment, click to see that moment's top apps and the alerts around it, and click an app to show only its line. It reloads every 10 seconds.

The terminal can do the same without the app:

```sh
resource-cli record                        # record until Ctrl-C, into the same file, while the app isn't open
resource-cli history                       # biggest apps and alerts of the last 24 hours
resource-cli history --last 7d --app chrome
```

`history` lists each app's average and peak memory, ranked by memory × time, and the alerts. Both take `--db PATH` to use another file.

### Keyboard shortcuts

| Key | Action |
| --- | --- |
| click / Enter | Select / zoom into the selected app |
| Backspace | Back to all apps |
| `/` | Filter by name |
| `1` `2` `3` | Size by memory, CPU, disk I/O |
| `p` | Pause live updates |
| `e` | Export report |
| `t` | Timeline |
| Esc | Clear filter, then selection, then zoom. In the timeline: clear the moment, then the app, then go back |

## Overhead

Measured on a Mac mini (M4, 10 cores, 16 GB, macOS 26.6), over 6 minutes so the 5-minute history fills up. CPU is a share of one core, so 1% of one core is 0.1% of this machine.

| What | Processes | CPU | Memory | Time per sample |
| --- | --- | --- | --- | --- |
| Sampling, grouping and alerts (`resource-cli bench`) | 284 | 0.4% | 20 MB | 8.7 ms median, 10.7 ms p95 |
| The same with 500 extra processes (`bench --spawn 500`) | 780 | 0.7% | 41 MB | 14.3 ms median, 17.1 ms p95 |
| The same, recording every sample (`bench --record`) | 302 | 0.5% | 23 MB | 9.5 ms median, 11.3 ms p95, of which recording 0.2 ms median |
| The desktop app with its window open | 284 | 1.2% | 154–168 MB | — |

The desktop app's memory is mostly the GPU memory macOS sets aside to draw its window: about 110 MB of 152 MB in `footprint`. The sampling work itself is the first row, and its memory grows with the number of processes because the 5-minute history keeps 150 samples. The app's footer shows these figures live for your own machine.

Recording was measured later the same day, with more processes running; a run without recording right after it took 0.5% CPU, 22 MB and 9.2 ms, so recording adds well under a millisecond per sample and no measurable CPU or memory. Its database grew by 0.1 MB in those 6 minutes. With 60 apps in every sample, the full two weeks of history come to about 15 MB.

To measure on your machine:

```sh
cargo run --release -p resource-cli -- bench                 # 6 minutes at the app's 2-second refresh
cargo run --release -p resource-cli -- bench --spawn 500     # with 500 extra idle processes
cargo run --release -p resource-cli -- bench --record        # also recording, into a temporary database
```

## Build from source

Requires a stable Rust toolchain and a C compiler, which builds the SQLite that diskMon records into. On Linux, also install the X11/Wayland headers:

```sh
sudo apt install libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev
```

```sh
cargo run --release -p resource-ui    # desktop app
cargo run --release -p resource-cli   # one-shot report in the terminal
cargo run --release -p resource-cli -- bench   # measure diskMon's own overhead (see Overhead)
cargo run --release -p resource-cli -- record  # record without the app (see Recording and timeline)
cargo run --release -p resource-cli -- history # what was recorded
cargo test --workspace
```

`scripts/package-macos.sh` builds the universal `.dmg`; `scripts/package-linux.sh` builds the AppImage and `.deb` (needs `cargo-deb`). Releases are built by `.github/workflows/release.yml` when a `v*` tag is pushed.

### Workspace

| Crate | Purpose |
| --- | --- |
| `resource-core` | Data model, app grouping and its rules, treemap layout, history, alert rules, the sampling pipeline, report export |
| `resource-platform` | Process and memory collection: libproc and Mach on macOS, `sysinfo` and `/proc/pressure` on Windows and Linux |
| `resource-store` | The recording: SQLite with averaging, retention and the size cap |
| `resource-ui` | The desktop app (egui), its timeline and its menu bar or tray icon |
| `resource-cli` | Terminal report, recording, history and overhead benchmark |

## License

MIT
