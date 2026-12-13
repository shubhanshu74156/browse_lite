<p align="center">
  <img src="crates/shell/assets/logo-256.png" width="96" alt="Browse Lite logo">
</p>

<h1 align="center">Browse Lite</h1>

<p align="center">A web browser for Windows and Linux that keeps memory use low.</p>

Browse Lite shows pages with the system's web engine: Microsoft Edge's (WebView2) on
Windows, WebKitGTK on Linux. Unlike a normal browser, it doesn't keep every tab running:
only a few tabs hold a live page. Idle background tabs are first frozen, then unloaded.
Unloaded tabs keep their address, title, icon, back/forward history and scroll position,
and reload when you open them. When the computer runs short of memory, the browser gives
memory back on its own.

## Features

**Memory**
- Each tab is *live*, *frozen* (paused, still in memory) or *unloaded* (saved data only).
  The toolbar shows how many are in each state.
- Three memory profiles: **Memory saver**, **Balanced** and **Performance**. On Linux a
  frozen tab keeps nearly all of its memory (WebKitGTK cannot hand it back the way
  WebView2 does), so Balanced there keeps one frozen tab and unloads idle tabs after 10–30
  minutes instead of an hour.
- An optional memory limit for open tabs (1–8 GB).
- Reacts to the system's low-memory signal (Windows' memory notification, Linux's
  memory pressure information) and to overall memory use, and shows a warning in the
  toolbar.
- Measures each tab's real memory use (hover over a tab to see it).
- Never unloads tabs that are playing audio or video, have unsaved form input, are
  downloading, or are pinned.

**Browsing**
- Tabs: drag to reorder, pin, duplicate, reopen closed tabs, and a right-click menu.
- **Spaces**: separate groups of tabs (for example Work and Personal), with a switcher
  in the tab strip.
- Ctrl+T opens a search box over the current page, which blurs behind it, with your
  bookmarks below. As you type, the bookmarks give way to search results; what you pick
  opens in a new tab. Esc or a click outside closes it.
- Address bar with suggestions from history and bookmarks, and a choice of search engine.
- Built-in ad and tracker blocker (EasyList and EasyPrivacy), which you can turn off
  per site.
- Bookmarks with a bookmarks bar, plus history and downloads (pause, resume, open, show in folder).
- Find in page, fullscreen video, a padlock / "Not secure" indicator, and saved
  passwords (plus form autofill on Windows).
- **Private windows**: InPrivate pages, with nothing saved to disk.
- Session restore, recovery from page and engine crashes.

**Windows integration**
- One browser process: links from other apps open as new tabs in the running window.
- Installs for the current user without admin rights, with a Start menu shortcut and an
  uninstaller in Settings → Apps.
- Can be chosen as the default browser.
- Auto-update, once an update server is configured (see below).

**Linux integration**
- The same single browser process, links handed to the running window.
- Installs for the current user without root: the program goes to `~/.local/bin`, with
  an applications-menu entry and icon.
- Can make itself the default browser (through `xdg-settings`).
- Runs on Wayland and X11.

### On Linux

Linux has the same tab states, memory profiles, memory limit and per-tab memory figures
as Windows. WebKitGTK doesn't say which process shows which tab, so a small WebKit
extension, built into the program, reports it. With that, the browser measures each
tab's process the same way it does on Windows (its private memory). It freezes a tab by
making its page process give memory back and then stopping the process, and resumes the
process when the tab is shown again.

Ad blocking uses the same lists. WebKit checks requests in its own network process, so
the lists' network rules are converted to WebKit's content-blocker format and compiled
by WebKit (a few seconds, once per list update, cached in `adblock/webkit`). Element
hiding works as on Windows. Sites you turn the blocker off for are part of the compiled
list, so the shield recompiles it, and the page reloads when that's done.

