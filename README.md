<p align="center">
  <img src="crates/shell/assets/logo-256.png" width="96" alt="Browse Lite logo">
</p>

<h1 align="center">Browse Lite</h1>

<p align="center">A Windows web browser that keeps memory use low.</p>

Browse Lite shows pages with Microsoft Edge's engine (WebView2). Unlike a normal browser,
it doesn't keep every tab running: only a few tabs hold a live page. Idle background
tabs are first frozen, then unloaded. Unloaded tabs keep their address, title, icon,
back/forward history and scroll position, and reload when you open them. When Windows
runs short of memory, the browser gives memory back on its own.

## Features

**Memory**
- Each tab is *live*, *frozen* (paused, still in memory) or *unloaded* (saved data only).
  The toolbar shows how many are in each state.
- Three memory profiles: **Memory saver**, **Balanced** and **Performance**.
- An optional memory limit for open tabs (1–8 GB).
- Reacts to Windows' low-memory signal and to overall memory use, and shows a warning
  in the toolbar.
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
  passwords and autofill.
- **Private windows**: InPrivate pages, with nothing saved to disk.
- Session restore, recovery from page and engine crashes.

**Windows integration**
- One browser process: links from other apps open as new tabs in the running window.
- Installs for the current user without admin rights, with a Start menu shortcut and an
  uninstaller in Settings → Apps.
- Can be chosen as the default browser.
- Auto-update, once an update server is configured (see below).

## Requirements

- Windows 10 or 11 (64-bit).
- The **WebView2 Runtime**. It comes with Windows 11 and current Windows 10. Otherwise
  install it from <https://go.microsoft.com/fwlink/p/?LinkId=2124703>.
- To build: [Rust](https://rustup.rs) (stable, 2024 edition) and the Visual Studio
  Build Tools with the Windows SDK. The SDK provides `rc.exe`, which embeds the icon.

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

Everything is stored in `%LOCALAPPDATA%\browse-lite`:

| File / folder | Contents |
|---|---|
| `session.json` | Open tabs and spaces |
| `bookmarks.json`, `history.json`, `downloads.json` | Bookmarks, history, downloads list |
| `settings.json` | Settings |
| `adblock\` | Compiled filter lists (refreshed every 4 days) |
| `webview\` | Cookies, cache, saved passwords (WebView2 profile) |

The installed program lives in `%LOCALAPPDATA%\Programs\Browse Lite`.

## Auto-update

Updates need an update server: a JSON manifest at an https address given at build time.

```powershell
$env:LITE_BROWSER_UPDATE_URL = "https://example.com/browse-lite.json"
cargo build --release
```

```json
{ "version": "0.2.0", "url": "https://example.com/browse-lite-0.2.0.exe", "sha256": "<64 hex digits>" }
```

The installed browser checks once a day. It downloads a newer version, checks the
SHA-256, swaps the exe and offers **Restart to update**. Builds without an update
address say so in Settings.

## Project layout

```
crates/
  core/    lite-browser-core: the engine-agnostic browser core (tabs, spaces,
           memory policy, live-tab pool). No web view code; fully unit- and
           property-tested.
  sim/     lite-browser-sim: replays browsing scripts against the core
  shell/   lite-browser-shell: the Windows app (browse-lite.exe)
    src/main.rs       window, event loop, tabs, toolbar and panel logic
    src/views.rs      WebView2 page views (freezing, blocking, find, downloads...)
    src/system.rs     single instance, install, default browser, menus, memory signals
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
testable, and reusable for other platforms (Android and Linux are possible next steps).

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
