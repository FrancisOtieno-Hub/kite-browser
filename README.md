# Kite Browser

A native desktop browser built directly on your OS's own engine — no bundled Chromium riding along for the weight. Fast to open, light to run, quiet about what it sends home.

Built with [Tauri v2](https://tauri.app) (Rust backend + HTML/CSS/JS chrome), rendered by your operating system's own WebView instead of a second browser engine shipped inside the app.

**[kite.scotech.co.ke](https://kite.scotech.co.ke)** · **[Latest release](https://github.com/FrancisOtieno-Hub/kite-browser/releases/latest)** · **[Report an issue](https://github.com/FrancisOtieno-Hub/kite-browser/issues)**

---

## Features

- **Tabs** — create, switch, close, back/forward/reload, session restore
- **Vertical tabs** — move the tab list into a resizable sidebar instead of the top bar, toggled from Settings, with a drag handle to resize it
- **Duplicate and mute tabs** — right-click a tab; a muted tab shows a speaker icon you can click to unmute
- **Tab search** (Ctrl+K) — a command-palette-style overlay for jumping straight to any open tab by title or URL
- **Tab suspension** — idle background tabs are put to sleep to free up memory, and wake automatically the moment you switch back
- **History & bookmarks** — JSON-persisted, with a library panel UI
- **Address bar suggestions** — matching bookmarks and history as you type (arrow keys to choose, Enter to open). They come only from your own machine; nothing you type is sent anywhere for suggestions
- **Bookmark import** (Bookmarks panel) — bring bookmarks over from Chrome, Edge, Brave, Vivaldi or Chromium, or from an exported bookmarks HTML file (Firefox and others). Folders are flattened into one list
- **Homepage** (`kite://home`) — search bar, photo background, persistent bookmarks bar
- **Content blocking** — a 97,000+ domain blocklist, refreshable, with per-site allow toggle
- **Extensions** (`kite://settings` → Extensions) — seven built-in, opt-in extensions: Dark Mode, Cosmetic Ad Blocking, SponsorBlock, YouTube Video Ad Blocking, Volume Booster (up to 500%, per-origin), Reader Mode, and Vimium-style Keyboard Navigation. Nothing runs until you enable it.
- **Chrome/Firefox extension import** (Extensions → *Find in my browsers…*, or import a `.crx` / `.xpi` / `.zip` / unpacked folder) — carries over an extension's page scripts and styles (its `content_scripts`) into Kite's own extension system. Imported extensions start disabled. Background scripts, toolbar popups, options pages and the `chrome.*` / `browser.*` APIs are **not** supported; each import lists what was left out, and extensions that work only through those (most ad blockers, password managers) have nothing to import.
- **Free Download Manager integration** (Settings → Downloads) — optionally hand browser downloads to a locally installed Free Download Manager, or send a single link from the right-click menu. Private tabs never hand off, and if Free Download Manager can't be started the download simply happens in Kite. Sites that need you to be signed in may not download in Free Download Manager, which doesn't share Kite's session.
- **Password vault** — Argon2id + AES-GCM encrypted, one master password, save & autofill for logins, addresses, and payment cards, no third-party extension needed
- **Own-cloud sync** — encrypts bookmarks, history, and settings with your vault's master password and syncs them through a folder your own cloud provider (Dropbox, Drive, OneDrive, Nextcloud, etc.) already keeps in sync — no Kite-run server involved
- **Per-site permission memory** — camera, microphone, location, and notification decisions are remembered per site, so you're not asked twice
- **Genuine private tabs** — real cookie/cache isolation via the OS's own incognito profile, not just a UI label
- **Find-in-page & zoom** — Ctrl+F, Ctrl+/-/0, tracked per tab
- **Context menu** — links, images, selection, with native image actions (Open in New Tab, Save As, Copy, Copy Address)
- **Links that open in a new window** — `target="_blank"` links and `window.open()` (e.g. source links in Google's AI Overview) open as a new tab instead of being silently dropped (including the common "open a blank window, set its address afterwards" pattern)
- **Downloads** — intercepted into your OS Downloads folder, collision-avoided naming, library panel UI
- **Settings** (`kite://settings`) — search engine, tab bar position, homepage/startup behavior, downloads location, clear browsing data
- **Crash recovery** — a tab whose content crashes shows a recovery page instead of going dead (Windows, via WebView2's `ProcessFailed` event)
- **Favicons** — detected, fetched, cached, and persisted so they survive restarts
- **Keyboard shortcuts** — Ctrl+T/W/Shift+T (reopen closed tab), Ctrl+K (tab search), Ctrl+L/D/H/F, Ctrl+1–9, Ctrl+Tab cycling, zoom shortcuts

## Platform support

Windows 10/11 today, via `.msi` and `.exe` installers. macOS and Linux are scoped but not yet implemented — see [Roadmap](#roadmap).

## Installing

Grab the latest `.msi` or `.exe` from the [Releases page](https://github.com/FrancisOtieno-Hub/kite-browser/releases/latest).

> **Seeing "Windows protected your PC"?** This is Microsoft's SmartScreen warning, and it shows up on *any* app that isn't code-signed — it isn't specific to Kite, and it isn't a sign of a bad or tampered build. Code signing costs money and Kite doesn't have it yet. To proceed: click **"More info"**, then click the **"Run anyway"** button that appears. This is the standard, safe way past this warning on Windows.

## Building from source

Requires [Node.js](https://nodejs.org), [Rust](https://rustup.rs), and the [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform.

```bash
git clone https://github.com/FrancisOtieno-Hub/kite-browser.git
cd kite-browser
npm install
npm run tauri dev
```

To produce a release build (installers land in `src-tauri/target/release/bundle/`):

```bash
npm run tauri build
```

## Releasing a new version

One button does everything; nothing is edited or uploaded by hand, and it works from a phone browser too.

1. On GitHub open **kite-browser**, go to the **Actions** tab and choose **Release new version** in the list on the left.
2. Click **Run workflow** and fill in:
   - **New version**: three numbers with no `v`, higher than the current one (for example `0.1.4`).
   - **What's new**: the release notes. Optional, but they are shown on the GitHub release.
3. Click the green **Run workflow** button. The workflow then runs three jobs one after the other:
   1. **Set the version and make the tag.** It changes the version in `package.json`, `package-lock.json`, `src-tauri/tauri.conf.json`,
      `src-tauri/Cargo.toml` and `src-tauri/Cargo.lock` (with `scripts/set-version.py`), commits "Version x.y.z" to `main` and creates the
      tag `vx.y.z`. It stops with an error if the version is not three numbers, is not higher than the current version, or the tag already exists.
   2. **Build the installers.** It builds the `.exe` and `.msi` on a Windows runner and publishes the GitHub release with your notes.
      It stops if the tag and the version numbers disagree.
   3. **Add fixed-name downloads and update the website.** It adds `Kite-Setup.exe` and `Kite-Setup.msi` to the release (the website's
      download buttons link to these names) and updates `docs/releases.json` with the new version, date, size and checksum, which the website shows.

Do not change the version by hand any more; the workflow does it. If a run fails, fix the problem and run it again with the same version
(a failure before the tag is made leaves nothing behind).

The older way still works: push a `v*` tag yourself (change the version first with `python3 scripts/set-version.py set X.Y.Z`), check the draft
release that appears, then publish it. Publishing starts **Add fixed-name installers**. To redo that step for an existing release, run
**Actions → Add fixed-name installers → Run workflow** and enter the tag.

## Roadmap

- Cross-platform support (macOS/Linux) — scoping is done; implementation is blocked on access to non-Windows hardware
- Fuller extension compatibility (a `chrome.*` API bridge and background pages) — import currently covers page scripts and styles only
- Built-in translation
- Fingerprinting resistance toggle
- Picture-in-picture as a toolbar button
- Reader Mode export
- Blocklist diffing
- Crash reporting — opt-in only, local-first

## Contributing

Issues and pull requests are welcome. The full source is here to read, build, and modify.

## Support

Kite doesn't sell what you browse. Development is funded by the people who use it — you can support it on [GitHub Sponsors](https://github.com/sponsors/FrancisOtieno-Hub) or [Patreon](https://www.patreon.com/cw/KiteBrowser).

## License

Kite Browser is licensed under the [GNU General Public License v3.0](LICENSE).

---

© ScoTech. Built in Kenya.