Downloads can be paused and resumed. WebKitGTK can only cancel them, so once WebKit
has the file's name and final address, the browser fetches the file itself, with the
page's cookies, into `<name>.part` next to where it will go. Resuming asks the server for
the rest of the file, or starts over if the server can't send parts or the file changed.
A connection that breaks off or goes quiet for 15 seconds is replaced
by a new one (three tries), after which the download pauses instead of failing. Form submissions and
`blob:`/`data:` downloads stay with WebKit and can only be cancelled. A download that is
still unfinished when the browser closes can't be resumed later.

Saved passwords: WebKitGTK has none, so the browser watches for logins in the page's
main frame (a script in a script world of its own, which the page's scripts can't reach
or imitate). After you sign in, a bar in the toolbar asks whether to save, or update,
the password, and keeps it in the desktop keyring (GNOME Keyring, KWallet...) through libsecret, not in the
browser's files. On later visits it fills the login in, only on the exact same site
(scheme, host and port) and never inside embedded frames. Private windows neither save
nor fill. Clearing browsing data, or uninstalling with your data, deletes them.

Differences from Windows:
- The toolbar doesn't count blocked requests: WebKit blocks them without saying so.
- Turning the ad blocker off for a site takes a few seconds before the page reloads.
- Passwords are saved after you say yes; there is no other form autofill.

## Requirements

**Windows**
- Windows 10 or 11 (64-bit).
- The **WebView2 Runtime**. It comes with Windows 11 and current Windows 10. Otherwise
  install it from <https://go.microsoft.com/fwlink/p/?LinkId=2124703>.
- To build: [Rust](https://rustup.rs) (stable, 2024 edition) and the Visual Studio
  Build Tools with the Windows SDK. The SDK provides `rc.exe`, which embeds the icon.

**Linux**
- A desktop with GTK 3 and WebKitGTK 4.1, version 2.40 or later (on Debian and Ubuntu:
  `libwebkit2gtk-4.1-0`). Saved passwords also need a keyring service (GNOME Keyring or
  KWallet), which desktops normally run.
- For video and audio (YouTube and most streaming sites), the GStreamer plugins WebKit
  plays media with: on Debian and Ubuntu, `gstreamer1.0-plugins-good`,
  `gstreamer1.0-plugins-bad` and `gstreamer1.0-libav`. Without the last two, sites report
  that the browser can't play the video. The browser checks for them a few seconds after
  it starts and, when some are missing, offers in the toolbar to install them through
  PackageKit (which asks for your password), or gives the command to run. "Not now" stops
  the offer; Settings still has an Install button while codecs are missing.
- To build: [Rust](https://rustup.rs) (stable, 2024 edition), a C compiler and the
  development files:

  ```sh
  sudo apt install build-essential pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev
  ```

## Build and run

```powershell
# Run a development build
cargo run -p lite-browser-shell

# Optimized build: target\release\browse-lite.exe (about 4.5 MB)
cargo build --release
.\target\release\browse-lite.exe

# Install it for your user (Start menu shortcut, Apps & features entry)
.\target\release\browse-lite.exe --install
```

On Linux:

```sh
cargo run -p lite-browser-shell

# Optimized build: target/release/browse-lite (about 5.5 MB)
cargo build --release

# Install it for your user (~/.local/bin, applications menu); --uninstall removes it
./target/release/browse-lite --install
```

### Command line

```
browse-lite [options] [url or file ...]

  --private              open a private window
  --mobile | --desktop   use the mobile or desktop memory limits
  --max-live N           at most N tabs with a running page
  --max-suspended N      at most N frozen tabs
  --install              install for the current user
  --uninstall            remove Browse Lite (asks whether to keep your data)
```

Memory flags override the memory settings until the next start.

## Keyboard shortcuts

| Keys | Action |
|---|---|
| Ctrl+T / Ctrl+W | New tab / close tab |
| Ctrl+Shift+T | Reopen closed tab |
| Ctrl+Tab, Ctrl+Shift+Tab | Next / previous tab (in the current space) |
| Ctrl+1 … Ctrl+8, Ctrl+9 | Go to tab 1–8, go to the last tab |
| Ctrl+L | Address bar |
| Ctrl+F | Find in page |
| Ctrl+D | Bookmark this page |
| Ctrl+H / Ctrl+J / Ctrl+Shift+O | History / downloads / bookmarks |
| Ctrl+Shift+N | New private window |
| F5, Alt+← / Alt+→ | Reload, back / forward |

## Where your data is

Everything is stored in `%LOCALAPPDATA%\browse-lite` on Windows, and in
`~/.local/share/browse-lite` (`$XDG_DATA_HOME/browse-lite`) on Linux:

| File / folder | Contents |
|---|---|
| `session.json` | Open tabs and spaces |
| `bookmarks.json`, `history.json`, `downloads.json` | Bookmarks, history, downloads list |
| `settings.json` | Settings |
| `adblock\` | Compiled filter lists (refreshed every 4 days); on Linux also the WebKit rules (`content-rules.json`, `webkit/`) |
| `webview\` | Cookies, cache, saved passwords (the web engine's profile) |

The installed program lives in `%LOCALAPPDATA%\Programs\Browse Lite` on Windows, and
in `~/.local/bin/browse-lite` on Linux (with `~/.local/share/applications/browse-lite.desktop`).

## Auto-update

Updates need an update server: a JSON manifest at an https address given at build time.

```powershell
$env:LITE_BROWSER_UPDATE_URL = "https://example.com/browse-lite.json"
cargo build --release
```

```json
{
  "version": "0.2.0",
  "url": "https://example.com/browse-lite-0.2.0.exe",
  "sha256": "<64 hex digits>",
  "linux": { "url": "https://example.com/browse-lite-0.2.0-linux", "sha256": "<64 hex digits>" }
}
```

`url` and `sha256` are the Windows build. Linux copies update only from the `linux`
section; a manifest without one has no update for them.

The installed browser checks once a day. It downloads a newer version, checks the
SHA-256, swaps the program file and offers **Restart to update**. Builds without an
update address say so in Settings.

## Project layout

```
crates/
  core/    lite-browser-core: the engine-agnostic browser core (tabs, spaces,
           memory policy, live-tab pool). No web view code; fully unit- and
           property-tested.
  sim/     lite-browser-sim: replays browsing scripts against the core
  shell/   lite-browser-shell: the app (browse-lite, browse-lite.exe)
    src/main.rs       window, event loop, tabs, toolbar and panel logic
    src/views.rs      page views; WebView2 parts (freezing, blocking, find, downloads...)
    src/views/linux.rs        the same with WebKitGTK
    src/views/linux/          downloader (fetch.rs), saved passwords (passwords.rs, keyring.rs)
    src/media.rs              Linux: checks for the codecs videos need, installs missing ones
    src/system/mod.rs         single instance, menus, memory signals (shared)
    src/system/windows.rs     registry, install, default browser, Win32 menus and memory
    src/system/linux.rs       desktop entry, install, xdg-settings, GTK menus, /proc
    linux/web-extension.c     WebKit extension: which process shows which tab
    src/blocker.rs    ad blocker (Brave's adblock engine)
    src/storage.rs    session, history, bookmarks, settings, downloads
    src/update.rs     auto-update
    src/*.html        toolbar, address-bar suggestions, library/settings panel
    assets/           logo (logo.svg), icon and Windows resources
scenarios/ browsing scripts for the simulator
```

The core never touches a web view. The app sends it events (a tab opened, a page
started playing audio, memory is low). The core answers with commands (create, freeze,
resume or destroy a tab's view), which the app carries out. That keeps the memory logic
testable, and the same on every platform (Android is a possible next step).

## Development

```powershell
cargo test                   # core unit tests, property test, shell tests
cargo clippy --all-targets
cargo fmt

# Replay a browsing scenario against the core and print what each tab does
cargo run -p lite-browser-sim -- --desktop scenarios\heavy_browsing.txt
```

To change the logo, edit `crates/shell/assets/logo.svg`, then regenerate the icon
(this needs Microsoft Edge):

```powershell
powershell -ExecutionPolicy Bypass -File crates\shell\assets\make-icon.ps1
```

## License

[MPL-2.0](https://mozilla.org/MPL/2.0/)
