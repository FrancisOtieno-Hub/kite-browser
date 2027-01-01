#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Kite Browser - Tabs, History, and Bookmarks
//
// Each browser tab is a separate content webview. Only the active tab's
// webview is positioned where it's visible; the rest are parked off-screen
// (we don't rely on a show/hide API here, since that's less certain to
// exist across all platform backends - moving a webview off-canvas is a
// simpler, more portable way to "hide" it for now).
//
// Tab state (list of tabs + which one is active) lives in a Mutex managed
// by Tauri, and the tab bar UI in index.html/main.js is just a reflection
// of whatever this side tells it via the "tabs-changed" and "url-changed"
// events.
//
// History and bookmarks live in a second Mutex-managed struct (AppData),
// persisted as a single JSON file in the OS app-data directory. They're
// written straight from Rust with std::fs - no Tauri fs-plugin permission
// is needed for that, since permissions only gate JS-invokable plugin
// commands, not what our own command handlers do internally.
//
// Note on new_tab/switch_tab/close_tab being `async fn`: creating a
// webview (window.add_child) needs to happen off the thread that's also
// pumping the window's own message loop, or WebView2's async controller
// creation can't complete (a Windows-specific COM/STA quirk). Plain sync
// #[tauri::command] functions run directly on the main thread in Tauri
// v2 - exactly the thread add_child needs free. Declaring these commands
// `async fn` moves their execution onto Tokio's worker pool instead,
// letting Tauri's own internal main-thread dispatch (built into
// add_child) do its job without our code occupying that thread already.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use base64::Engine;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::Argon2;
use rand::RngCore;
use zeroize::Zeroize;
use tauri::image::Image;
use tauri::menu::{Menu, MenuBuilder, MenuItem};
use tauri::webview::{DownloadEvent, WebviewBuilder};
use tauri::window::WindowBuilder;
use tauri::{Emitter, LogicalPosition, LogicalSize, Manager, Position, WebviewUrl};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use url::Url;

mod bookmark_import;
mod ext_import;
mod fdm;
mod suggest;
mod url_glob;
use url_glob::glob_to_regex;

const CHROME_HEIGHT: f64 = 124.0; // tab bar row + toolbar row + bookmarks bar row combined
const MAIN_WEBVIEW_LABEL: &str = "chrome";
// The friendly "address" for Kite's own new-tab/home page. It isn't a real
// navigable URL - there's no http(s) resource behind it - so it's never
// passed to Url::parse/WebviewUrl::External. create_tab_webview special-
// cases it to load the bundled home.html asset instead, and on_navigation
// rewrites the resulting internal asset URL back to this for display/
// history purposes.
const HOME_URL: &str = "kite://home";
const BLANK_URL: &str = "about:blank";
// Passed to create_tab_webview to load the bundled crashed.html asset,
// exactly like HOME_URL does for home.html - see show_crashed_page. Not a
// real address a user ever sees or types; distinct from HOME_URL purely
// so create_tab_webview knows which bundled asset to load.
const CRASHED_ASSET_MARKER: &str = "kite-internal://crashed";
const OFFSCREEN_X: f64 = -10000.0;
const HISTORY_LIMIT: usize = 2000;
const DOWNLOAD_LIMIT: usize = 500;
const CLOSED_TABS_LIMIT: usize = 15;
const DATA_FILE_NAME: &str = "kite_data.json";
// Kept in its own file, separate from kite_data.json - the rest of
// PersistedData is written back to disk on essentially every action
// (navigation, history, favicons...), and there's no reason for that
// unrelated churn to ever touch the file holding encrypted vault
// material. See Vault* items below (search "password vault").
const PASSWORDS_FILE_NAME: &str = "kite_passwords.json";
const VAULT_SALT_LEN: usize = 16;
const VAULT_KEY_LEN: usize = 32; // AES-256
const VAULT_NONCE_LEN: usize = 12; // AES-GCM standard nonce size
// Encrypted under the derived key and stored alongside the (empty, for
// now) entry list. vault_unlock re-derives a key from whatever password
// it's given and tries to decrypt this - AES-GCM's authentication tag
// means that only succeeds, and only produces exactly this byte string
// back out, if the password was correct. This never touches the actual
// password or key on disk, just proof that a candidate key can open it.
const VAULT_VERIFIER_PLAINTEXT: &[u8] = b"kite-vault-v1";
// Self-contained find-in-page overlay, injected via eval() into the active
// content webview - see find_in_page.js for why (content tabs have zero
// Tauri IPC, so this can't call back into Rust and is built to not need to).
const FIND_IN_PAGE_SCRIPT: &str = include_str!("find_in_page.js");
// Right-click target detection, injected as an initialization script into
// every content-tab webview (see create_tab_webview) - runs before the
// page's own scripts and re-runs automatically on every navigation, unlike
// FIND_IN_PAGE_SCRIPT which is only eval'd on demand via Ctrl+F. Reports
// what was clicked back to Rust via the narrowly-scoped report_context_menu
// command (see require_content / capabilities/content.json).
const CONTEXT_MENU_SCRIPT: &str = include_str!("context_menu.js");
// Favicon detection, injected as an initialization script into every
// content-tab webview just like CONTEXT_MENU_SCRIPT - runs before the
// page's own scripts and re-runs on every navigation. Reports the
// detected icon URL back via the narrowly-scoped report_favicon command
// (see require_content / capabilities/content.json).
const FAVICON_SCRIPT: &str = include_str!("favicon.js");
// Login-form detection, injected as an initialization script alongside
// CONTEXT_MENU_SCRIPT/FAVICON_SCRIPT. Reports candidate credentials back
// via the narrowly-scoped report_login_submit command - see that
// command's own comment for what happens (and doesn't yet) with a report.
const PASSWORD_CAPTURE_SCRIPT: &str = include_str!("password_capture.js");

// Stand-in for window.open("") / window.open("about:blank") - the "open a
// blank window, set its address afterwards" pattern - which turns the
// address into a normal tab. See popup_shim.js for why this has to live in
// the page rather than in handle_new_window_request.
const POPUP_SHIM_SCRIPT: &str = include_str!("popup_shim.js");

#[derive(Clone, Serialize)]
struct TabInfo {
    label: String,
    title: String,
    url: String,
    zoom: f64,
    // Set when this tab is showing the bundled crash-recovery page after
    // its content webview's render process died (see watch_for_crash /
    // show_crashed_page) - url deliberately keeps the real site's address
    // the whole time (see on_navigation's is_crash_page handling), so this
    // flag is the only way to tell "crashed" apart from a normal tab.
    #[serde(default)]
    crashed: bool,
    // Data URL (e.g. "data:image/png;base64,...") for the tab's favicon,
    // once fetched - see report_favicon/SharedFaviconCache. None until
    // then (or if fetching it ever fails), in which case the UI falls
    // back to a generic icon.
    #[serde(default)]
    favicon: Option<String>,
    // True for a private/incognito tab - see create_tab_webview's
    // .incognito() call for the actual cookie/cache isolation this backs
    // (a real non-persistent WebView2/WKWebView data store, not just a
    // UI label). Drives: skipping record_history/update_history_title,
    // skipping favicon persistence to disk, skipping downloads-list
    // persistence, exclusion from SessionState on quit, and the tab's
    // visual marker in the frontend.
    #[serde(default)]
    is_private: bool,
    // How many resource requests watch_for_requests has cancelled for
    // this tab's current page - reset to 0 on_navigation's own url update
    // below, so it always reflects "this page", not a running total
    // across every page the tab has ever visited.
    #[serde(default)]
    blocked_count: u32,
    // Whether the tab's current page host is in
    // PersistedData.content_blocking_allowlist - recomputed on every real
    // navigation (see on_navigation) and after every toggle_site_allowlist
    // call (see refresh_site_allowlisted_for_all_tabs), rather than
    // re-checked on every single resource request the way blocked-host
    // matching is - watch_for_requests just reads this cached flag.
    #[serde(default)]
    site_allowlisted: bool,
    // True while this tab's content webview has been deliberately
    // destroyed to free memory (see suspend_tab) - everything else about
    // the tab (title, url, favicon, position in the strip) is preserved
    // exactly as it was, so it still looks and behaves like a normal tab
    // everywhere except that clicking it (switch_tab) has to recreate its
    // webview first (see resume_tab) before it can actually show
    // anything. Never true for the active tab - see suspend_tab's own
    // guard against suspending the one tab actually on screen.
    #[serde(default)]
    suspended: bool,
    // True while the person has muted this tab (see set_tab_muted). Muting
    // lives on the WebView2 object itself, so every path that swaps a tab
    // onto a fresh webview has to carry this over and re-apply it.
    #[serde(default)]
    muted: bool,
}

struct TabState {
    tabs: Vec<TabInfo>,
    active: String,
    next_id: u32,
    window_size: (f64, f64),
    // Which tab, if any, the Library Panel (History/Bookmarks/Downloads/
    // Settings) is currently associated with - None means it's fully
    // closed. The panel itself is a full-window takeover of the chrome
    // webview (see show_library_impl), not something that belongs to any
    // one tab's own content, so it needs its own tracking separate from
    // `active`. Whether it's actually *visible* right now is simply
    // `library_tab == Some(active)` - switching to a different tab parks
    // it (chrome shrinks back so the other tab can be seen normally)
    // without forgetting it's there; switching back to this exact tab reopens it
    // automatically. See activate_tab for where that's implemented.
    library_tab: Option<String>,
    // Which sub-view (history/bookmarks/downloads/settings) was last
    // shown - every switch between them already round-trips through
    // open_internal_page (see goToInternalPage in main.js, which always
    // calls navigate rather than switching views purely client-side), so
    // this stays accurate for free. Used by emit_active_url to restore
    // the right kite://<view> address-bar text when returning to a
    // parked library tab - default matches main.js's own default.
    library_view: String,
    // Mirrors library_tab's role but for the tab-search overlay (Ctrl+K):
    // true while it's open, which - like the library panel - means the
    // chrome webview is temporarily resized to fill the whole window and
    // the active tab's own webview is parked off-screen underneath it.
    // Unlike library_tab this isn't pinned to any particular tab, since
    // the overlay is meant to be opened, used, and dismissed in a couple
    // of keystrokes rather than persisted per tab - it's just a plain
    // bool, and always closes itself (see hide_tab_search) rather than
    // reopening automatically the way a parked library view does.
    tab_search_open: bool,
    // Stage 2 of the custom permission-prompt work (see
    // PendingPermissionRequest's own doc comment further down this file):
    // true while the centered Allow/Block prompt is showing, which - like
    // library_tab and tab_search_open - means chrome is temporarily
    // resized to fill the whole window and the active tab's own webview
    // is parked off-screen underneath it. Plain bool, same reasoning as
    // tab_search_open: opened, answered (or dismissed), closed - never
    // pinned to a tab or reopened automatically.
    permission_prompt_open: bool,
    // URLs of recently closed tabs, most-recent-last, for
    // reopen_closed_tab (Ctrl+Shift+T) - in-memory only, same as the
    // favicon fetch-dedup cache, since a "recently closed" list that
    // survives a full app restart isn't what that shortcut is for in any
    // browser. The home page is deliberately never pushed here (see
    // close_tab), same reasoning as it being kept out of history.
    closed_tabs: Vec<String>,
}

type SharedTabState = Mutex<TabState>;

// A Mutex is "poisoned" once some thread panics while holding its lock -
// after that, every .lock().unwrap() anywhere else in the app that
// touches the SAME mutex panics too, forever, even in commands totally
// unrelated to whatever originally panicked. One bad command taking down
// every other command that happens to share this state isn't acceptable
// for a browser people are actively using - a stale-but-present tab list
// is a far better failure mode than the whole app becoming unusable.
// Since our shared state here is just plain owned data with no
// invariants a panic mid-update could leave subtly broken in a way that
// matters (nothing here is, say, a partially-written file on disk), it's
// safe to just recover the guard and carry on with whatever's in it
// rather than propagating the poison.
trait LockExt<T> {
    fn lock_recover(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn lock_recover(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// Same poison-resilience reasoning as LockExt above, for the one RwLock
// in the app (BLOCKLIST, see below) - a refresh panicking mid-swap
// shouldn't take every future request-check down with it.
trait RwLockExt<T> {
    fn read_recover(&self) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_recover(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for std::sync::RwLock<T> {
    fn read_recover(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn write_recover(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// Holds whatever report_context_menu last recorded, so the on_menu_event
// handler (fired later, once the user actually picks an item) knows what
// the click was on. There's only ever one context menu open at a time, so
// a single slot is enough - no need to key this by tab/label.
#[derive(Clone)]
struct ContextMenuTarget {
    href: Option<String>,
    src: Option<String>,
    selection_text: Option<String>,
    // The content-* webview this right-click happened in - used only so
    // "Open Link/Image in New Tab" can inherit that tab's is_private
    // status (a private tab's "open in new tab" should stay private,
    // same as any real browser).
    source_label: String,
}

type SharedContextMenu = Mutex<Option<ContextMenuTarget>>;

// Deliberately NOT #[derive(Serialize)] - unlike TabInfo (which get_tabs
// sends to the chrome frontend wholesale), a captured plaintext password
// must never leave Rust. vault_save_login reads host/username/password
// straight out of this struct on the backend to build the encrypted
// vault entry; the frontend only ever sees LoginCapturePayload below,
// which deliberately omits the password.
#[derive(Clone)]
struct PendingLoginCapture {
    host: String,
    username: String,
    password: String,
}

// Keyed by content-tab label (not by host) - report_login_submit's most
// recent capture for a given tab simply overwrites whatever was pending
// for that same tab before. Never persisted to disk; this is purely an
// in-memory handoff to whatever eventually shows a save-password prompt.
struct PendingLogins(std::collections::HashMap<String, PendingLoginCapture>);
type SharedPendingLogins = Mutex<PendingLogins>;

// Pushed to the chrome webview so it can offer to save a just-submitted
// login - see report_login_submit (which emits this) and main.js's
// "login-capture-available" listener. Only ever carries display-safe
// fields; the password itself stays in SharedPendingLogins, backend-only,
// until vault_save_login is actually called.
#[derive(Clone, Serialize)]
struct LoginCapturePayload {
    tab_label: String,
    host: String,
    username: String,
}

// Pushed to the chrome webview by report_login_form_present when a page
// loads with a login form and the (already-unlocked) vault has at least
// one saved entry for its host - see main.js's "autofill-available"
// listener. Multiple usernames means multiple saved accounts for the
// same site; the frontend offers a picker rather than guessing which one.
#[derive(Clone, Serialize)]
struct AutofillAvailablePayload {
    tab_label: String,
    host: String,
    usernames: Vec<String>,
}

// The plaintext shape encrypted into an EncryptedVaultEntry's ciphertext
// (see vault_save_login) - never written to disk except inside that
// ciphertext, and never sent to any webview.
#[derive(Clone, Serialize, Deserialize)]
struct VaultEntryPlaintext {
    host: String,
    username: String,
    password: String,
}

// Payment card, saved directly through the Library's "Payment methods"
// form (unlike logins, there's no page to capture this from - a card
// number typed into a checkout page isn't something Kite watches for).
// `label` is a user-chosen nickname ("Personal Visa") used to find/update/
// delete this specific card, since unlike a login there's no natural
// unique key (multiple cards can share a cardholder name).
#[derive(Clone, Serialize, Deserialize)]
struct VaultCardPlaintext {
    label: String,
    cardholder_name: String,
    // Digits only, no spaces/dashes - normalized once on save (see
    // vault_save_card) so display-side formatting is purely a UI concern
    // and every comparison/storage path only ever deals with one shape.
    card_number: String,
    expiry_month: String, // "01".."12"
    expiry_year: String,  // 4-digit, e.g. "2029"
    cvv: String,
}

// Mailing/shipping address, saved the same way as a card (direct entry
// via the Library form, no page-capture). `label` plays the same role as
// VaultCardPlaintext's.
#[derive(Clone, Serialize, Deserialize)]
struct VaultAddressPlaintext {
    label: String,
    full_name: String,
    address_line1: String,
    address_line2: String,
    city: String,
    state: String,
    postal_code: String,
    country: String,
    phone: String,
}

// Every EncryptedVaultEntry's ciphertext decrypts to one of these three
// shapes. `entries` on VaultFile stays a single flat Vec across all three
// kinds - splitting into three separate Vecs would mean three separate
// migrations and three places for save/list/delete logic to get out of
// sync, for no real benefit at the scale a personal vault reaches.
//
// Internally tagged (`kind` field) so new saves of any type are
// self-describing on disk - but every login entry saved *before* this
// enum existed has no such tag at all (see VaultEntryPlaintext's own
// original bare shape). parse_vault_record's fallback path is what keeps
// those old entries readable with zero migration step.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum VaultRecordPlaintext {
    #[serde(rename = "login")]
    Login(VaultEntryPlaintext),
    #[serde(rename = "card")]
    Card(VaultCardPlaintext),
    #[serde(rename = "address")]
    Address(VaultAddressPlaintext),
}

// Single entry point for decrypting *any* vault entry's plaintext,
// regardless of which of the three kinds it is or whether it predates the
// "kind" tag existing at all. Every list/find/reveal/delete/autofill
// command below goes through this rather than deserializing directly, so
// there's exactly one place that has to know about the untagged-legacy-
// login fallback.
fn parse_vault_record(bytes: &[u8]) -> Option<VaultRecordPlaintext> {
    if let Ok(tagged) = serde_json::from_slice::<VaultRecordPlaintext>(bytes) {
        return Some(tagged);
    }
    // No "kind" field at all - this can only be a login saved before
    // cards/addresses existed, back when VaultEntryPlaintext's bare
    // {host, username, password} shape was the only thing ever stored.
    serde_json::from_slice::<VaultEntryPlaintext>(bytes)
        .ok()
        .map(VaultRecordPlaintext::Login)
}

// Caches fetched favicons keyed by the icon's own URL (not the page URL,
// since e.g. every Wikipedia page shares the same apple-touch icon) so
// switching tabs or revisiting a site doesn't refetch bytes we already
// have. Values are ready-to-use "data:image/...;base64,..." strings - see
// build_favicon_data_url - so the frontend can drop them straight into an
// <img src>. Never evicted; a session's worth of distinct favicons is
// small enough that this isn't worth the complexity yet.
// Tauri's .manage()/.state() are keyed by concrete type, not by type
// alias name - two `Mutex<HashMap<String, String>>` aliases collide at
// runtime ("state ... is already being managed"), so each cache below
// gets its own newtype wrapper even though the inner map shape is
// identical.
struct FaviconCache(std::collections::HashMap<String, String>);
type SharedFaviconCache = Mutex<FaviconCache>;

// --- History & bookmarks ---

#[derive(Clone, Serialize, Deserialize)]
struct HistoryEntry {
    url: String,
    title: String,
    visited_at: i64, // unix ms
}

// What get_history actually returns - HistoryEntry itself is also the
// on-disk persisted shape (see PersistedData), and favicons are
// deliberately kept out of kite_data.json (in-memory only, see
// SharedPageFaviconIndex) - so this is a separate, IPC-only view rather
// than a field added straight onto HistoryEntry.
#[derive(Clone, Serialize)]
struct HistoryEntryView {
    url: String,
    title: String,
    visited_at: i64,
    favicon: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Bookmark {
    url: String,
    title: String,
}

// Same reasoning as HistoryEntryView - Bookmark is the on-disk shape,
// this is what get_bookmarks returns.
#[derive(Clone, Serialize)]
struct BookmarkView {
    url: String,
    title: String,
    favicon: Option<String>,
}

// --- Per-site permission memory ---
//
// WebView2's own native permission prompt (the bar it shows for camera/
// mic/location/notification requests) already persists a decision per
// origin - but into its own Chromium profile storage, invisible to Kite
// and unreachable from any Settings UI, and not something our own
// sync_now can read or carry across devices. This is a second, explicit
// record Kite keeps itself and is authoritative over: watch_for_
// permission_requests (below) checks it first and answers WebView2's
// request immediately (skipping WebView2's own native prompt) whenever a
// decision has been recorded here; otherwise it leaves things alone and
// WebView2's native prompt still shows, same as if this feature didn't
// exist at all.
//
// Deliberately per-kind rather than one blanket allow/deny per site
// (matches how every mainstream browser's site-settings page works) -
// granting camera on a video-call site shouldn't silently also grant its
// notifications.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SitePermissionState {
    Allow,
    Deny,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SitePermissions {
    #[serde(default)]
    camera: Option<SitePermissionState>,
    #[serde(default)]
    microphone: Option<SitePermissionState>,
    #[serde(default)]
    geolocation: Option<SitePermissionState>,
    #[serde(default)]
    notifications: Option<SitePermissionState>,
}

impl SitePermissions {
    // Used to drop a host's entry entirely once every field on it has
    // been cleared back to None (via set_site_permission), rather than
    // letting PersistedData.site_permissions accumulate empty entries
    // for sites someone has decided *not* to have an opinion about.
    fn is_empty(&self) -> bool {
        self.camera.is_none()
            && self.microphone.is_none()
            && self.geolocation.is_none()
            && self.notifications.is_none()
    }
}

// What get_site_permissions returns to the Settings UI - the map form
// (PersistedData.site_permissions) is convenient for lookups keyed by
// host, but IPC/JSON wants a flat list to render as rows.
#[derive(Clone, Serialize)]
struct SitePermissionEntry {
    host: String,
    camera: Option<SitePermissionState>,
    microphone: Option<SitePermissionState>,
    geolocation: Option<SitePermissionState>,
    notifications: Option<SitePermissionState>,
}

// Extracts just the host, whatever shape the input comes in as - a bare
// host like "example.com" (from watch_for_permission_requests' own real
// lookups, which always pass a bare host), or a full URL like
// "https://example.com/some/path" (from the Settings "Add site" field,
// which nothing stops a person from pasting a full address into - and
// pasting a full URL when asked for "a site" is a completely reasonable
// thing to do, this just needs to handle it). Both must normalize to the
// same key or a decision saved through one path silently can't be found
// by the other - confirmed the hard way when entries ended up keyed by
// full URLs and every lookup by bare host missed them entirely.
//
// Tries parsing the trimmed input as a URL outright first (handles the
// full-URL case). If that fails - a bare host has no scheme, so
// Url::parse alone rejects it - retries with an "https://" prefix, which
// gives Url::parse enough shape to extract just the host. Falls back to
// the trimmed-and-lowercased input verbatim only if neither attempt
// yields a host at all, which shouldn't happen for any realistic input
// but keeps this from ever panicking or returning empty on something
// stranger than expected.
fn normalize_host(input: &str) -> String {
    let trimmed = input.trim();
    url::Url::parse(trimmed)
        .ok()
        .or_else(|| url::Url::parse(&format!("https://{trimmed}")).ok())
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_else(|| trimmed.to_lowercase())
}

#[derive(Clone, Serialize, Deserialize)]
struct DownloadEntry {
    url: String,
    file_name: String,
    path: String,
    completed_at: i64, // unix ms
    success: bool,
}

// One open tab's worth of "Continue where you left off" state - just the
// URL, since title/zoom/scroll position aren't things a fresh webview can
// be handed back anyway (see initial_session_tabs/create_tab_webview).
#[derive(Clone, Serialize, Deserialize)]
struct SessionTab {
    url: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SessionState {
    #[serde(default)]
    tabs: Vec<SessionTab>,
    #[serde(default)]
    active_index: usize,
}

// Persisted user preferences, edited from the kite://settings page.
// #[serde(default...)] on every field (plus the struct-level Default impl
// below, used by PersistedData's #[serde(default)]) means older
// kite_data.json files saved before Settings existed still load fine -
// missing fields just fall back to these defaults instead of failing to
// parse.
#[derive(Clone, Serialize, Deserialize)]
struct Settings {
    #[serde(default = "default_search_engine")]
    search_engine: String, // "google" | "bing" | "duckduckgo"
    #[serde(default = "default_homepage_mode")]
    homepage_mode: String, // "home" | "custom" | "blank" | "restore"
    #[serde(default)]
    homepage_url: String,
    #[serde(default)]
    downloads_dir: Option<String>,
    #[serde(default = "default_content_blocking_enabled")]
    content_blocking_enabled: bool,
    // Own-cloud sync (see the "Own-cloud sync" module below) - a local
    // folder path the person has pointed at their own Dropbox/Drive/
    // OneDrive/Nextcloud sync client. None until sync_choose_folder is
    // called at least once.
    #[serde(default)]
    sync_folder: Option<String>,
    // Unix ms of the last successful sync_now from *this* machine -
    // display-only (Settings UI), doesn't drive any logic itself.
    #[serde(default)]
    sync_last_pushed_at: Option<i64>,
    // Vertical-tabs layout (see set_tab_bar_position). "top" is the
    // original horizontal tab-bar-above-toolbar layout; "left" moves the
    // tab strip into a resizable sidebar below the toolbar, alongside
    // content. Read by the frontend (to pick a CSS layout class) and by
    // the Rust-side layout math (content_offset/content_size and every
    // resize/overlay path that positions the chrome and content
    // webviews) - see TAB_BAR_HEIGHT_TOP/SIDEBAR_TOOLBAR_HEIGHT below.
    #[serde(default = "default_tab_bar_position")]
    tab_bar_position: String, // "top" | "left"
    // Sidebar width in "left" mode, in logical pixels - user-adjustable
    // by dragging its right edge (see set_sidebar_width). Unused (but
    // still stored) while tab_bar_position is "top".
    #[serde(default = "default_sidebar_width")]
    sidebar_width: f64,
    // Free Download Manager handoff (see the fdm module + try_hand_off_to_fdm).
    // Off by default: Kite's own downloader stays the default, and FDM
    // can't see a page's cookies/session, so sending every download there
    // is the person's explicit choice.
    #[serde(default)]
    fdm_enabled: bool,
    // User-chosen fdm.exe, only needed when it isn't in a standard install
    // location. None -> auto-detect.
    #[serde(default)]
    fdm_path: Option<String>,
    // Command-line template, "{url}" replaced by the link. Editable because
    // FDM's CLI syntax isn't publicly documented - see fdm.rs.
    #[serde(default = "default_fdm_args")]
    fdm_args: String,
}

fn default_fdm_args() -> String {
    fdm::DEFAULT_ARGS.to_string()
}

fn default_search_engine() -> String {
    "google".to_string()
}

fn default_homepage_mode() -> String {
    "home".to_string()
}

fn default_content_blocking_enabled() -> bool {
    true
}

fn default_tab_bar_position() -> String {
    "top".to_string()
}

fn default_sidebar_width() -> f64 {
    240.0
}

// Drag-resize is clamped server-side (not just in the frontend's own drag
// handler) so a stale/hand-edited kite_data.json, or a future frontend
// bug, can never wedge the sidebar down to something unusably thin or
// wide enough to swallow the content area.
const SIDEBAR_WIDTH_MIN: f64 = 180.0;
const SIDEBAR_WIDTH_MAX: f64 = 400.0;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            search_engine: default_search_engine(),
            homepage_mode: default_homepage_mode(),
            homepage_url: String::new(),
            downloads_dir: None,
            content_blocking_enabled: default_content_blocking_enabled(),
            sync_folder: None,
            sync_last_pushed_at: None,
            tab_bar_position: default_tab_bar_position(),
            sidebar_width: default_sidebar_width(),
            fdm_enabled: false,
            fdm_path: None,
            fdm_args: default_fdm_args(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedData {
    #[serde(default)]
    history: Vec<HistoryEntry>,
    #[serde(default)]
    bookmarks: Vec<Bookmark>,
    #[serde(default)]
    downloads: Vec<DownloadEntry>,
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    session: SessionState,
    // Page URL -> favicon data URL, so bookmarks/history keep their icons
    // across restarts. Keyed by page URL (not icon URL - see the
    // now-removed SharedPageFaviconIndex this replaced), and populated in
    // apply_favicon_to_tab. Deliberately not the icon-URL SharedFaviconCache
    // (that one's a session-only fetch-dedup cache, keyed differently and
    // not worth persisting - refetching a handful of icon bytes on next
    // launch is cheap).
    #[serde(default)]
    favicons: std::collections::HashMap<String, String>,
    // Hosts where content blocking is turned off for that specific site -
    // separate from Settings.content_blocking_enabled (the global on/off
    // switch), this is the per-site exception list toggled via the
    // toolbar's shield badge (see toggle_site_allowlist). Stored as plain
    // hostnames exactly as they appear in a tab's own URL (no public-
    // suffix-list-aware "registrable domain" normalization) - see
    // host_matches_allowlist's own comment for what that does and
    // doesn't cover.
    #[serde(default)]
    content_blocking_allowlist: Vec<String>,
    // Unix timestamp (ms, matching now_ms()) of the last time the
    // blocklist was successfully refreshed from the network - None until the first
    // refresh_blocklist call ever succeeds (fresh installs, or anyone
    // still on the compiled-in bundled list only). Set alongside
    // blocklist_entry_count by refresh_blocklist; both are display-only
    // (Settings UI) - they don't drive any logic themselves, since
    // load_initial_blocklist decides what to load purely from whether
    // blocklist_update.txt exists and parses to a sane size.
    #[serde(default)]
    last_blocklist_refresh: Option<i64>,
    // Entry count of the blocklist as of the last successful refresh -
    // shown next to last_blocklist_refresh in Settings. Not touched by
    // load_initial_blocklist (that only affects the live in-memory
    // BLOCKLIST), so on first launch after upgrading to this feature
    // it'll read None/0 even though the bundled list is already active -
    // that's expected, and resolves itself after the first refresh.
    #[serde(default)]
    blocklist_entry_count: Option<usize>,
    // Which installed extensions (by manifest id) are turned off - see
    // the "Extensions" module below. The manifests themselves (and which
    // ids *exist*) live on disk under the extensions directory, not here;
    // this is only the user's on/off choice, same division of labor as
    // content_blocking_allowlist above (global list lives elsewhere, this
    // file only holds the exception/override state).
    #[serde(default)]
    extensions: ExtensionSettings,
    // Per-site camera/microphone/geolocation/notifications decisions -
    // see the "Per-site permission memory" module above for why this
    // exists alongside WebView2's own native prompt/storage. Keyed by
    // normalize_host's output.
    #[serde(default)]
    site_permissions: std::collections::HashMap<String, SitePermissions>,
}


struct AppData {
    data: PersistedData,
    file_path: PathBuf,
}

type SharedAppData = Mutex<AppData>;

// --- Extensions ---
//
// A Kite extension is a folder under EXTENSIONS_DIR_NAME (inside the OS
// app-data dir, alongside kite_data.json) containing a manifest.json plus
// whatever JS/CSS files it references. There's no store/install flow yet -
// installing means dropping a folder there and clicking Reload in
// kite://extensions (see reload_extensions/open_extensions_folder).
//
// Design note this all hangs off: WebView2 re-runs every
// initialization_script on *every* navigation in that webview, not just
// once at creation (this is exactly why CONTEXT_MENU_SCRIPT/FAVICON_SCRIPT/
// PASSWORD_CAPTURE_SCRIPT need no per-navigation Rust logic today - see
// their own comments near the top of this file). So "does this extension
// apply to the page currently loaded" is answered in JS, at runtime, by
// the guard build_extension_script wraps around the extension's own code -
// Rust's job is only to decide which *enabled* extensions get an init
// script at all when a tab is created, once.
const EXTENSIONS_DIR_NAME: &str = "extensions";

#[derive(Clone, Serialize, Deserialize)]
struct ExtensionManifest {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    matches: Vec<String>,
    #[serde(default)]
    exclude_matches: Vec<String>,
    #[serde(default = "default_run_at")]
    run_at: String, // "document_start" | "document_idle"
    #[serde(default)]
    js: Vec<String>,
    #[serde(default)]
    css: Vec<String>,
    // Reserved for a future kite.* bridge (storage, messaging) - not
    // consumed anywhere yet, so nothing currently trusts this list for
    // anything security-relevant. Kept in the manifest shape now so
    // existing extensions don't need a format migration once it is.
    #[serde(default)]
    permissions: Vec<String>,
    // Set by the Chrome/Firefox importer (see ext_import.rs); absent for
    // hand-written and built-in extensions.
    #[serde(default)]
    imported_from: Option<String>,
    #[serde(default)]
    import_warnings: Vec<String>,
}
fn default_run_at() -> String {
    "document_start".to_string()
}

// What's actually held in memory once a manifest + its JS/CSS files have
// been read off disk - compiled_js is the ready-to-inject init script
// (see build_extension_script), not the raw manifest.
#[derive(Clone)]
struct LoadedExtension {
    manifest: ExtensionManifest,
    compiled_js: String,
    enabled: bool,
}

struct ExtensionManager {
    extensions: Vec<LoadedExtension>,
    // The directory extensions live in - kept around so
    // open_extensions_folder doesn't need to recompute it.
    dir: PathBuf,
}
type SharedExtensions = Mutex<ExtensionManager>;

// Persisted alongside PersistedData - just which ids are turned off. The
// manifests themselves (and which ids exist at all) are read fresh from
// disk in load_extensions, so there's nothing else about an extension
// worth duplicating into kite_data.json.
//
// This is an opt-IN (allow) list, not opt-out: an id has to be explicitly
// present here for its extension to run. Dropping a new folder into
// EXTENSIONS_DIR_NAME - or picking Kite up after not touching it for a
// while and finding extensions you don't recognize - should never silently
// start running code on every page. The person has to visit
// kite://extensions and flip it on themselves.
#[derive(Clone, Serialize, Deserialize, Default)]
struct ExtensionSettings {
    #[serde(default)]
    enabled_ids: Vec<String>,
}

// Display-only view of a LoadedExtension for kite://extensions - leaves
// out compiled_js (multi-KB of generated JS with nothing to show a user)
// and the manifest's raw permissions (nothing in the UI surfaces
// per-permission detail yet).
#[derive(Clone, Serialize)]
struct ExtensionInfo {
    id: String,
    name: String,
    version: String,
    matches: Vec<String>,
    enabled: bool,
    imported_from: Option<String>,
    import_warnings: Vec<String>,
}

fn extension_info(e: &LoadedExtension) -> ExtensionInfo {
    ExtensionInfo {
        id: e.manifest.id.clone(),
        name: e.manifest.name.clone(),
        version: e.manifest.version.clone(),
        matches: e.manifest.matches.clone(),
        enabled: e.enabled,
        imported_from: e.manifest.imported_from.clone(),
        import_warnings: e.manifest.import_warnings.clone(),
    }
}

// (glob_to_regex now lives in url_glob.rs - see the note there.)
// Wraps an extension's own JS/CSS in a guard that checks the *current*
// page's URL against its match/exclude patterns before doing anything -
// see the module comment above for why that check has to live here,
// client-side, rather than in Rust.
fn build_extension_script(manifest: &ExtensionManifest, js_body: &str, css_body: &str) -> String {
    let matches_js = serde_json::to_string(
        &manifest.matches.iter().map(|p| glob_to_regex(p)).collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let excludes_js = serde_json::to_string(
        &manifest.exclude_matches.iter().map(|p| glob_to_regex(p)).collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let run_idle = manifest.run_at == "document_idle";
    let ext_id_json = serde_json::to_string(&manifest.id).unwrap_or_else(|_| "\"unknown\"".to_string());
    let css_json = serde_json::to_string(css_body).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(function() {{
  const url = location.href;
  // Kite's own internal pages are off-limits to every extension, no
  // matter how broad its own matches/exclude_matches are - enforced here
  // rather than left to manifest authors, specifically so it holds even
  // for a deliberately broad "*://*/*" match (this is exactly what
  // exposed the bug: home.html loads over the ordinary dev-server
  // http://127.0.0.1:<port>/home.html origin, ordinary enough that a
  // wildcard match matches it too). Checking the pathname rather than a
  // fixed origin/scheme is deliberate - it holds the same whether
  // WebviewUrl::App resolves to the dev server, a custom scheme, or
  // whatever a real Windows build ends up serving assets from, and it
  // also covers every kite://<view> label (history/bookmarks/settings/
  // extensions/passwords) for free, since those are just home.html's own
  // JS switching which panel is shown, not separate page loads.
  if (/\/(home|crashed)\.html$/.test(location.pathname)) return;

  const matches = {matches_js};
  const excludes = {excludes_js};
  if (!matches.some(p => new RegExp(p).test(url))) return;
  if (excludes.some(p => new RegExp(p).test(url))) return;

  const run = function() {{
    if ({has_css}) {{
      const style = document.createElement('style');
      style.textContent = {css_json};
      (document.head || document.documentElement).appendChild(style);
    }}
    try {{
      {js_body}
    }} catch (e) {{
      console.error('[kite-extension:' + {ext_id_json} + ']', e);
    }}
  }};

  if ({run_idle} && document.readyState !== 'complete') {{
    document.addEventListener('DOMContentLoaded', run, {{ once: true }});
  }} else {{
    run();
  }}
}})();
"#,
        matches_js = matches_js,
        excludes_js = excludes_js,
        has_css = !css_body.is_empty(),
        css_json = css_json,
        js_body = js_body,
        ext_id_json = ext_id_json,
        run_idle = run_idle,
    )
}

// Recursively copies a directory tree. Used only by seed_bundled_extensions
// below - std::fs has no built-in recursive copy, and pulling in a crate
// like fs_extra for one call felt like more than this needed.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let dest_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            fs::copy(entry.path(), &dest_path)?;
        }
    }
    Ok(())
}

// Seeds the OS app-data extensions directory from the extensions bundled
// into the app as Tauri resources - but ONLY if that directory doesn't
// exist yet. This runs once, on first launch after install: it's what
// lets a fresh install "just have" the seven built-in extensions ready
// to enable in kite://extensions, without us ever overwriting a user's
// own manually-dropped extensions or their edits to the bundled ones on
// a later app update (existing app-data dir = never touched again).
fn seed_bundled_extensions(app: &tauri::AppHandle) {
    let Ok(ext_dir) = app.path().app_data_dir().map(|d| d.join(EXTENSIONS_DIR_NAME)) else {
        return;
    };
    if ext_dir.exists() {
        return; // not first run - leave it alone
    }
    let Ok(bundled_dir) = app.path().resolve("extensions", tauri::path::BaseDirectory::Resource) else {
        eprintln!("[kite] could not resolve bundled extensions resource dir");
        return;
    };
    if let Err(e) = copy_dir_recursive(&bundled_dir, &ext_dir) {
        eprintln!("[kite] failed to seed extensions from bundle: {e}");
    } else {
        eprintln!("[kite] seeded bundled extensions into {:?}", ext_dir);
    }
}

// Scans EXTENSIONS_DIR_NAME and builds a fresh ExtensionManager from
// whatever's on disk right now, checking each id against the persisted
// enabled list (opt-in, not opt-out - see ExtensionSettings). Used both at
// startup (see setup() below) and on demand by reload_extensions, so
// dropping a new extension's folder in never needs more than a click to
// pick up - but it starts disabled until that click happens.
fn load_extensions(app: &tauri::AppHandle) -> ExtensionManager {
    let dir = app
        .path()
        .app_data_dir()
        .unwrap_or_default()
        .join(EXTENSIONS_DIR_NAME);

    let enabled_ids = {
        let state = app.state::<SharedAppData>();
        // Assigning the clone to a named binding first (rather than
        // letting it be the block's tail expression) forces the
        // MutexGuard temporary to drop at the end of *this* statement,
        // before `state` itself goes out of scope - inlining the clone()
        // call as the tail expression instead trips a real borrowck edge
        // case where the guard is treated as needing to outlive `state`.
        let ids = state.lock_recover().data.extensions.enabled_ids.clone();
        ids
    };

    let mut extensions = Vec::new();
    if let Ok(read) = fs::read_dir(&dir) {
        for entry in read.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("manifest.json");
            let raw = match fs::read_to_string(&manifest_path) {
                Ok(raw) => raw,
                Err(_) => continue, // no manifest.json here - not an extension folder
            };
            let manifest: ExtensionManifest = match serde_json::from_str(&raw) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[kite] bad extension manifest at {:?}: {e}", manifest_path);
                    continue;
                }
            };
            let js_body: String = manifest
                .js
                .iter()
                .filter_map(|f| {
                    // A manifest (now possibly an imported one) must not be
                    // able to point js/css outside its own folder.
                    let rel = ext_import::normalize_rel_path(f)?;
                    fs::read_to_string(path.join(rel)).ok()
                })
                .collect::<Vec<_>>()
                .join("\n;\n");
            let css_body: String = manifest
                .css
                .iter()
                .filter_map(|f| {
                    let rel = ext_import::normalize_rel_path(f)?;
                    fs::read_to_string(path.join(rel)).ok()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let compiled_js = build_extension_script(&manifest, &js_body, &css_body);
            let enabled = enabled_ids.contains(&manifest.id);
            extensions.push(LoadedExtension { manifest, compiled_js, enabled });
        }
    }
    ExtensionManager { extensions, dir }
}

#[tauri::command]
fn list_extensions(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<ExtensionInfo>, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedExtensions>();
    let mgr = state.lock_recover();
    Ok(mgr.extensions.iter().map(extension_info).collect())
}

// Toggling doesn't restart anything: it flips the in-memory flag (read by
// create_tab_webview for the *next* tab/navigation, same as every other
// setting in this file - e.g. set_content_blocking doesn't retroactively
// unblock a page already loaded) and persists the enabled-id list to
// kite_data.json via the same lock/save path content_blocking_allowlist
// uses.
#[tauri::command]
fn set_extension_enabled(webview: tauri::Webview, app: tauri::AppHandle, id: String, enabled: bool) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedExtensions>();
        let mut mgr = state.lock_recover();
        let Some(ext) = mgr.extensions.iter_mut().find(|e| e.manifest.id == id) else {
            return Err(format!("unknown extension: {id}"));
        };
        ext.enabled = enabled;
    }
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        let ids = &mut st.data.extensions.enabled_ids;
        ids.retain(|d| d != &id);
        if enabled {
            ids.push(id);
        }
    }
    save_persisted_data(&app);
    Ok(())
}

// Re-scans disk and rebuilds every LoadedExtension from scratch (same
// load_extensions used at startup), then swaps the result into
// SharedExtensions in one lock. Returns the fresh list so the frontend
// can re-render immediately without a second round trip.
#[tauri::command]
fn reload_extensions(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<ExtensionInfo>, String> {
    require_chrome(&webview)?;
    let reloaded = load_extensions(&app);
    let infos: Vec<ExtensionInfo> = reloaded.extensions.iter().map(extension_info).collect();

    let state = app.state::<SharedExtensions>();
    *state.lock_recover() = reloaded;
    Ok(infos)
}

// Lets "Open extensions folder" in kite://extensions reveal where to drop
// a new extension's files - same opener call show_download_in_folder
// already uses for downloads. Creates the folder first since a fresh
// install won't have one yet.
#[tauri::command]
fn open_extensions_folder(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let dir = {
        let state = app.state::<SharedExtensions>();
        // Same fix as load_extensions above - name the clone before the
        // block ends instead of leaving it as the tail expression.
        let path = state.lock_recover().dir.clone();
        path
    };
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    app.opener().reveal_item_in_dir(&dir).map_err(|e| e.to_string())
}

// --- Extension import (Chrome / Chromium-family / Firefox) ---
//
// The conversion logic lives in ext_import.rs (and is unit-tested there);
// these are the thin Tauri commands around it. Imports land in the same
// extensions folder as hand-dropped extensions, always disabled - the
// person still has to switch them on, same opt-in as every other extension.

// Finds extensions already installed in this machine's other browsers.
// Reads a lot of small files, so it runs on the blocking pool rather than
// the UI thread.
#[tauri::command]
async fn scan_importable_extensions(webview: tauri::Webview) -> Result<Vec<ext_import::Candidate>, String> {
    require_chrome(&webview)?;
    tauri::async_runtime::spawn_blocking(|| ext_import::scan_installed(&ext_import::ScanRoots::from_env()))
        .await
        .map_err(|e| e.to_string())
}

// "Import from file / folder": native picker for a .crx/.xpi/.zip or an
// unpacked extension folder. kind is "file" | "folder". None = cancelled.
#[tauri::command]
async fn pick_extension_source(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    kind: String,
) -> Result<Option<String>, String> {
    require_chrome(&webview)?;
    if kind != "file" && kind != "folder" {
        return Err("kind must be \"file\" or \"folder\"".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        use tauri_plugin_dialog::DialogExt;
        let (tx, rx) = std::sync::mpsc::channel();
        let builder = app.dialog().file();
        if kind == "folder" {
            builder.pick_folder(move |picked| {
                let _ = tx.send(picked);
            });
        } else {
            builder
                .add_filter("Browser extension", &["crx", "xpi", "zip"])
                .pick_file(move |picked| {
                    let _ = tx.send(picked);
                });
        }
        let picked = rx.recv().map_err(|e| e.to_string())?;
        match picked {
            None => Ok(None),
            Some(fp) => Ok(Some(fp.into_path().map_err(|e| e.to_string())?.to_string_lossy().to_string())),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Deserialize)]
struct ImportRequest {
    path: String,
    // Present for scan-based imports (which browser it came from); absent
    // for a manually picked file/folder, where ext_import derives them.
    tag: Option<String>,
    label: Option<String>,
    ext_id: Option<String>,
}

#[derive(Serialize)]
struct ImportResult {
    outcomes: Vec<ext_import::ImportOutcome>,
    extensions: Vec<ExtensionInfo>,
}

#[tauri::command]
async fn import_extensions(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    requests: Vec<ImportRequest>,
) -> Result<ImportResult, String> {
    require_chrome(&webview)?;
    if requests.is_empty() {
        return Err("nothing selected to import".to_string());
    }
    if requests.len() > 64 {
        return Err("too many extensions selected at once".to_string());
    }
    let ext_root = {
        let state = app.state::<SharedExtensions>();
        let dir = state.lock_recover().dir.clone();
        dir
    };

    let outcomes = tauri::async_runtime::spawn_blocking(move || {
        requests
            .iter()
            .map(|r| {
                // label is only ever shown back to the person; keep it short.
                let label = r.label.as_ref().map(|l| l.chars().take(40).collect::<String>());
                ext_import::import_from_path(
                    &ext_root,
                    std::path::Path::new(&r.path),
                    r.tag.as_deref(),
                    label.as_deref(),
                    r.ext_id.as_deref(),
                )
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| e.to_string())?;

    // Re-importing replaces the code, so anything that was enabled goes
    // back to disabled until the person turns it on again.
    let touched: Vec<String> = outcomes
        .iter()
        .flat_map(|o| o.imported.iter().map(|i| i.id.clone()))
        .collect();
    if !touched.is_empty() {
        {
            let state = app.state::<SharedAppData>();
            let mut st = state.lock_recover();
            st.data.extensions.enabled_ids.retain(|id| !touched.contains(id));
        }
        save_persisted_data(&app);
    }

    let reloaded = load_extensions(&app);
    let extensions: Vec<ExtensionInfo> = reloaded.extensions.iter().map(extension_info).collect();
    {
        let state = app.state::<SharedExtensions>();
        *state.lock_recover() = reloaded;
    }
    Ok(ImportResult { outcomes, extensions })
}

// --- Free Download Manager integration ---
//
// Mechanics (finding fdm.exe, building the command line, launching it)
// live in fdm.rs. This section is the settings surface plus the decision
// of when a browser download gets handed off.

#[derive(Serialize)]
struct FdmStatus {
    enabled: bool,
    // Where fdm.exe was found (configured path, else a standard install
    // location). None -> not installed / not found.
    found_path: Option<String>,
    custom_path: Option<String>,
    args: String,
    default_args: String,
}

fn fdm_status_now(app: &tauri::AppHandle) -> FdmStatus {
    let (enabled, custom_path, args) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        let s = &st.data.settings;
        (s.fdm_enabled, s.fdm_path.clone(), s.fdm_args.clone())
    };
    FdmStatus {
        enabled,
        found_path: fdm::find(custom_path.as_deref()).map(|p| p.to_string_lossy().to_string()),
        custom_path,
        args,
        default_args: fdm::DEFAULT_ARGS.to_string(),
    }
}

#[tauri::command]
fn get_fdm_status(webview: tauri::Webview, app: tauri::AppHandle) -> Result<FdmStatus, String> {
    require_chrome(&webview)?;
    Ok(fdm_status_now(&app))
}

// Refuses to turn the feature on while FDM can't be found, so "enabled"
// never silently means "every download goes nowhere".
#[tauri::command]
fn set_fdm_enabled(webview: tauri::Webview, app: tauri::AppHandle, enabled: bool) -> Result<FdmStatus, String> {
    require_chrome(&webview)?;
    if enabled && fdm_status_now(&app).found_path.is_none() {
        return Err(
            "Free Download Manager wasn't found. Install it, or use \"Locate fdm.exe\" to point Kite at it."
                .to_string(),
        );
    }
    {
        let state = app.state::<SharedAppData>();
        state.lock_recover().data.settings.fdm_enabled = enabled;
    }
    save_persisted_data(&app);
    Ok(fdm_status_now(&app))
}

#[tauri::command]
async fn choose_fdm_path(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Option<FdmStatus>, String> {
    require_chrome(&webview)?;
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || -> Result<Option<std::path::PathBuf>, String> {
        use tauri_plugin_dialog::DialogExt;
        let (tx, rx) = std::sync::mpsc::channel();
        app_for_dialog
            .dialog()
            .file()
            .add_filter("Free Download Manager", &["exe"])
            .pick_file(move |p| {
                let _ = tx.send(p);
            });
        match rx.recv().map_err(|e| e.to_string())? {
            None => Ok(None),
            Some(fp) => Ok(Some(fp.into_path().map_err(|e| e.to_string())?)),
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let Some(path) = picked else { return Ok(None) };
    if !fdm::is_fdm_exe_name(&path) {
        return Err("That isn't fdm.exe - pick the Free Download Manager executable.".to_string());
    }
    {
        let state = app.state::<SharedAppData>();
        state.lock_recover().data.settings.fdm_path = Some(path.to_string_lossy().to_string());
    }
    save_persisted_data(&app);
    Ok(Some(fdm_status_now(&app)))
}

#[tauri::command]
fn set_fdm_args(webview: tauri::Webview, app: tauri::AppHandle, args: String) -> Result<FdmStatus, String> {
    require_chrome(&webview)?;
    let args: String = args.trim().chars().take(200).collect();
    {
        let state = app.state::<SharedAppData>();
        state.lock_recover().data.settings.fdm_args =
            if args.is_empty() { default_fdm_args() } else { args };
    }
    save_persisted_data(&app);
    Ok(fdm_status_now(&app))
}

// Settings' "send a test link": lets the person confirm the handoff works
// on *their* machine (the one part that depends on FDM's own CLI) without
// having to trigger a real download.
#[tauri::command]
fn send_test_link_to_fdm(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (custom, args) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        (st.data.settings.fdm_path.clone(), st.data.settings.fdm_args.clone())
    };
    let exe = fdm::find(custom.as_deref()).ok_or("Free Download Manager wasn't found")?;
    let url = Url::parse("https://www.freedownloadmanager.org/").map_err(|e| e.to_string())?;
    fdm::launch(&exe, &args, &url)
}

// Called from the on_download hook. true = handed off (caller cancels
// Kite's own download); false = not handled, Kite downloads as usual - so
// every "can't / shouldn't" path (feature off, private tab, odd URL
// scheme, FDM missing, launch error) degrades to a normal download.
fn try_hand_off_to_fdm(app: &tauri::AppHandle, source_label: &str, url: &Url) -> bool {
    let (enabled, custom, args) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        let s = &st.data.settings;
        (s.fdm_enabled, s.fdm_path.clone(), s.fdm_args.clone())
    };
    if !enabled || !fdm::is_handoff_url(url) {
        return false;
    }
    // Private tabs never leave a trace in Kite; FDM keeps its own history,
    // so a private download is not sent there.
    let is_private = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == source_label)
            .map(|t| t.is_private)
            .unwrap_or(false)
    };
    if is_private {
        return false;
    }
    let Some(exe) = fdm::find(custom.as_deref()) else {
        eprintln!("[kite] FDM handoff enabled but fdm.exe not found; downloading in Kite instead");
        return false;
    };
    match fdm::launch(&exe, &args, url) {
        Ok(()) => {
            eprintln!("[kite] download handed to Free Download Manager: {url}");
            true
        }
        Err(e) => {
            eprintln!("[kite] FDM handoff failed ({e}); downloading in Kite instead");
            false
        }
    }
}

// --- Password vault ---
//
// Deliberately separate from PersistedData/AppData above (own file, own
// Mutex, own encryption) - saved logins are more sensitive than history/
// bookmarks and get their own security model: everything at rest is
// encrypted under a key derived from a master password the user chooses,
// via Argon2id (VaultFile::kdf_salt is the only thing about that password
// ever written to disk). The derived key itself only ever lives in
// VaultRuntime, in memory, for as long as the vault is unlocked - see
// vault_create/vault_unlock/vault_lock.
//
// Phase 1 (this file, right now) only covers creating/unlocking/locking
// an empty vault - `entries` is wired up but unused until the save/
// autofill phases land on top of this.

#[derive(Clone, Serialize, Deserialize)]
struct EncryptedVaultEntry {
    // Not read/written anywhere yet - see the module comment above.
    // Each entry will get its own random nonce (never reused across
    // entries, unlike the single verifier nonce) once save-password
    // lands, so the shape is established now rather than migrated later.
    nonce: String,
    ciphertext: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct VaultFile {
    // Base64 - random per vault, fixed for its lifetime. Combined with
    // the user's master password (never itself stored) via Argon2id to
    // re-derive the same 256-bit key on every unlock.
    kdf_salt: String,
    // Base64 nonce + ciphertext for VAULT_VERIFIER_PLAINTEXT under the
    // derived key - see that constant's own comment for what this proves.
    verifier_nonce: String,
    verifier_ciphertext: String,
    #[serde(default)]
    entries: Vec<EncryptedVaultEntry>,
}

// The in-memory-only counterpart to VaultFile - never serialized, and in
// particular `key` must never end up anywhere near serde_json::to_string.
// `key` is None whenever the vault is locked (including "no vault has
// ever been created yet"); Some(...) only while unlocked, cleared (and
// zeroized) by vault_lock and on process exit via VaultRuntime's Drop.
struct VaultRuntime {
    file_path: PathBuf,
    key: Option<[u8; VAULT_KEY_LEN]>,
}

impl Drop for VaultRuntime {
    fn drop(&mut self) {
        if let Some(key) = &mut self.key {
            key.zeroize();
        }
    }
}

type SharedVaultState = Mutex<VaultRuntime>;

#[derive(Serialize)]
struct VaultStatusPayload {
    // Whether kite_passwords.json exists on disk at all - false means
    // "never set up a vault", which the UI uses to show the creation
    // form instead of the unlock form.
    exists: bool,
    unlocked: bool,
}

fn vault_file_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(PASSWORDS_FILE_NAME))
}

fn load_vault_file(path: &PathBuf) -> Option<VaultFile> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_vault_file(path: &PathBuf, file: &VaultFile) -> Result<(), String> {
    let json = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    fs::write(path, json).map_err(|e| e.to_string())
}

// Argon2id with this crate's default parameters (19 MiB memory, 2
// iterations, 1 lane - OWASP's current baseline recommendation for
// interactive login) turns the master password + salt into a 256-bit
// AES key. Deliberately slow (tens of ms) - that cost is the whole point
// against offline guessing if kite_passwords.json is ever stolen.
fn derive_vault_key(password: &str, salt: &[u8]) -> Result<[u8; VAULT_KEY_LEN], String> {
    let mut key = [0u8; VAULT_KEY_LEN];
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| format!("key derivation failed: {e}"))?;
    Ok(key)
}

fn vault_encrypt(key: &[u8; VAULT_KEY_LEN], plaintext: &[u8]) -> Result<(String, String), String> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut nonce_bytes = [0u8; VAULT_NONCE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|e| format!("encryption failed: {e}"))?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(nonce_bytes),
        base64::engine::general_purpose::STANDARD.encode(ciphertext),
    ))
}

fn vault_decrypt(
    key: &[u8; VAULT_KEY_LEN],
    nonce_b64: &str,
    ciphertext_b64: &str,
) -> Result<Vec<u8>, String> {
    let nonce_bytes = base64::engine::general_purpose::STANDARD
        .decode(nonce_b64)
        .map_err(|e| e.to_string())?;
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(ciphertext_b64)
        .map_err(|e| e.to_string())?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(&nonce_bytes);
    cipher
        .decrypt(nonce, ciphertext.as_ref())
        // AES-GCM's auth tag fails this on *any* mismatch - wrong key
        // (i.e. wrong master password) or tampered ciphertext alike -
        // which is exactly the "prove the password was correct" check
        // vault_unlock relies on. Deliberately vague message: don't leak
        // which of "wrong password" vs "corrupt file" happened.
        .map_err(|_| "decryption failed".to_string())
}

#[tauri::command]
fn vault_status(webview: tauri::Webview, app: tauri::AppHandle) -> Result<VaultStatusPayload, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedVaultState>();
    let st = state.lock_recover();
    Ok(VaultStatusPayload {
        exists: st.file_path.exists(),
        unlocked: st.key.is_some(),
    })
}

#[tauri::command]
fn vault_create(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    master_password: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    if master_password.len() < 8 {
        return Err("Master password must be at least 8 characters.".to_string());
    }

    let state = app.state::<SharedVaultState>();
    let mut st = state.lock_recover();
    if st.file_path.exists() {
        return Err("A vault already exists.".to_string());
    }

    let mut salt = [0u8; VAULT_SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let key = derive_vault_key(&master_password, &salt)?;
    let (verifier_nonce, verifier_ciphertext) = vault_encrypt(&key, VAULT_VERIFIER_PLAINTEXT)?;

    let file = VaultFile {
        kdf_salt: base64::engine::general_purpose::STANDARD.encode(salt),
        verifier_nonce,
        verifier_ciphertext,
        entries: Vec::new(),
    };
    save_vault_file(&st.file_path, &file)?;
    st.key = Some(key);
    Ok(())
}

#[tauri::command]
// Shared by vault_unlock and vault_unlock_and_save_login - derives a key
// from a candidate master password against the vault's stored salt and
// confirms it's correct via the verifier (see VAULT_VERIFIER_PLAINTEXT's
// own comment for how). Doesn't touch VaultRuntime.key itself; callers
// decide what to do with a correct key.
fn verify_master_password(file: &VaultFile, master_password: &str) -> Result<[u8; VAULT_KEY_LEN], String> {
    let salt = base64::engine::general_purpose::STANDARD
        .decode(&file.kdf_salt)
        .map_err(|e| e.to_string())?;
    let key = derive_vault_key(master_password, &salt)?;
    vault_decrypt(&key, &file.verifier_nonce, &file.verifier_ciphertext)
        .map_err(|_| "Incorrect master password.".to_string())?;
    Ok(key)
}

#[tauri::command]
fn vault_unlock(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    master_password: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedVaultState>();
    let mut st = state.lock_recover();

    let file = load_vault_file(&st.file_path).ok_or_else(|| "No vault found.".to_string())?;
    let key = verify_master_password(&file, &master_password)?;

    st.key = Some(key);
    Ok(())
}

#[tauri::command]
fn vault_lock(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedVaultState>();
    let mut st = state.lock_recover();
    if let Some(mut key) = st.key.take() {
        key.zeroize();
    }
    Ok(())
}

// Called when the person clicks "Save" on the login-save prompt
// (main.js's login-save-prompt-save-btn) - encrypts the pending capture
// for this tab and writes it into kite_passwords.json. If an entry for
// the same host+username already exists, this replaces its ciphertext
// in place rather than appending a duplicate, so logging into the same
// site again (password change, or just a second visit) updates the
// existing entry instead of accumulating copies.
#[tauri::command]
fn vault_save_login(webview: tauri::Webview, app: tauri::AppHandle, tab_label: String) -> Result<(), String> {
    require_chrome(&webview)?;

    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst
        .key
        .ok_or_else(|| "Vault is locked. Unlock it in Passwords to save.".to_string())?;

    encrypt_and_store_login(&app, &vst.file_path, &key, &tab_label)
}

// Backs the login-save prompt's inline "Enter master password to save"
// form (main.js shows this instead of a plain error when Save is clicked
// while the vault happens to be locked) - verifies the password and
// saves the pending capture in one round trip, rather than making the
// person separately unlock in the Passwords view first and then come
// back and click Save again. Doesn't leave the vault unlocked afterward
// on a wrong password (verify_master_password errors out before
// touching st.key), and *does* leave it unlocked on success, same as a
// normal vault_unlock would - there's no reason to make someone unlock
// twice just because the first unlock happened to come from this form.
#[tauri::command]
fn vault_unlock_and_save_login(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    master_password: String,
    tab_label: String,
) -> Result<(), String> {
    require_chrome(&webview)?;

    let vault_state = app.state::<SharedVaultState>();
    let mut vst = vault_state.lock_recover();
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "No vault found.".to_string())?;
    let key = verify_master_password(&file, &master_password)?;
    vst.key = Some(key);

    encrypt_and_store_login(&app, &vst.file_path, &key, &tab_label)
}

// Shared by vault_save_login and vault_unlock_and_save_login - both have
// already resolved a valid key by the time they call this; this is just
// "encrypt the pending capture for tab_label and write it into the vault
// file at file_path", identical either way.
fn encrypt_and_store_login(
    app: &tauri::AppHandle,
    file_path: &PathBuf,
    key: &[u8; VAULT_KEY_LEN],
    tab_label: &str,
) -> Result<(), String> {
    let pending_state = app.state::<SharedPendingLogins>();
    let mut pending = pending_state.lock_recover();
    let capture = pending
        .0
        .remove(tab_label)
        .ok_or_else(|| "Nothing to save.".to_string())?;
    drop(pending);

    let mut file = load_vault_file(file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    let plaintext = VaultEntryPlaintext {
        host: capture.host,
        username: capture.username,
        password: capture.password,
    };
    let plaintext_bytes = serde_json::to_vec(&VaultRecordPlaintext::Login(plaintext.clone()))
        .map_err(|e| e.to_string())?;
    let (nonce, ciphertext) = vault_encrypt(key, &plaintext_bytes)?;

    // Decrypting every existing entry just to find a host+username match
    // is fine at the scale a personal password vault actually reaches
    // (tens to low hundreds of entries, not millions) - simplicity here
    // matters more than an index that would need to be kept in sync with
    // the encrypted store on every write.
    let existing_index = file.entries.iter().position(|e| {
        vault_decrypt(key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
            .is_some_and(|rec| matches!(
                rec,
                VaultRecordPlaintext::Login(existing)
                    if existing.host.eq_ignore_ascii_case(&plaintext.host) && existing.username == plaintext.username
            ))
    });

    let new_entry = EncryptedVaultEntry { nonce, ciphertext };
    let was_update = existing_index.is_some();
    match existing_index {
        Some(i) => file.entries[i] = new_entry,
        None => file.entries.push(new_entry),
    }

    save_vault_file(file_path, &file)?;
    // No management UI to confirm this in yet (that's Phase 5) - this is
    // the only way to verify a save actually landed on disk until then.
    // Never logs the password, only the fact and shape of the write.
    eprintln!(
        "[kite] vault {} entry for {} (username={:?}) - {} entries total",
        if was_update { "updated" } else { "saved new" },
        plaintext.host,
        plaintext.username,
        file.entries.len()
    );
    Ok(())
}

// Called for "Not now" and the prompt's close (x) button alike - neither
// saves anything, both just clear the pending capture for this tab so
// the prompt won't keep reappearing for the same login attempt. Doesn't
// persist any "don't ask for this site again" preference; a future
// submit on the same site will prompt again, same as most browsers'
// lightweight dismiss (as opposed to their separate, explicit "never
// save for this site" list, which isn't in scope here).
#[tauri::command]
fn vault_dismiss_login(webview: tauri::Webview, app: tauri::AppHandle, tab_label: String) -> Result<(), String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedPendingLogins>();
    let mut pending = state.lock_recover();
    pending.0.remove(&tab_label);
    Ok(())
}

// What the Passwords library view actually lists - see vault_list_logins.
// Deliberately no password field, same reasoning as LoginCapturePayload:
// the list itself should never carry plaintext passwords over IPC, only
// vault_reveal_login (an explicit "Show" click) or vault_copy_login_password
// (an explicit "Copy" click, which never even returns to JS - see below)
// should ever cause a password to leave Rust.
#[derive(Clone, Serialize)]
struct VaultLoginSummary {
    host: String,
    username: String,
}

// Shared by vault_reveal_login/vault_copy_login_password/vault_delete_login
// - locates the one entry (by index, so callers can both read and mutate)
// matching a host+username pair the frontend already learned about from
// vault_list_logins. Requires the vault to already be unlocked; callers
// are responsible for that check (they need the key for other reasons
// anyway - see each command below).
fn find_vault_entry_index(
    file: &VaultFile,
    key: &[u8; VAULT_KEY_LEN],
    host: &str,
    username: &str,
) -> Option<usize> {
    file.entries.iter().position(|e| {
        vault_decrypt(key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
            .is_some_and(|rec| matches!(
                rec,
                VaultRecordPlaintext::Login(existing)
                    if existing.host.eq_ignore_ascii_case(host) && existing.username == username
            ))
    })
}

// Populates the Passwords library view's list - see VaultLoginSummary's
// own comment for why this never includes a password. Cards/addresses
// living in the same `entries` Vec are simply skipped here (filter_map
// discards anything parse_vault_record doesn't resolve to a Login).
#[tauri::command]
fn vault_list_logins(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<VaultLoginSummary>, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    let mut summaries: Vec<VaultLoginSummary> = file
        .entries
        .iter()
        .filter_map(|e| {
            vault_decrypt(&key, &e.nonce, &e.ciphertext)
                .ok()
                .and_then(|bytes| parse_vault_record(&bytes))
                .and_then(|rec| match rec {
                    VaultRecordPlaintext::Login(p) => Some(VaultLoginSummary {
                        host: p.host,
                        username: p.username,
                    }),
                    _ => None,
                })
        })
        .collect();
    summaries.sort_by(|a, b| a.host.cmp(&b.host).then(a.username.cmp(&b.username)));
    Ok(summaries)
}

// Backs the "Show" toggle on a saved login row - the one command in this
// group that hands a plaintext password to the frontend at all, and only
// because displaying it inline is the whole point of a "Show" button.
#[tauri::command]
fn vault_reveal_login(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    host: String,
    username: String,
) -> Result<String, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_vault_entry_index(&file, &key, &host, &username).ok_or_else(|| "Login not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    let plaintext: VaultEntryPlaintext = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(plaintext.password)
}

// Backs the "Copy" button - deliberately never returns the password to
// JS at all (Result<(), String>, not Result<String, String>) and writes
// straight to the OS clipboard instead, the same way report_context_menu's
// "Copy Image Address" does via app.clipboard(). A password that only
// ever needs to be pasted somewhere else has no reason to pass through
// the webview/DOM even transiently the way vault_reveal_login's does.
#[tauri::command]
fn vault_copy_login_password(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    host: String,
    username: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_vault_entry_index(&file, &key, &host, &username).ok_or_else(|| "Login not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    let plaintext: VaultEntryPlaintext = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    app.clipboard().write_text(plaintext.password).map_err(|e| e.to_string())
}

// Backs the "Delete" button on a saved login row.
#[tauri::command]
fn vault_delete_login(webview: tauri::Webview, app: tauri::AppHandle, host: String, username: String) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let mut file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_vault_entry_index(&file, &key, &host, &username).ok_or_else(|| "Login not found.".to_string())?;
    file.entries.remove(idx);
    save_vault_file(&vst.file_path, &file)
}

// --- Payment cards & addresses ---
//
// Live in the exact same encrypted `entries` Vec as logins (see
// VaultRecordPlaintext) - same file, same master password, same
// Argon2id-derived key, same "nothing plaintext touches disk" guarantee.
// Unlike logins there's no page-capture flow (see vault_save_login): the
// person types these directly into a Library form, so save/reveal here
// just take the full field set as command arguments.

// Mirrors find_vault_entry_index but for a card, keyed by its
// user-chosen `label` (the natural unique key here, since unlike a login
// there's no host+username pair to match on).
fn find_card_index(file: &VaultFile, key: &[u8; VAULT_KEY_LEN], label: &str) -> Option<usize> {
    file.entries.iter().position(|e| {
        vault_decrypt(key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
            .is_some_and(|rec| matches!(rec, VaultRecordPlaintext::Card(c) if c.label == label))
    })
}

fn find_address_index(file: &VaultFile, key: &[u8; VAULT_KEY_LEN], label: &str) -> Option<usize> {
    file.entries.iter().position(|e| {
        vault_decrypt(key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
            .is_some_and(|rec| matches!(rec, VaultRecordPlaintext::Address(a) if a.label == label))
    })
}

// What the "Payment methods" list actually shows - deliberately never the
// full card number or CVV, same reasoning as VaultLoginSummary excluding
// the password. `last4` is enough to tell cards apart at a glance; the
// full number only ever leaves Rust via vault_reveal_card (an explicit
// "Show" click) or the autofill script itself.
#[derive(Clone, Serialize)]
struct VaultCardSummary {
    label: String,
    cardholder_name: String,
    last4: String,
    expiry_month: String,
    expiry_year: String,
}

#[derive(Clone, Serialize)]
struct VaultAddressSummary {
    label: String,
    full_name: String,
    city: String,
    country: String,
}

// Backs the "Add card"/"Edit card" form. `label` doubles as the update
// key: saving again with a label that already exists overwrites that
// card in place (same upsert pattern as encrypt_and_store_login),
// otherwise it's appended as new.
#[tauri::command]
fn vault_save_card(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    label: String,
    cardholder_name: String,
    card_number: String,
    expiry_month: String,
    expiry_year: String,
    cvv: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let mut file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    // Strip everything but digits so "4111 1111 1111 1111" (however the
    // person typed or pasted it) is stored identically to
    // "4111111111111111" - spacing is purely a display concern, handled
    // client-side, never part of what's actually encrypted.
    let digits_only: String = card_number.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits_only.is_empty() {
        return Err("Card number is required.".to_string());
    }

    let record = VaultRecordPlaintext::Card(VaultCardPlaintext {
        label: label.clone(),
        cardholder_name,
        card_number: digits_only,
        expiry_month,
        expiry_year,
        cvv,
    });
    let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let (nonce, ciphertext) = vault_encrypt(&key, &bytes)?;
    let new_entry = EncryptedVaultEntry { nonce, ciphertext };

    match find_card_index(&file, &key, &label) {
        Some(i) => file.entries[i] = new_entry,
        None => file.entries.push(new_entry),
    }
    save_vault_file(&vst.file_path, &file)
}

#[tauri::command]
fn vault_save_address(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    label: String,
    full_name: String,
    address_line1: String,
    address_line2: String,
    city: String,
    state: String,
    postal_code: String,
    country: String,
    phone: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let mut file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    let record = VaultRecordPlaintext::Address(VaultAddressPlaintext {
        label: label.clone(),
        full_name,
        address_line1,
        address_line2,
        city,
        state,
        postal_code,
        country,
        phone,
    });
    let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let (nonce, ciphertext) = vault_encrypt(&key, &bytes)?;
    let new_entry = EncryptedVaultEntry { nonce, ciphertext };

    match find_address_index(&file, &key, &label) {
        Some(i) => file.entries[i] = new_entry,
        None => file.entries.push(new_entry),
    }
    save_vault_file(&vst.file_path, &file)
}

// Populates the "Payment methods" list - cards/logins/addresses share one
// entries Vec (see the module comment above), so anything that isn't a
// Card is simply skipped.
#[tauri::command]
fn vault_list_cards(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<VaultCardSummary>, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    let mut cards: Vec<VaultCardSummary> = file
        .entries
        .iter()
        .filter_map(|e| {
            vault_decrypt(&key, &e.nonce, &e.ciphertext)
                .ok()
                .and_then(|bytes| parse_vault_record(&bytes))
        })
        .filter_map(|rec| match rec {
            VaultRecordPlaintext::Card(c) => {
                let last4 = if c.card_number.len() >= 4 {
                    c.card_number[c.card_number.len() - 4..].to_string()
                } else {
                    c.card_number.clone()
                };
                Some(VaultCardSummary {
                    label: c.label,
                    cardholder_name: c.cardholder_name,
                    last4,
                    expiry_month: c.expiry_month,
                    expiry_year: c.expiry_year,
                })
            }
            _ => None,
        })
        .collect();
    cards.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(cards)
}

#[tauri::command]
fn vault_list_addresses(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<VaultAddressSummary>, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;

    let mut addresses: Vec<VaultAddressSummary> = file
        .entries
        .iter()
        .filter_map(|e| {
            vault_decrypt(&key, &e.nonce, &e.ciphertext)
                .ok()
                .and_then(|bytes| parse_vault_record(&bytes))
        })
        .filter_map(|rec| match rec {
            VaultRecordPlaintext::Address(a) => Some(VaultAddressSummary {
                label: a.label,
                full_name: a.full_name,
                city: a.city,
                country: a.country,
            }),
            _ => None,
        })
        .collect();
    addresses.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(addresses)
}

// Backs the "Show" toggle on a saved card row, and is also what the
// (Stage 2) autofill trigger will call to get the full number/CVV to
// write into a checkout page - same "only an explicit action reveals the
// sensitive fields" rule as vault_reveal_login.
#[tauri::command]
fn vault_reveal_card(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<VaultCardPlaintext, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_card_index(&file, &key, &label).ok_or_else(|| "Card not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    match parse_vault_record(&bytes) {
        Some(VaultRecordPlaintext::Card(c)) => Ok(c),
        _ => Err("Card not found.".to_string()),
    }
}

// Addresses aren't secret the way a password/CVV is, but reveal still
// goes through its own explicit command (rather than folding full details
// into vault_list_addresses) for the same reason vault_list_logins holds
// back the password - the list view is a glance, not a dump of everything
// stored, and Stage 2's autofill trigger needs exactly this full shape.
#[tauri::command]
fn vault_reveal_address(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<VaultAddressPlaintext, String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_address_index(&file, &key, &label).ok_or_else(|| "Address not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    match parse_vault_record(&bytes) {
        Some(VaultRecordPlaintext::Address(a)) => Ok(a),
        _ => Err("Address not found.".to_string()),
    }
}

#[tauri::command]
fn vault_delete_card(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let mut file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_card_index(&file, &key, &label).ok_or_else(|| "Card not found.".to_string())?;
    file.entries.remove(idx);
    save_vault_file(&vst.file_path, &file)
}

#[tauri::command]
fn vault_delete_address(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<(), String> {
    require_chrome(&webview)?;
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let mut file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_address_index(&file, &key, &label).ok_or_else(|| "Address not found.".to_string())?;
    file.entries.remove(idx);
    save_vault_file(&vst.file_path, &file)
}

// Tauri's ACL/capabilities system only auto-restricts *core* and *plugin*
// commands by default - commands we register ourselves via invoke_handler
// are callable by any webview regardless of the capabilities file, unless
// explicitly opted in via a build-time mechanism. Rather than depend on
// that (and its permission-identifier naming rules, which reject
// underscores - a real snag we hit), every command below takes the
// injected Webview that actually called it and checks its label directly.
// Only "chrome" (the tab bar/toolbar/library panel) is allowed through;
// content tabs - which can load arbitrary external sites - get rejected
// outright, no matter what a capability file grants.
fn require_chrome(webview: &tauri::Webview) -> Result<(), String> {
    if webview.label() != MAIN_WEBVIEW_LABEL {
        return Err("not allowed from this webview".to_string());
    }
    Ok(())
}

// Mirrors require_chrome, but inverted: this command must only ever be
// called by a content tab reporting its own context-menu target, never by
// chrome. Checks the "content-" label prefix create_tab_webview assigns,
// rather than an exact match.
fn require_content(webview: &tauri::Webview) -> Result<(), String> {
    if !webview.label().starts_with("content-") {
        return Err("not allowed from this webview".to_string());
    }
    Ok(())
}

// tao/Tauri's window-level Focused event and Window::is_focused() both
// track top-level window activation - but Kite's chrome and every tab are
// separate child webviews (see the "unstable" multiwebview note in
// Cargo.toml), and empirically clicking into any of them never fires a
// WindowEvent::Focused at all here, so that signal can't tell us whether
// Kite is the foreground app. Instead we ask Windows directly: whichever
// window is currently in the foreground, does it belong to *our* process?
// That's true no matter which of our own child webviews has the actual
// input focus, and only false once a genuinely different application is
// in front - which is all the global-shortcut guard actually needs.
#[cfg(target_os = "windows")]
fn app_is_foreground() -> bool {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

#[cfg(not(target_os = "windows"))]
fn app_is_foreground() -> bool {
    // Kite is Windows-only for now (see build.rs/Cargo.toml comments) -
    // this fallback just avoids a compile error if that ever changes
    // before an equivalent check is written for that platform.
    true
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn app_data_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(DATA_FILE_NAME))
}

// A panic anywhere in the app currently just vanishes - a bundled
// release-mode Windows build has no visible console for eprintln! (or
// the default panic hook) to reach, so there's no way to tell one
// happened, let alone where. This doesn't change whether the app
// survives a panic (that's Cargo's default unwind behavior, plus
// lock_recover() above for shared state specifically) - it only makes
// panics observable, by also writing them to a log file next to
// kite_data.json. Installed as early as possible in setup() below.
fn install_panic_hook(app: &tauri::AppHandle) {
    let log_path = match app.path().app_data_dir() {
        Ok(dir) => {
            let _ = fs::create_dir_all(&dir);
            dir.join("kite_panic.log")
        }
        Err(_) => return, // nowhere sensible to write - keep the default hook
    };
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let line = format!("[{}] {info}\n", now_ms());
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = file.write_all(line.as_bytes());
        }
        eprintln!("[kite] panic: {info}");
    }));
}

fn load_persisted_data(path: &PathBuf) -> PersistedData {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_persisted_data(app: &tauri::AppHandle) {
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    if let Ok(json) = serde_json::to_string_pretty(&st.data) {
        let _ = fs::write(&st.file_path, json);
    }
}

fn record_history(app: &tauri::AppHandle, url: &str) {
    if url.is_empty() {
        return;
    }
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.history.push(HistoryEntry {
            url: url.to_string(),
            title: String::new(),
            visited_at: now_ms(),
        });
        let len = st.data.history.len();
        if len > HISTORY_LIMIT {
            let excess = len - HISTORY_LIMIT;
            st.data.history.drain(0..excess);
        }
    }
    save_persisted_data(app);
}

fn update_history_title(app: &tauri::AppHandle, url: &str, title: &str) {
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        if let Some(entry) = st.data.history.iter_mut().rev().find(|e| e.url == url) {
            entry.title = title.to_string();
        }
    }
    save_persisted_data(app);
}

// path is None in the rare case WebView2 couldn't report a final path (see
// DownloadEvent::Finished's doc comment: that does NOT necessarily mean
// the download failed - success is the only field to trust for that), so
// this still records an entry either way, just without a usable path.
fn record_download(app: &tauri::AppHandle, url: &str, path: Option<&std::path::Path>, success: bool) {
    let (file_name, path_str) = match path {
        Some(p) => (
            p.file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| url.to_string()),
            p.to_string_lossy().to_string(),
        ),
        None => (url.to_string(), String::new()),
    };
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.downloads.push(DownloadEntry {
            url: url.to_string(),
            file_name,
            path: path_str,
            completed_at: now_ms(),
            success,
        });
        let len = st.data.downloads.len();
        if len > DOWNLOAD_LIMIT {
            let excess = len - DOWNLOAD_LIMIT;
            st.data.downloads.drain(0..excess);
        }
    }
    save_persisted_data(app);
}

#[tauri::command]
fn get_history(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<HistoryEntryView>, String> {
    require_chrome(&webview)?;
    let (mut items, favicons): (Vec<HistoryEntry>, std::collections::HashMap<String, String>) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        (st.data.history.clone(), st.data.favicons.clone())
    };
    items.reverse(); // most recent first
    Ok(items
        .into_iter()
        .map(|e| HistoryEntryView {
            favicon: favicons.get(&e.url).cloned(),
            url: e.url,
            title: e.title,
            visited_at: e.visited_at,
        })
        .collect())
}

#[tauri::command]
fn clear_history(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.history.clear();
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn remove_history_entry(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    visited_at: i64,
    url: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data
            .history
            .retain(|e| !(e.visited_at == visited_at && e.url == url));
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn get_bookmarks(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<BookmarkView>, String> {
    require_chrome(&webview)?;
    let (bookmarks, favicons): (Vec<Bookmark>, std::collections::HashMap<String, String>) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        (st.data.bookmarks.clone(), st.data.favicons.clone())
    };
    Ok(bookmarks
        .into_iter()
        .map(|b| BookmarkView {
            favicon: favicons.get(&b.url).cloned(),
            url: b.url,
            title: b.title,
        })
        .collect())
}

// Browsers installed on this PC that have bookmarks Kite can read.
#[tauri::command]
fn list_bookmark_sources(webview: tauri::Webview) -> Result<Vec<String>, String> {
    require_chrome(&webview)?;
    Ok(ext_import::ScanRoots::from_env()
        .chromium
        .into_iter()
        .filter(|(_, dir)| !bookmark_import::chromium_profile_files(dir).is_empty())
        .map(|(name, _)| name)
        .collect())
}

#[derive(Serialize)]
struct BookmarkImportResult {
    found: usize,
    added: usize,
}

// Adds whatever isn't bookmarked already (matched by address).
fn add_imported_bookmarks(app: &tauri::AppHandle, incoming: Vec<bookmark_import::Imported>) -> BookmarkImportResult {
    let found = incoming.len();
    let added = {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        let mut known: std::collections::HashSet<String> =
            st.data.bookmarks.iter().map(|b| b.url.clone()).collect();
        let before = st.data.bookmarks.len();
        for item in incoming {
            if known.insert(item.url.clone()) {
                st.data.bookmarks.push(Bookmark { url: item.url, title: item.title });
            }
        }
        st.data.bookmarks.len() - before
    };
    if added > 0 {
        save_persisted_data(app);
    }
    BookmarkImportResult { found, added }
}

// Takes a browser's name rather than a path, so the only files this can
// ever read are those browsers' own bookmark files.
#[tauri::command]
async fn import_browser_bookmarks(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    browser: String,
) -> Result<BookmarkImportResult, String> {
    require_chrome(&webview)?;
    let (_, dir) = ext_import::ScanRoots::from_env()
        .chromium
        .into_iter()
        .find(|(name, _)| *name == browser)
        .ok_or("unknown browser")?;
    let mut incoming = Vec::new();
    for file in bookmark_import::chromium_profile_files(&dir) {
        incoming.extend(bookmark_import::parse_chromium(&bookmark_import::read_text(&file)?)?);
    }
    Ok(add_imported_bookmarks(&app, incoming))
}

// async so the blocking dialog call stays off the UI thread. Returns None
// if the person cancels.
#[tauri::command]
async fn import_bookmarks_file(
    webview: tauri::Webview,
    app: tauri::AppHandle,
) -> Result<Option<BookmarkImportResult>, String> {
    require_chrome(&webview)?;
    use tauri_plugin_dialog::DialogExt;

    let Some(picked) = app
        .dialog()
        .file()
        .add_filter("Bookmarks file", &["html", "htm"])
        .blocking_pick_file()
    else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    let incoming = bookmark_import::parse_html(&bookmark_import::read_text(&path)?);
    if incoming.is_empty() {
        return Err("no web bookmarks found in that file".to_string());
    }
    Ok(Some(add_imported_bookmarks(&app, incoming)))
}

#[tauri::command]
fn get_downloads(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<DownloadEntry>, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    let mut items = st.data.downloads.clone();
    items.reverse(); // most recent first
    Ok(items)
}

#[tauri::command]
fn open_download(webview: tauri::Webview, app: tauri::AppHandle, path: String) -> Result<(), String> {
    require_chrome(&webview)?;
    app.opener()
        .open_path(&path, None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn show_download_in_folder(webview: tauri::Webview, app: tauri::AppHandle, path: String) -> Result<(), String> {
    require_chrome(&webview)?;
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn clear_downloads(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.downloads.clear();
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn remove_download_entry(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    completed_at: i64,
    url: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data
            .downloads
            .retain(|e| !(e.completed_at == completed_at && e.url == url));
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn add_bookmark(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    url: String,
    title: String,
) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        if !st.data.bookmarks.iter().any(|b| b.url == url) {
            st.data.bookmarks.push(Bookmark { url, title });
        }
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn remove_bookmark(webview: tauri::Webview, app: tauri::AppHandle, url: String) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.bookmarks.retain(|b| b.url != url);
    }
    save_persisted_data(&app);
    Ok(())
}

#[tauri::command]
fn get_settings(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Settings, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    Ok(st.data.settings.clone())
}

// Separate from get_settings/Settings on purpose - last_blocklist_refresh
// and blocklist_entry_count are display-only status (Settings UI), not
// user-editable preferences, and they live on PersistedData directly
// rather than nested in Settings for the same reason (see their own
// comments on PersistedData).
#[derive(Clone, Serialize)]
struct BlocklistStatus {
    last_refresh: Option<i64>, // unix ms
    entry_count: Option<usize>,
}

#[tauri::command]
fn get_blocklist_status(webview: tauri::Webview, app: tauri::AppHandle) -> Result<BlocklistStatus, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    Ok(BlocklistStatus {
        last_refresh: st.data.last_blocklist_refresh,
        entry_count: st.data.blocklist_entry_count,
    })
}

#[tauri::command]
fn set_search_engine(webview: tauri::Webview, app: tauri::AppHandle, engine: String) -> Result<(), String> {
    require_chrome(&webview)?;
    const VALID_ENGINES: [&str; 3] = ["google", "bing", "duckduckgo"];
    if !VALID_ENGINES.contains(&engine.as_str()) {
        return Err(format!("unknown search engine: {engine}"));
    }
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.search_engine = engine;
    }
    save_persisted_data(&app);
    // A home tab that's already loaded (e.g. the tab parked behind the
    // Settings panel right now) won't pick up the new setting until it
    // next navigates - push it live so it doesn't look stale if the user
    // switches back to it without reloading.
    let home_labels: Vec<String> = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .filter(|t| t.url == HOME_URL)
            .map(|t| t.label.clone())
            .collect()
    };
    for label in home_labels {
        push_search_engine_to_home(&app, &label);
    }
    Ok(())
}

#[tauri::command]
fn set_homepage(webview: tauri::Webview, app: tauri::AppHandle, mode: String, url: String) -> Result<(), String> {
    require_chrome(&webview)?;
    const VALID_MODES: [&str; 4] = ["home", "custom", "blank", "restore"];
    if !VALID_MODES.contains(&mode.as_str()) {
        return Err(format!("unknown homepage mode: {mode}"));
    }
    // Only "custom" needs a URL at all - validate it up front so a bad
    // value never reaches disk, rather than surfacing as a broken new tab
    // later. "home"/"blank" don't carry a URL, so clear out anything left
    // over from a previous "custom" selection.
    let stored_url = if mode == "custom" {
        normalize_homepage_url(&url)?
    } else {
        String::new()
    };
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.homepage_mode = mode;
        st.data.settings.homepage_url = stored_url;
    }
    save_persisted_data(&app);
    Ok(())
}

// Toggles content blocking on/off, checked live by watch_for_requests on
// every intercepted request - so unlike set_search_engine, there's no
// need to push anything to already-open tabs, the very next request in
// any tab picks up the new value straight from SharedAppData.
#[tauri::command]
fn set_content_blocking(webview: tauri::Webview, app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    require_chrome(&webview)?;
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.content_blocking_enabled = enabled;
    }
    save_persisted_data(&app);
    Ok(())
}

// Switches between the horizontal (tab bar above the toolbar) and
// vertical (sidebar below the toolbar) tab layouts. Layout-only: doesn't
// touch tabs, active, or anything else in TabState. The actual chrome/
// content geometry recompute for the new layout is intentionally a
// follow-up step, not part of this command - see the comment on
// content_offset/content_size once that lands.
#[tauri::command]
fn set_tab_bar_position(webview: tauri::Webview, app: tauri::AppHandle, position: String) -> Result<(), String> {
    require_chrome(&webview)?;
    const VALID_POSITIONS: [&str; 2] = ["top", "left"];
    if !VALID_POSITIONS.contains(&position.as_str()) {
        return Err(format!("unknown tab bar position: {position}"));
    }
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.tab_bar_position = position;
    }
    save_persisted_data(&app);
    Ok(())
}

// Shared by set_sidebar_width and preview_sidebar_width: repositions and
// resizes the active tab's content webview to match a (already-clamped)
// sidebar width. A no-op outside "left" mode (nothing to reposition for)
// and while Library/Tab Search/Permission Prompt own the content
// webview's position (see restore_normal_layout for the mirror-image
// case of handing it back) - dragging the sidebar while one of those is
// open shouldn't fight with it.
fn apply_sidebar_width_live(app: &tauri::AppHandle, clamped: f64) -> Result<(), String> {
    let (position, _) = tab_bar_layout(app);
    if position != "left" {
        return Ok(());
    }
    let (win_w, win_h, active, overlay_open) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        let overlay_open = st.library_tab.as_deref() == Some(st.active.as_str())
            || st.tab_search_open
            || st.permission_prompt_open;
        (st.window_size.0, st.window_size.1, st.active.clone(), overlay_open)
    };
    if overlay_open {
        return Ok(());
    }
    if let Some(active_webview) = app.get_webview(&active) {
        active_webview
            .set_position(visible_position(&position, clamped))
            .map_err(|e| e.to_string())?;
        active_webview
            .set_size(content_size(win_w, win_h, &position, clamped))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

// Persists the sidebar's width after a drag-resize in "left" mode.
// Clamped to [SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX] rather than rejected
// outright - the frontend's own drag handler should already keep the
// live value in range, but silently clamping here means a stray
// out-of-range value (e.g. from a future frontend bug) degrades to "use
// the nearest valid width" instead of leaving the setting unsaved.
#[tauri::command]
fn set_sidebar_width(webview: tauri::Webview, app: tauri::AppHandle, width: f64) -> Result<(), String> {
    require_chrome(&webview)?;
    let clamped = width.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.sidebar_width = clamped;
    }
    save_persisted_data(&app);
    apply_sidebar_width_live(&app, clamped)
}

// Live-drag counterpart to set_sidebar_width above: repositions the
// content webview to match a width the frontend is still dragging,
// without writing to disk on every mousemove event. The frontend calls
// this repeatedly (throttled to once per animation frame - see the
// sidebar-resize-handle listener in main.js) while dragging, then calls
// set_sidebar_width exactly once on mouseup to make the final value
// stick and persist.
#[tauri::command]
fn preview_sidebar_width(webview: tauri::Webview, app: tauri::AppHandle, width: f64) -> Result<(), String> {
    require_chrome(&webview)?;
    apply_sidebar_width_live(&app, width.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX))
}

// Toggles content blocking for whichever host the active tab is
// currently on - the shield badge's click handler. Unlike
// set_content_blocking (global on/off), this needs to know which site,
// so it reads the active tab's own URL rather than taking a host
// parameter from the frontend - the backend is the single source of
// truth for "what site is the active tab actually on" (the frontend's
// own address-bar value can lag slightly, e.g. mid-navigation), same
// reasoning active_webview() elsewhere in this file already follows for
// "act on whatever's really active, not whatever the caller thinks is
// active". Reloads the active tab afterward so the toggle has a visible
// effect immediately, rather than only changing behavior for requests
// made from here on - matches how per-site shield toggles behave in
// real browsers. Returns the new allowlisted state so the frontend can
// use it without waiting on the following tabs-changed push, though in
// practice that push (via refresh_site_allowlisted_for_all_tabs) arrives
// almost immediately anyway.
#[tauri::command]
fn toggle_site_allowlist(webview: tauri::Webview, app: tauri::AppHandle) -> Result<bool, String> {
    require_chrome(&webview)?;

    let host = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == st.active)
            .and_then(|t| url::Url::parse(&t.url).ok())
            .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
    };
    let Some(host) = host else {
        return Err("active tab has no site to toggle".to_string());
    };

    let now_allowlisted = {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        if let Some(pos) = st.data.content_blocking_allowlist.iter().position(|h| h == &host) {
            st.data.content_blocking_allowlist.remove(pos);
            false
        } else {
            st.data.content_blocking_allowlist.push(host);
            true
        }
    };
    save_persisted_data(&app);
    refresh_site_allowlisted_for_all_tabs(&app);
    emit_tabs_changed(&app);

    if let Ok(w) = active_webview(&app) {
        let _ = w.eval("location.reload()");
    }

    Ok(now_allowlisted)
}

// --- Per-site permission memory: commands ---
// (Data model + normalize_host + the WebView2 interception itself -
// watch_for_permission_requests - live earlier/later in this file; see
// the "Per-site permission memory" module comment above SitePermissions
// for the overall design.)

// Backs a future Settings "Site permissions" list - flattens the map
// into rows and sorts by host so the UI doesn't have to.
#[tauri::command]
fn get_site_permissions(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Vec<SitePermissionEntry>, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    let mut entries: Vec<SitePermissionEntry> = st
        .data
        .site_permissions
        .iter()
        .map(|(host, p)| SitePermissionEntry {
            host: host.clone(),
            camera: p.camera,
            microphone: p.microphone,
            geolocation: p.geolocation,
            notifications: p.notifications,
        })
        .collect();
    entries.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(entries)
}

// Sets (or, with state=null, clears) one permission kind for one host.
// `kind` is one of "camera"/"microphone"/"geolocation"/"notifications";
// `state` is "allow", "deny", or null to go back to "ask every time"
// (i.e. defer to WebView2's own native prompt again, same as a host
// that's never been decided on).
#[tauri::command]
fn set_site_permission(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    host: String,
    kind: String,
    state: Option<String>,
) -> Result<(), String> {
    require_chrome(&webview)?;

    let parsed_state = match state.as_deref() {
        None => None,
        Some("allow") => Some(SitePermissionState::Allow),
        Some("deny") => Some(SitePermissionState::Deny),
        Some(other) => return Err(format!("unknown permission state: {other}")),
    };

    let host = normalize_host(&host);
    if host.is_empty() {
        return Err("host can't be empty".to_string());
    }

    {
        let app_state = app.state::<SharedAppData>();
        let mut st = app_state.lock_recover();
        let entry = st.data.site_permissions.entry(host.clone()).or_default();
        match kind.as_str() {
            "camera" => entry.camera = parsed_state,
            "microphone" => entry.microphone = parsed_state,
            "geolocation" => entry.geolocation = parsed_state,
            "notifications" => entry.notifications = parsed_state,
            other => return Err(format!("unknown permission kind: {other}")),
        }
        if entry.is_empty() {
            st.data.site_permissions.remove(&host);
        }
    }
    save_persisted_data(&app);
    // Explicitly resets/sets WebView2's own persisted per-origin store to
    // match, in addition to SetSavesInProfile(false) in watch_for_
    // permission_requests preventing new staleness - see
    // sync_webview2_permission_state's own doc comment for why both are
    // needed together (one stops future caching, the other clears
    // whatever's already cached).
    #[cfg(windows)]
    sync_webview2_permission_state(&app, &host, &kind, parsed_state);
    Ok(())
}

// Clears every recorded permission for a host in one go - the "Reset"
// action next to a row in the Settings list, rather than making someone
// clear all four kinds one at a time.
#[tauri::command]
fn remove_site_permissions(webview: tauri::Webview, app: tauri::AppHandle, host: String) -> Result<(), String> {
    require_chrome(&webview)?;
    // Deliberately NOT normalized here, unlike set_site_permission below -
    // this command is always called with an existing row's own host value,
    // straight from get_site_permissions, so it needs to remove that
    // *exact* map key, whatever it happens to be. Normalizing here would
    // silently no-op removal of any entry whose key predates the
    // normalize_host fix (e.g. a leftover full-URL key like
    // "https://example.com/path" normalizes to "example.com", which
    // doesn't match that actual stored key at all) - confirmed the hard
    // way: "Forget this site" did nothing on exactly those pre-existing
    // bad-key rows once normalize_host started actually parsing URLs.
    {
        let app_state = app.state::<SharedAppData>();
        let mut st = app_state.lock_recover();
        st.data.site_permissions.remove(&host);
    }
    save_persisted_data(&app);
    // Unlike the map removal above, WebView2's own reset genuinely does
    // need a real bare host to build a correct origin string - so this
    // normalizes host (whether it started out bare or as a leftover full
    // URL) just for this part.
    #[cfg(windows)]
    {
        let normalized_host = normalize_host(&host);
        for kind in ["camera", "microphone", "geolocation", "notifications"] {
            sync_webview2_permission_state(&app, &normalized_host, kind, None);
        }
    }
    Ok(())
}

// Resolves a pending permission request created by watch_for_permission_
// requests when there was no recorded decision (Stage 1 of the custom
// prompt UI - see PendingPermissionRequest's own doc comment further
// down this file). `decision` is "allow" or "deny"; `remember` mirrors
// the future prompt's "remember this choice" checkbox - when true this
// also records the decision via set_site_permission, same as picking it
// from the Settings list would. For Stage 1 (no UI yet) this is called
// manually from DevTools to confirm the plumbing works end-to-end.
//
// Kept as a thin, always-compilable wrapper around a #[cfg(windows)]
// implementation - same split as sync_webview2_permission_state elsewhere
// in this file - so the command can stay unconditionally listed in
// generate_handler! without needing to cfg-split that macro invocation.
#[tauri::command]
fn resolve_permission_prompt(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    id: u64,
    decision: String,
    remember: bool,
) -> Result<(), String> {
    require_chrome(&webview)?;
    #[cfg(windows)]
    {
        resolve_permission_prompt_windows(webview, app, id, decision, remember)
    }
    #[cfg(not(windows))]
    {
        let _ = (webview, app, id, decision, remember);
        Err("Permission prompts require Windows/WebView2.".to_string())
    }
}

#[cfg(windows)]
fn resolve_permission_prompt_windows(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    id: u64,
    decision: String,
    remember: bool,
) -> Result<(), String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Deferral, ICoreWebView2PermissionRequestedEventArgs,
        COREWEBVIEW2_PERMISSION_STATE_ALLOW, COREWEBVIEW2_PERMISSION_STATE_DENY,
    };
    use windows::core::Interface;

    let parsed_decision = match decision.as_str() {
        "allow" => SitePermissionState::Allow,
        "deny" => SitePermissionState::Deny,
        other => return Err(format!("unknown permission decision: {other}")),
    };

    // Removed (not just read) up front, before any COM work - a given
    // deferral can only be completed once, so a request has to leave the
    // pending map the moment it's claimed, whether or not the COM calls
    // below succeed.
    let pending = {
        let state = app.state::<SharedPendingPermissionRequests>();
        let mut st = state.lock_recover();
        st.map.remove(&id)
    };
    let Some(pending) = pending else {
        return Err(format!("no pending permission request with id {id}"));
    };

    // SetState/Complete have to run on the same thread that owns the
    // WebView2 controller (the thread watch_for_permission_requests'
    // event handler itself ran on when it captured these pointers) -
    // confirmed at runtime that WebView2's interfaces aren't registered
    // for standard COM marshaling (AgileReference::new on them fails
    // with "Failed to find proxy registration", HRESULT 0x80040155), so
    // calling from an arbitrary thread the way an ordinary marshalable
    // COM interface would allow isn't an option - see
    // PendingPermissionRequest's own doc comment for the full story.
    // with_webview is this app's own established mechanism for hopping
    // onto that thread; which specific webview .with_webview() is
    // called on doesn't matter here (the closure below ignores
    // platform_webview entirely and only touches the args/deferral
    // reconstructed from the stored raw pointers).
    //
    // Unlike sync_webview2_permission_state's fire-and-forget use of
    // with_webview further down this file, this can't skip waiting for
    // the result - the whole point is to actually answer the pending
    // permission request before this command returns - so this uses a
    // channel the same way choose_downloads_dir does elsewhere in this
    // file: safe to block on because this command is deliberately NOT
    // declared `async fn`, so Tauri runs it on its blocking-command
    // thread pool rather than the async runtime or the UI thread. (This
    // is a different situation from the with_webview-plus-blocking-wait
    // combination that froze Kite once before - see
    // sync_webview2_permission_state's own doc comment - that blocked on
    // a WebView2 *async completion callback* from inside a with_webview
    // closure already running on the UI thread; here the block is on a
    // plain synchronous COM call, waited on from a background thread
    // that was never at risk of stalling the UI to begin with.)
    let (tx, rx) = std::sync::mpsc::channel();
    let args_ptr = pending.args_ptr;
    let deferral_ptr = pending.deferral_ptr;
    let win_state = match parsed_decision {
        SitePermissionState::Allow => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        SitePermissionState::Deny => COREWEBVIEW2_PERMISSION_STATE_DENY,
    };
    let dispatched = webview.with_webview(move |_platform_webview| {
        // SAFETY: args_ptr/deferral_ptr were produced by
        // Interface::into_raw() on these exact types in
        // watch_for_permission_requests and haven't been touched since -
        // from_raw() taking ownership back here (no extra AddRef) is
        // exactly balanced with that into_raw(), and this closure runs
        // on the same thread those objects were created on.
        let result: windows::core::Result<()> = (|| unsafe {
            let args = ICoreWebView2PermissionRequestedEventArgs::from_raw(args_ptr as *mut _);
            let deferral = ICoreWebView2Deferral::from_raw(deferral_ptr as *mut _);
            args.SetState(win_state)?;
            deferral.Complete()
        })();
        let _ = tx.send(result);
    });
    if dispatched.is_err() {
        return Err("failed to reach the browser's webview thread".to_string());
    }
    rx.recv()
        .map_err(|e| format!("permission resolution never completed: {e}"))?
        .map_err(|e| format!("SetState/Complete failed: {e:?}"))?;

    // "Remember this choice" - reuses set_site_permission wholesale
    // (normalizes the host, persists it, and clears/syncs WebView2's own
    // engine-level store) rather than duplicating any of that here.
    if remember {
        set_site_permission(webview, app, pending.host, pending.kind, Some(decision))?;
    }

    Ok(())
}

// Hand-picked additions merged into every refresh, on top of whatever
// comes back from StevenBlack/hosts - see blocklist.txt's own header for
// why these specific ones are called out (common trackers not reliably
// present in that upstream list). This is now the source of truth for
// them (refreshes overwrite blocklist_update.txt entirely, so anything
// only ever hand-added to the compiled-in blocklist.txt wouldn't survive
// a refresh otherwise).
const HAND_PICKED_BLOCKLIST_HOSTS: &[&str] = &[
    "connect.facebook.net",
    "adservice.google.com",
    "criteo.com",
    "taboola.com",
    "outbrain.com",
];

const BLOCKLIST_SOURCE_URL: &str = "https://raw.githubusercontent.com/StevenBlack/hosts/master/hosts";

// Parses the StevenBlack/hosts file format: "0.0.0.0 <domain>" lines,
// one host per line, mixed in with comments and a handful of
// housekeeping entries (0.0.0.0 itself, localhost, broadcasthost, etc.)
// at the top that map real machine names rather than ad/tracking
// domains. Anything not matching that exact "0.0.0.0 <host>" shape is
// skipped rather than erroring - a hosts file has enough incidental
// format noise (comments, blank lines) that failing hard on the first
// unexpected line would be too fragile for something fetched over the
// network on every refresh.
fn parse_stevenblack_hosts(text: &str) -> std::collections::HashSet<String> {
    const SKIP_HOSTS: &[&str] = &[
        "0.0.0.0",
        "localhost",
        "localhost.localdomain",
        "local",
        "broadcasthost",
        "ip6-localhost",
        "ip6-loopback",
    ];
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or("").trim();
            let mut parts = line.split_whitespace();
            let ip = parts.next()?;
            let host = parts.next()?;
            if ip != "0.0.0.0" || SKIP_HOSTS.contains(&host) {
                return None;
            }
            Some(host.to_lowercase())
        })
        .collect()
}

// Overwrites blocklist_update.txt with the given host set - called only
// after a fetch has already passed BLOCKLIST_MIN_SANE_ENTRIES, so this
// never has a chance to persist a bad/truncated refresh over a
// previously-good one.
fn write_blocklist_to_disk(app: &tauri::AppHandle, hosts: &std::collections::HashSet<String>) -> Result<(), String> {
    let path = blocklist_update_path(app)?;
    let mut sorted: Vec<&String> = hosts.iter().collect();
    sorted.sort();
    let mut out = String::with_capacity(hosts.len() * 16 + 256);
    out.push_str("# Kite content-blocking blocklist - runtime refresh, do not hand-edit\n");
    out.push_str(&format!("# Source: {BLOCKLIST_SOURCE_URL}\n"));
    out.push_str(&format!("# Refreshed at (unix ms): {}\n", now_ms()));
    out.push_str(&format!("# {} entries (includes hand-picked additions)\n#\n", sorted.len()));
    for host in sorted {
        out.push_str(host);
        out.push('\n');
    }
    fs::write(&path, out).map_err(|e| e.to_string())
}

// Payload for the "blocklist-refreshed" event - refresh_blocklist runs
// on a background thread and returns immediately (see its own comment
// for why), so the frontend finds out how it went via this event rather
// than the command's own return value. Also used for the silent
// startup auto-refresh (see maybe_auto_refresh_blocklist_on_startup) -
// if Settings happens to be open when that lands, it updates live the
// same way a manual check would.
#[derive(Clone, Serialize)]
struct BlocklistRefreshResult {
    success: bool,
    entry_count: usize,
    refreshed_at: i64, // unix ms
    error: Option<String>,
}

// The actual fetch/parse/validate/swap/persist work, shared by both
// refresh_blocklist (manual, from the Settings button) and
// maybe_auto_refresh_blocklist_on_startup (automatic, if the list is
// stale) - identical outcome either way, just triggered differently.
// Blocking - always call this from a background thread, never directly
// from a command or from setup() itself.
fn perform_blocklist_refresh(app: &tauri::AppHandle) {
    let outcome = (|| -> Result<usize, String> {
        let resp = reqwest::blocking::get(BLOCKLIST_SOURCE_URL).map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let text = resp.text().map_err(|e| e.to_string())?;
        let mut hosts = parse_stevenblack_hosts(&text);
        if hosts.len() < BLOCKLIST_MIN_SANE_ENTRIES {
            return Err(format!(
                "parsed only {} entries (expected at least {BLOCKLIST_MIN_SANE_ENTRIES}) - looks like a bad or truncated fetch, keeping the current list",
                hosts.len()
            ));
        }
        for host in HAND_PICKED_BLOCKLIST_HOSTS {
            hosts.insert(host.to_string());
        }
        let count = hosts.len();
        write_blocklist_to_disk(app, &hosts)?;
        *blocklist().write_recover() = hosts;
        Ok(count)
    })();

    let payload = match outcome {
        Ok(count) => {
            let refreshed_at = now_ms();
            {
                let state = app.state::<SharedAppData>();
                let mut st = state.lock_recover();
                st.data.last_blocklist_refresh = Some(refreshed_at);
                st.data.blocklist_entry_count = Some(count);
            }
            save_persisted_data(app);
            BlocklistRefreshResult { success: true, entry_count: count, refreshed_at, error: None }
        }
        Err(e) => {
            eprintln!("[kite] blocklist refresh failed: {e}");
            BlocklistRefreshResult { success: false, entry_count: 0, refreshed_at: now_ms(), error: Some(e) }
        }
    };
    let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "blocklist-refreshed", payload);
}

// Fetches a fresh copy of the blocklist from upstream and, if it all
// checks out, swaps it into the live BLOCKLIST and writes it to disk so
// it survives restarts (see perform_blocklist_refresh for the actual
// work). Runs entirely on a background thread (same reasoning as
// report_favicon's fetch: this dispatches on the invoke_handler thread,
// and a blocking network call there would stall every other command
// until it finished), so this returns immediately and reports the real
// outcome via a "blocklist-refreshed" event instead of its own Result.
#[tauri::command]
fn refresh_blocklist(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    std::thread::spawn(move || perform_blocklist_refresh(&app));
    Ok(())
}

// How old last_blocklist_refresh has to be before startup triggers an
// automatic background refresh - arbitrary starting point, trivial to
// change (or make user-configurable in Settings) later.
const BLOCKLIST_AUTO_REFRESH_INTERVAL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

// Called once from setup(), after the window and initial tabs already
// exist - never delays first paint, since it only ever spawns a
// background thread and returns immediately either way. Silent by
// design: this is a background maintenance check, not a user action, so
// unlike refresh_blocklist there's no button to show "Checking..." on -
// if Settings happens to be open when it lands, the existing
// "blocklist-refreshed" listener picks it up anyway.
fn maybe_auto_refresh_blocklist_on_startup(app: &tauri::AppHandle) {
    let is_stale = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        match st.data.last_blocklist_refresh {
            None => true,
            Some(last) => now_ms().saturating_sub(last) >= BLOCKLIST_AUTO_REFRESH_INTERVAL_MS,
        }
    };
    if !is_stale {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || perform_blocklist_refresh(&app));
}

// Opens a native folder picker (tauri-plugin-dialog) for the user to pick
// where downloads should be saved, then validates and persists the choice.
// Returns the chosen path, or None if the user cancelled the dialog.
//
// NOTE: FileDialogBuilder's pick_folder() is callback-based rather than
// returning a Future, so this blocks on a channel to turn it back into a
// plain return value - fine since (unlike new_tab/switch_tab elsewhere in
// this file) this command is NOT declared `async fn`, so Tauri dispatches
// it on its blocking-command thread pool rather than the async runtime.
// The exact callback signature (Option<FilePath> vs Option<PathBuf>) is
// the one thing here I couldn't fully pin down without the crate docs open
// - if this doesn't compile, check tauri-plugin-dialog's FileResponse/
// FilePath type for this version and adjust the .into_path() call below.
#[tauri::command]
fn choose_downloads_dir(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Option<String>, String> {
    require_chrome(&webview)?;
    use tauri_plugin_dialog::DialogExt;

    let starting_dir = configured_downloads_dir(&app);
    let (tx, rx) = std::sync::mpsc::channel();

    let mut builder = app.dialog().file();
    if let Some(dir) = &starting_dir {
        builder = builder.set_directory(dir);
    }
    builder.pick_folder(move |picked| {
        let _ = tx.send(picked);
    });

    let picked = rx.recv().map_err(|e| e.to_string())?;
    let Some(file_path) = picked else {
        return Ok(None); // user cancelled
    };
    let path = file_path.into_path().map_err(|e| e.to_string())?;
    if !path.is_dir() {
        return Err("selected item isn't a folder".to_string());
    }
    let path_str = path.to_string_lossy().to_string();

    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.downloads_dir = Some(path_str.clone());
    }
    save_persisted_data(&app);
    Ok(Some(path_str))
}

// --- Own-cloud sync ---
//
// Deliberately not a bespoke network client (no WebDAV/Dropbox/Drive API
// calls, no OAuth) - the person points Kite at a folder that their own
// cloud provider's desktop app already keeps in sync (a Dropbox, Google
// Drive, OneDrive, or Nextcloud folder), and Kite just reads/writes one
// file in it. The actual network transfer stays the cloud client's job,
// not ours - keeps this feature at "one JSON file on disk" instead of an
// HTTP client, OAuth flow, and per-provider API integration, in line with
// Kite's no-server-cost/no-heavy-dependency positioning.
//
// Reuses the vault's own crypto (Argon2id-derived key + AES-GCM, see the
// Password vault module above) rather than a second key/derivation of
// its own - sync is only available while the vault is unlocked. Simpler
// than standing up a separate key-management story just for bookmarks/
// history, which are lower-stakes than saved passwords but still not
// something to drop onto a cloud folder in plaintext.
//
// Stage 1: choose a folder, and push (encrypt current bookmarks/history/
// settings and write them into that folder). Stage 2 (this commit): pull
// + merge, exposed as a single sync_now command - see its own comment
// for why pull/merge/push are one action rather than separate buttons.

const SYNC_FILE_NAME: &str = "kite_sync.json";

// What actually gets encrypted - a full snapshot, not a diff. Simpler,
// and small enough (bookmarks/history for one person, not a team) that
// there's no real cost to re-sending the whole thing on every push.
#[derive(Serialize, Deserialize)]
struct SyncPayloadPlaintext {
    bookmarks: Vec<Bookmark>,
    history: Vec<HistoryEntry>,
    settings: Settings,
    // Added alongside per-site permission memory - see merge_site_
    // permissions for why this merges per-field rather than newer-wins
    // like Settings does.
    #[serde(default)]
    site_permissions: std::collections::HashMap<String, SitePermissions>,
}

// The shape written into kite_sync.json inside the chosen folder.
// saved_at is deliberately left unencrypted alongside the ciphertext -
// Stage 2's pull needs to compare "when was this pushed" against the
// local last-pushed time without requiring the vault to be unlocked just
// to decide whether there's anything worth pulling.
#[derive(Serialize, Deserialize)]
struct SyncFile {
    nonce: String,
    ciphertext: String,
    saved_at: i64, // unix ms
}

#[derive(Clone, Serialize)]
struct SyncStatusPayload {
    folder: Option<String>,
    last_pushed_at: Option<i64>,
    // Whether kite_sync.json currently exists in `folder`, and its
    // saved_at if so - read straight off the (still-encrypted) SyncFile,
    // not decrypted, so this works even while the vault is locked.
    // Both false/None if no folder is configured yet, or the folder
    // hasn't been pushed to by any machine yet.
    remote_exists: bool,
    remote_saved_at: Option<i64>,
}

fn sync_file_path(folder: &str) -> PathBuf {
    PathBuf::from(folder).join(SYNC_FILE_NAME)
}

#[tauri::command]
fn sync_choose_folder(webview: tauri::Webview, app: tauri::AppHandle) -> Result<Option<String>, String> {
    require_chrome(&webview)?;
    use tauri_plugin_dialog::DialogExt;

    let starting_dir = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        st.data.settings.sync_folder.clone()
    };
    let (tx, rx) = std::sync::mpsc::channel();

    let mut builder = app.dialog().file();
    if let Some(dir) = &starting_dir {
        builder = builder.set_directory(dir);
    }
    builder.pick_folder(move |picked| {
        let _ = tx.send(picked);
    });

    let picked = rx.recv().map_err(|e| e.to_string())?;
    let Some(file_path) = picked else {
        return Ok(None); // user cancelled
    };
    let path = file_path.into_path().map_err(|e| e.to_string())?;
    if !path.is_dir() {
        return Err("selected item isn't a folder".to_string());
    }
    let path_str = path.to_string_lossy().to_string();

    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.sync_folder = Some(path_str.clone());
    }
    save_persisted_data(&app);
    Ok(Some(path_str))
}

#[tauri::command]
fn sync_status(webview: tauri::Webview, app: tauri::AppHandle) -> Result<SyncStatusPayload, String> {
    require_chrome(&webview)?;
    let (folder, last_pushed_at) = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        (st.data.settings.sync_folder.clone(), st.data.settings.sync_last_pushed_at)
    };

    let Some(folder) = folder else {
        return Ok(SyncStatusPayload {
            folder: None,
            last_pushed_at: None,
            remote_exists: false,
            remote_saved_at: None,
        });
    };

    let remote = fs::read_to_string(sync_file_path(&folder))
        .ok()
        .and_then(|s| serde_json::from_str::<SyncFile>(&s).ok());

    Ok(SyncStatusPayload {
        folder: Some(folder),
        last_pushed_at,
        remote_exists: remote.is_some(),
        remote_saved_at: remote.map(|f| f.saved_at),
    })
}

// Merges remote bookmarks into local ones - a straight union by URL.
// Deliberately additive only: a bookmark missing from the remote copy
// (e.g. this is the first pull ever from a folder another machine has
// been using for a while) is never removed locally just because sync
// doesn't know about it yet - removing a bookmark is something a person
// does on purpose, not a side effect of merging.
fn merge_bookmarks(local: Vec<Bookmark>, remote: Vec<Bookmark>) -> Vec<Bookmark> {
    let mut merged = local;
    for bookmark in remote {
        if !merged.iter().any(|b| b.url == bookmark.url) {
            merged.push(bookmark);
        }
    }
    merged
}

// Same union reasoning as merge_bookmarks, but deduped on the (url,
// visited_at) pair rather than url alone - the same page visited at two
// different times is two legitimate history entries, not a duplicate.
// Re-sorted by visited_at afterward (merged local+remote order isn't
// chronological) and trimmed to HISTORY_LIMIT the same way record_history
// already does, so a merge can never grow history past its normal cap.
fn merge_history(local: Vec<HistoryEntry>, remote: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let mut merged = local;
    for entry in remote {
        if !merged
            .iter()
            .any(|e| e.url == entry.url && e.visited_at == entry.visited_at)
        {
            merged.push(entry);
        }
    }
    merged.sort_by_key(|e| e.visited_at);
    let len = merged.len();
    if len > HISTORY_LIMIT {
        merged.drain(0..(len - HISTORY_LIMIT));
    }
    merged
}

// Per-host, per-kind fill-the-gaps merge - unlike Settings' whole-blob
// newer-wins, each of the four permission fields is treated as its own
// independent fact. An explicit local decision always wins (a remote
// copy never overwrites a choice already made on this machine); a
// remote decision only fills in a field this machine has no opinion on
// yet (None). This mirrors merge_bookmarks/merge_history's "union,
// nothing gets silently overwritten" spirit better than newer-wins would
// here - there's no single "settings changed at time T" moment for a
// pile of independent per-site facts to compare against.
fn merge_site_permissions(
    mut local: std::collections::HashMap<String, SitePermissions>,
    remote: std::collections::HashMap<String, SitePermissions>,
) -> std::collections::HashMap<String, SitePermissions> {
    for (host, remote_perms) in remote {
        let entry = local.entry(host).or_default();
        if entry.camera.is_none() {
            entry.camera = remote_perms.camera;
        }
        if entry.microphone.is_none() {
            entry.microphone = remote_perms.microphone;
        }
        if entry.geolocation.is_none() {
            entry.geolocation = remote_perms.geolocation;
        }
        if entry.notifications.is_none() {
            entry.notifications = remote_perms.notifications;
        }
    }
    local
}

// Backs the Settings panel's single "Sync now" button - pulls whatever's
// currently in the cloud folder (if anything), merges it into local data
// (see merge_bookmarks/merge_history above for bookmarks/history; settings
// use newer-wins, below), then pushes the merged result back up. One
// button rather than separate Pull/Push: "sync" is the mental model people
// actually have here, and two similarly-named buttons would just invite
// clicking the wrong one and pushing a stale local copy over someone
// else's newer changes.
#[tauri::command]
fn sync_now(webview: tauri::Webview, app: tauri::AppHandle) -> Result<i64, String> {
    require_chrome(&webview)?;

    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst
        .key
        .ok_or_else(|| "Vault is locked. Unlock it in Passwords to sync.".to_string())?;

    let folder = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        st.data
            .settings
            .sync_folder
            .clone()
            .ok_or_else(|| "No sync folder chosen yet.".to_string())?
    };

    let folder_path = PathBuf::from(&folder);
    if !folder_path.is_dir() {
        return Err("Sync folder no longer exists - choose it again.".to_string());
    }

    // Pull: only if a remote file exists, decrypts under this vault's
    // key, and parses as a payload we recognize. A missing, corrupt, or
    // foreign file there shouldn't block syncing - it just means there's
    // nothing usable to merge in yet, same as no file at all (e.g. the
    // very first push from a brand new folder).
    let remote_file: Option<SyncFile> = fs::read_to_string(sync_file_path(&folder))
        .ok()
        .and_then(|s| serde_json::from_str::<SyncFile>(&s).ok());
    let remote_payload: Option<(i64, SyncPayloadPlaintext)> = remote_file.and_then(|file| {
        vault_decrypt(&key, &file.nonce, &file.ciphertext)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SyncPayloadPlaintext>(&bytes).ok())
            .map(|payload| (file.saved_at, payload))
    });

    let merged_payload = {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();

        if let Some((remote_saved_at, remote)) = remote_payload {
            let local_bookmarks = std::mem::take(&mut st.data.bookmarks);
            let local_history = std::mem::take(&mut st.data.history);
            let local_site_permissions = std::mem::take(&mut st.data.site_permissions);
            st.data.bookmarks = merge_bookmarks(local_bookmarks, remote.bookmarks);
            st.data.history = merge_history(local_history, remote.history);
            st.data.site_permissions = merge_site_permissions(local_site_permissions, remote.site_permissions);

            // Newer-wins on settings as a whole: sync_last_pushed_at is
            // this machine's own record of "what I last knew to be in
            // sync" - if the remote snapshot postdates that, someone
            // else's more recent settings change should win; otherwise
            // keep local settings, which may hold unsynced changes of
            // their own. sync_folder/sync_last_pushed_at are excluded
            // either way - those describe this machine's own sync
            // configuration and history, never shared state, so they
            // must never be overwritten by a remote copy.
            let remote_is_newer = match st.data.settings.sync_last_pushed_at {
                None => true,
                Some(local_pushed_at) => remote_saved_at > local_pushed_at,
            };
            if remote_is_newer {
                let sync_folder = st.data.settings.sync_folder.clone();
                let sync_last_pushed_at = st.data.settings.sync_last_pushed_at;
                st.data.settings = remote.settings;
                st.data.settings.sync_folder = sync_folder;
                st.data.settings.sync_last_pushed_at = sync_last_pushed_at;
            }
        }

        SyncPayloadPlaintext {
            bookmarks: st.data.bookmarks.clone(),
            history: st.data.history.clone(),
            settings: st.data.settings.clone(),
            site_permissions: st.data.site_permissions.clone(),
        }
    };
    save_persisted_data(&app);

    let plaintext_bytes = serde_json::to_vec(&merged_payload).map_err(|e| e.to_string())?;
    let (nonce, ciphertext) = vault_encrypt(&key, &plaintext_bytes)?;
    let saved_at = now_ms();
    let file = SyncFile { nonce, ciphertext, saved_at };
    let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    fs::write(sync_file_path(&folder), json).map_err(|e| e.to_string())?;

    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.settings.sync_last_pushed_at = Some(saved_at);
    }
    save_persisted_data(&app);

    Ok(saved_at)
}

// --- Tabs (unchanged behaviour, plus history hooks below) ---

// Vertical tabs ("left" mode) moves the tab strip out of its own top row
// and into a resizable sidebar below the toolbar+bookmarks-bar band - see
// Settings::tab_bar_position/sidebar_width. TOOLBAR_AREA_HEIGHT is that
// band's height with the tab-bar row subtracted back out, so it inherits
// whatever slack CHROME_HEIGHT already carries (40+54+36=130 on paper,
// but CHROME_HEIGHT is 124 - a pre-existing fudge factor from before this
// feature, deliberately not "corrected" here) rather than introducing a
// second, independently-tuned constant that could drift from the first.
const TAB_BAR_ROW_HEIGHT: f64 = 40.0; // .tab-bar's own height in styles.css
const TOOLBAR_AREA_HEIGHT: f64 = CHROME_HEIGHT - TAB_BAR_ROW_HEIGHT;

// Reads the two vertical-tabs settings together, since every call site
// that needs one needs the other. Takes an AppHandle specifically (not a
// generic Manager) because every call site already has one in scope, or
// (in setup()) can cheaply get one via app.handle() - see its own use
// there.
fn tab_bar_layout(app: &tauri::AppHandle) -> (String, f64) {
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    (st.data.settings.tab_bar_position.clone(), st.data.settings.sidebar_width)
}

// The chrome webview's size in the ordinary (no overlay open) state.
// "left" mode keeps chrome full-window-sized even here - same trick the
// Library/Tab Search/Permission Prompt overlays already use to draw over
// the whole window, just permanent instead of temporary in this mode -
// so the sidebar (plain HTML living inside chrome's own document) has
// somewhere to actually render. The content webview (a separate child,
// positioned below via visible_position/content_size) sits on top of the
// part of that rectangle it doesn't need, exactly like an overlay's
// parked tab sits *underneath* chrome once parked off-screen.
fn chrome_normal_size(win_w: f64, win_h: f64, position: &str) -> LogicalSize<f64> {
    if position == "left" {
        LogicalSize::new(win_w, win_h)
    } else {
        LogicalSize::new(win_w, CHROME_HEIGHT)
    }
}

fn visible_position(position: &str, sidebar_width: f64) -> LogicalPosition<f64> {
    if position == "left" {
        LogicalPosition::new(sidebar_width, TOOLBAR_AREA_HEIGHT)
    } else {
        LogicalPosition::new(0.0, CHROME_HEIGHT)
    }
}

fn hidden_position() -> LogicalPosition<f64> {
    LogicalPosition::new(OFFSCREEN_X, CHROME_HEIGHT)
}

fn content_size(win_w: f64, win_h: f64, position: &str, sidebar_width: f64) -> LogicalSize<f64> {
    if position == "left" {
        LogicalSize::new((win_w - sidebar_width).max(0.0), (win_h - TOOLBAR_AREA_HEIGHT).max(0.0))
    } else {
        LogicalSize::new(win_w, (win_h - CHROME_HEIGHT).max(0.0))
    }
}

// Shared by hide_library/hide_tab_search/hide_permission_prompt: shrink
// chrome back down from its full-window overlay size and un-park the
// active tab's content webview, both mode-aware. Pulled out once here
// rather than left duplicated three times, since all three do exactly
// this and only this once their own "is some other overlay still open"
// guard clears.
fn restore_normal_layout(app: &tauri::AppHandle, win_w: f64, win_h: f64, active: &str) -> Result<(), String> {
    let (position, sidebar_width) = tab_bar_layout(app);
    if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
        chrome
            .set_size(chrome_normal_size(win_w, win_h, &position))
            .map_err(|e| e.to_string())?;
    }
    if let Some(active_webview) = app.get_webview(active) {
        active_webview
            .set_position(visible_position(&position, sidebar_width))
            .map_err(|e| e.to_string())?;
        active_webview
            .set_size(content_size(win_w, win_h, &position, sidebar_width))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

const SUGGESTION_LIMIT: usize = 6;

#[derive(Serialize)]
struct SuggestionView {
    url: String,
    title: String,
    bookmarked: bool,
    favicon: Option<String>,
}

#[tauri::command]
fn suggest_addresses(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    query: String,
) -> Result<Vec<SuggestionView>, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    let found = suggest::rank(
        st.data.history.iter().map(|h| (h.url.as_str(), h.title.as_str(), h.visited_at)),
        st.data.bookmarks.iter().map(|b| (b.url.as_str(), b.title.as_str())),
        &query,
        SUGGESTION_LIMIT,
    );
    Ok(found
        .into_iter()
        .map(|s| SuggestionView {
            favicon: st.data.favicons.get(&s.url).cloned(),
            url: s.url,
            title: s.title,
            bookmarked: s.bookmarked,
        })
        .collect())
}

// Page webviews are drawn on top of chrome, so the suggestion list can't
// float over the page: the page is moved down to make room while the list is
// open. `bottom` is the list's lower edge in chrome's own CSS pixels, or
// None to put everything back.
#[tauri::command]
fn set_suggestions_bottom(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    bottom: Option<f64>,
) -> Result<(), String> {
    require_chrome(&webview)?;
    let (active, win_w, win_h, covered) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        (
            st.active.clone(),
            st.window_size.0,
            st.window_size.1,
            // Chrome already fills the window and the page is parked.
            st.library_tab.as_deref() == Some(st.active.as_str())
                || st.tab_search_open
                || st.permission_prompt_open,
        )
    };
    if covered {
        return Ok(());
    }

    restore_normal_layout(&app, win_w, win_h, &active)?;
    let Some(bottom) = bottom else {
        return Ok(());
    };

    let (position, sidebar_width) = tab_bar_layout(&app);
    let top = visible_position(&position, sidebar_width);
    let size = content_size(win_w, win_h, &position, sidebar_width);
    let push = (bottom - top.y).clamp(0.0, size.height);
    if position != "left" {
        if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
            chrome
                .set_size(LogicalSize::new(win_w, CHROME_HEIGHT + push))
                .map_err(|e| e.to_string())?;
        }
    }
    if let Some(content_webview) = app.get_webview(&active) {
        content_webview
            .set_position(LogicalPosition::new(top.x, top.y + push))
            .map_err(|e| e.to_string())?;
        content_webview
            .set_size(LogicalSize::new(size.width, size.height - push))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn search_url_for(engine: &str, query: &str) -> String {
    let q = urlencode(query);
    match engine {
        "bing" => format!("https://www.bing.com/search?q={q}"),
        "duckduckgo" => format!("https://duckduckgo.com/?q={q}"),
        // "google" and any unrecognized value both fall back to Google -
        // set_search_engine already rejects unknown values before they're
        // ever persisted, so this arm is just a safe default, not a real
        // "unknown engine" case.
        _ => format!("https://www.google.com/search?q={q}"),
    }
}

fn normalize_url(input: &str, search_engine: &str) -> String {
    let trimmed = input.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.contains('.') && !trimmed.contains(' ') {
        format!("https://{trimmed}")
    } else {
        search_url_for(search_engine, trimmed)
    }
}

fn current_search_engine(app: &tauri::AppHandle) -> String {
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    st.data.settings.search_engine.clone()
}

// What a brand-new tab (New Tab, or navigating the current tab Home)
// should load, per the Startup section of kite://settings. This is NOT
// used to decide what reopens at app *launch* when "restore" is picked -
// see initial_session_tabs below for that - a tab opened mid-session has
// no "last session" to reopen, so "restore" falls back to Home here, the
// same as plain "home" mode.
fn startup_target(app: &tauri::AppHandle) -> String {
    let state = app.state::<SharedAppData>();
    let st = state.lock_recover();
    match st.data.settings.homepage_mode.as_str() {
        "custom" if !st.data.settings.homepage_url.is_empty() => {
            st.data.settings.homepage_url.clone()
        }
        "blank" => BLANK_URL.to_string(),
        // "home", "restore" (see comment above), plus "custom" with no URL
        // saved yet (shouldn't normally happen - set_homepage validates -
        // but falls back safely).
        _ => HOME_URL.to_string(),
    }
}

// What to (re)open at app launch: normally just startup_target's single
// URL as a one-tab list, but "Continue where you left off" instead
// reopens every tab from the last saved session (see save_session_snapshot),
// falling back to a single Home tab if there's no saved session yet (first
// run, or the user just switched into this mode and hasn't restarted
// since). Returns the URLs to open, in order, plus which index among them
// should end up active. Only ever called once, from setup().
fn initial_session_tabs(app: &tauri::AppHandle) -> (Vec<String>, usize) {
    {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        if st.data.settings.homepage_mode == "restore" && !st.data.session.tabs.is_empty() {
            let urls: Vec<String> = st.data.session.tabs.iter().map(|t| t.url.clone()).collect();
            let active_index = st.data.session.active_index.min(urls.len() - 1);
            return (urls, active_index);
        }
    }
    (vec![startup_target(app)], 0)
}

// Snapshots the current tab list (URLs + which one is active) into
// PersistedData so "Continue where you left off" can rebuild it after a
// restart. Piggybacks on emit_tabs_changed, which already fires on every
// navigation, title change, and tab open/close/switch (see
// create_tab_webview's on_navigation/on_document_title_changed and every
// *_tab command below) - so this stays current without needing its own
// set of call sites. Writes to disk on every call rather than debouncing,
// same tradeoff record_history/update_history_title already make
// elsewhere in this file: simpler, and a session snapshot changes far
// less often than, say, every keystroke.
fn save_session_snapshot(app: &tauri::AppHandle) {
    let (tabs, active_index) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        // Private tabs are deliberately never part of what gets restored
        // on next launch - same reasoning as everywhere else is_private
        // gates persistence. active_index is computed against this
        // filtered sequence (not st.tabs' original positions), since a
        // private tab earlier in the strip would otherwise throw off
        // every later index; if the active tab itself is private,
        // position() finds nothing and this falls back to index 0.
        let tabs: Vec<SessionTab> = st
            .tabs
            .iter()
            .filter(|t| !t.is_private)
            .map(|t| SessionTab { url: t.url.clone() })
            .collect();
        let active_index = st
            .tabs
            .iter()
            .filter(|t| !t.is_private)
            .position(|t| t.label == st.active)
            .unwrap_or(0);
        (tabs, active_index)
    };
    {
        let state = app.state::<SharedAppData>();
        let mut st = state.lock_recover();
        st.data.session.tabs = tabs;
        st.data.session.active_index = active_index;
    }
    save_persisted_data(app);
}


// Custom homepage URLs are typed by hand in Settings, so unlike
// normalize_url() (used for the address bar / home search box, where an
// ambiguous input is assumed to be a search query) an ambiguous input here
// is just rejected - a homepage is expected to be an actual URL, not a
// search term.
fn normalize_homepage_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("enter a URL for the custom homepage".to_string());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    if trimmed.contains('.') && !trimmed.contains(' ') {
        return Ok(format!("https://{trimmed}"));
    }
    Err(format!("'{trimmed}' doesn't look like a valid URL"))
}

fn urlencode(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ' ' => "+".to_string(),
            c if c.is_alphanumeric() => c.to_string(),
            c => format!("%{:02X}", c as u32),
        })
        .collect()
}

// Resolves the folder downloads should land in: the user's chosen folder
// from kite://settings if one is set and still exists, otherwise the OS
// Downloads folder. Falls back the same way resolve_download_path always
// has if even that can't be resolved (unusual, but e.g. some Linux setups
// have no XDG Downloads dir configured).
fn configured_downloads_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    let custom = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        st.data.settings.downloads_dir.clone()
    };
    if let Some(dir) = custom {
        let path = PathBuf::from(&dir);
        if path.is_dir() {
            return Some(path);
        }
        eprintln!(
            "[kite] configured downloads folder no longer exists, falling back to the OS default: {dir}"
        );
    }
    app.path().download_dir().ok()
}

// Redirects a download into the configured Downloads folder, keeping the
// name WebView2/WKWebView/WebKitGTK suggested (carried in `suggested`'s file
// name) but avoiding silently overwriting an existing file by appending
// " (1)", " (2)", etc. Returns None if no Downloads folder can be
// resolved, in which case the caller falls back to whatever default
// destination the platform already picked.
fn resolve_download_path(app: &tauri::AppHandle, suggested: &std::path::Path) -> Option<PathBuf> {
    let downloads_dir = configured_downloads_dir(app)?;
    let file_name = suggested.file_name()?.to_string_lossy().to_string();
    let (stem, ext) = match file_name.rfind('.') {
        Some(i) if i > 0 => (file_name[..i].to_string(), file_name[i..].to_string()),
        _ => (file_name.clone(), String::new()),
    };

    let mut candidate = downloads_dir.join(&file_name);
    let mut n = 1;
    while candidate.exists() {
        candidate = downloads_dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    Some(candidate)
}

fn emit_tabs_changed(app: &tauri::AppHandle) {
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    let payload = json!({ "tabs": st.tabs.clone(), "active": st.active.clone() });
    drop(st);
    let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "tabs-changed", payload);
    save_session_snapshot(app);
}

fn emit_active_url(app: &tauri::AppHandle) {
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    let url = if st.library_tab.as_deref() == Some(st.active.as_str()) {
        // The Library Panel is currently showing for this tab (either
        // just opened, or we've switched back to a tab it was parked on
        // - see activate_tab) - the address bar should reflect that
        // (kite://<view>), not the tab's own real URL, which is hidden
        // underneath and not what's actually on screen right now.
        Some(format!("kite://{}", st.library_view))
    } else {
        st.tabs.iter().find(|t| t.label == st.active).map(|t| t.url.clone())
    };
    if let Some(url) = url {
        drop(st);
        let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "url-changed", url);
    }
}

// Lets the toolbar's zoom-level indicator stay in sync with whichever tab
// is active - each content webview remembers its own zoom natively, but
// chrome (a separate webview) has no way to read that back, so we mirror
// it ourselves in TabInfo.zoom and push it over on every switch.
fn emit_zoom_changed(app: &tauri::AppHandle) {
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    if let Some(tab) = st.tabs.iter().find(|t| t.label == st.active) {
        let zoom = tab.zoom;
        drop(st);
        let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "zoom-changed", zoom);
    }
}

fn is_home_asset_url(url: &str) -> bool {
    // The bundled home.html resolves to a platform-specific internal
    // scheme (tauri://localhost/home.html on macOS/Linux,
    // https://tauri.localhost/home.html on Windows) - match on the
    // filename rather than hardcoding either host.
    url.ends_with("home.html") || url.ends_with("home.html/")
}

fn is_crashed_asset_url(url: &str) -> bool {
    url.ends_with("crashed.html") || url.ends_with("crashed.html/")
}

// The home page loads inside a content-tab webview, which (see
// capabilities/chrome.json) has no Tauri IPC access at all - any tab can
// browse to an arbitrary site, so tabs get zero command access by design.
// That means home.js can't invoke("get_settings") itself for the search
// engine its own search box needs. Instead we push the value in directly
// via webview.eval() whenever the home page loads. Called from both
// on_navigation and on_document_title_changed since eval timing relative
// to the page's own script executing isn't guaranteed - home.js checks
// for the value on load and also listens for the event.
fn push_search_engine_to_home(app: &tauri::AppHandle, label: &str) {
    let engine = current_search_engine(app);
    let json = match serde_json::to_string(&engine) {
        Ok(j) => j,
        Err(_) => return,
    };
    if let Some(webview) = app.get_webview(label) {
        let script = format!(
            "window.__KITE_SEARCH_ENGINE__ = {json}; window.dispatchEvent(new CustomEvent('kite-search-engine'));"
        );
        let _ = webview.eval(&script);
    }
}

// Same mechanism as push_search_engine_to_home -
// crashed.html runs in a content-tab webview with zero Tauri IPC (see
// capabilities/content.json), so its own Reload button can't invoke() to
// find out what to reload. This pushes the tab's real URL (kept in
// TabInfo.url the whole time a tab is "crashed" - see on_navigation) in
// directly via webview.eval(). Called from both on_navigation and
// on_document_title_changed for the same reason those two call the
// bookmarks/search-engine pushes from both places: eval timing relative
// to the page's own script executing isn't guaranteed.
fn push_crashed_url_to_page(app: &tauri::AppHandle, label: &str) {
    let real_url = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs.iter().find(|t| t.label == label).map(|t| t.url.clone())
    };
    let Some(real_url) = real_url else { return };
    let json = match serde_json::to_string(&real_url) {
        Ok(j) => j,
        Err(_) => return,
    };
    if let Some(webview) = app.get_webview(label) {
        let script = format!("window.__KITE_CRASHED_URL__ = {json};");
        let _ = webview.eval(&script);
    }
}

// Answers a page's request to open a new window (target="_blank" links,
// window.open(), middle-click on some sites' JS-routed links). Kite has no
// secondary top-level windows, so the request is turned into a new tab in
// the same window and the native popup is denied.
//
// Guards, same spirit as open_link_in_new_tab below (any page script can
// trigger this, not just a trusted click):
//   - only http/https targets - about:blank / javascript: / data: popups
//     are denied rather than opened as blank tabs,
//   - the shared per-source-tab LinkOpenThrottle, so a page can't spam
//     tabs faster than LINK_OPEN_RATE_LIMIT_MS,
//   - a private tab's popups stay private.
//
// Tab creation is deferred onto the async runtime rather than done inside
// this callback: wry invokes it from WebView2's NewWindowRequested event,
// and building another webview re-entrantly from inside that event is
// exactly the deadlock Microsoft's WebView2 threading docs warn about.
fn handle_new_window_request(
    app: &tauri::AppHandle,
    source_label: &str,
    target: Url,
) -> tauri::webview::NewWindowResponse<tauri::Wry> {
    use tauri::webview::NewWindowResponse;

    if target.scheme() != "http" && target.scheme() != "https" {
        eprintln!("[kite] new-window request denied (unsupported scheme): {target}");
        return NewWindowResponse::Deny;
    }

    {
        let state = app.state::<SharedLinkOpenThrottle>();
        let mut st = state.lock_recover();
        let now = std::time::Instant::now();
        if let Some(last) = st.0.get(source_label) {
            if now.duration_since(*last).as_millis() < LINK_OPEN_RATE_LIMIT_MS {
                eprintln!("[kite] new-window request rate-limited: {target}");
                return NewWindowResponse::Deny;
            }
        }
        st.0.insert(source_label.to_string(), now);
    }

    let source_is_private = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == source_label)
            .map(|t| t.is_private)
            .unwrap_or(false)
    };

    eprintln!("[kite] new-window request -> new tab ({source_label}): {target}");
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        match create_tab_webview(&app, target.as_str(), source_is_private) {
            Ok(label) => {
                if let Err(e) = activate_tab(&app, &label) {
                    eprintln!("[kite] activate_tab failed for popup tab {label}: {e}");
                }
                emit_tabs_changed(&app);
                emit_active_url(&app);
            }
            Err(e) => eprintln!("[kite] could not open popup as a tab: {e}"),
        }
    });
    NewWindowResponse::Deny
}

fn create_tab_webview(app: &tauri::AppHandle, url: &str, private: bool) -> Result<String, String> {
    let window = app.get_window("main").ok_or("main window missing")?;

    let label = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let id = st.next_id;
        st.next_id += 1;
        format!("content-{id}")
    };

    let webview_url = if url == HOME_URL {
        WebviewUrl::App("home.html".into())
    } else if url == CRASHED_ASSET_MARKER {
        WebviewUrl::App("crashed.html".into())
    } else {
        let parsed = Url::parse(url).map_err(|e| e.to_string())?;
        WebviewUrl::External(parsed)
    };

    let (win_w, win_h) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        (st.window_size.0, st.window_size.1)
    };

    let app_for_nav = app.clone();
    let label_for_nav = label.clone();
    let app_for_title = app.clone();
    let label_for_title = label.clone();
    let app_for_popup = app.clone();
    let label_for_popup = label.clone();
    let url_for_error = url.to_string();

    // Every *enabled* extension's compiled init script gets added below,
    // same as the three built-in ones - each one guards itself against
    // the tab's current URL at runtime (see build_extension_script), so
    // handing all of them to every content tab, regardless of the URL
    // this particular tab happens to be created against, is correct: a
    // script whose matches don't apply to whatever's loaded right now
    // simply no-ops.
    //
    // Deliberately NOT skipped for HOME_URL/CRASHED_ASSET_MARKER, even
    // though extensions never want to run *on* those pages - every new
    // tab is created against HOME_URL first and only reaches a real site
    // via a later navigation in that same webview, and WebView2 fixes a
    // webview's init scripts at creation time with no way to add more on
    // a later navigation (see the module comment above LoadedExtension).
    // Skipping injection here would mean skipping it for every tab that
    // will ever exist, since none are created directly against a real
    // URL.
    let extension_scripts: Vec<String> = {
        let state = app.state::<SharedExtensions>();
        let mgr = state.lock_recover();
        mgr.extensions
            .iter()
            .filter(|e| e.enabled)
            .map(|e| e.compiled_js.clone())
            .collect()
    };

    let mut builder = WebviewBuilder::new(label.clone(), webview_url)
        .initialization_script(CONTEXT_MENU_SCRIPT)
        .initialization_script(FAVICON_SCRIPT)
        .initialization_script(PASSWORD_CAPTURE_SCRIPT)
        .initialization_script(POPUP_SHIM_SCRIPT);
    for script in extension_scripts {
        builder = builder.initialization_script(script);
    }

    let content_webview = window
        .add_child(
            builder
                // The actual privacy mechanism, not just a UI label - a
                // real non-persistent cookie/cache store per Tauri's docs
                // (WebView2 101.0.1210.39+ on Windows, WKWebView's
                // nonPersistent DataStore on macOS/iOS). Unsupported on
                // Android, which Kite doesn't target anyway.
                .incognito(private)
                // Without this, wry answers every NewWindowRequested with
                // SetHandled(true) and nothing else - i.e. it silently
                // swallows target="_blank" links and window.open() calls.
                // That is why links inside Google's AI Overview (and any
                // other result that opens in a new window) appeared to do
                // nothing. See handle_new_window_request.
                .on_new_window(move |popup_url, _features| {
                    handle_new_window_request(&app_for_popup, &label_for_popup, popup_url)
                })
                .on_navigation(move |nav_url| {
                    eprintln!("[kite] on_navigation ({label_for_nav}): {nav_url}");
                    let raw = nav_url.to_string();
                    let is_crash_page = is_crashed_asset_url(&raw);
                    let display_url = if is_home_asset_url(&raw) {
                        HOME_URL.to_string()
                    } else {
                        raw
                    };
                    let state = app_for_nav.state::<SharedTabState>();
                    let (is_active, is_private) = {
                        let mut st = state.lock_recover();
                        if let Some(tab) = st.tabs.iter_mut().find(|t| t.label == label_for_nav) {
                            tab.crashed = is_crash_page;
                            // A navigation to the bundled crash-recovery
                            // page isn't a real site visit - keep showing
                            // the tab's last real URL (this is what makes
                            // "crashed" a state a tab is in, rather than
                            // just another tab pointed at an internal
                            // page like Home) instead of overwriting it
                            // with the recovery page's own resolved URL.
                            if !is_crash_page {
                                tab.url = display_url.clone();
                                // New page, new count - see blocked_count's
                                // own doc comment on TabInfo.
                                tab.blocked_count = 0;
                                let host = url::Url::parse(&display_url)
                                    .ok()
                                    .and_then(|u| u.host_str().map(|h| h.to_string()));
                                tab.site_allowlisted = host
                                    .map(|h| is_host_allowlisted(&app_for_nav, &h))
                                    .unwrap_or(false);
                            }
                        }
                        let is_private = st
                            .tabs
                            .iter()
                            .find(|t| t.label == label_for_nav)
                            .map(|t| t.is_private)
                            .unwrap_or(false);
                        (st.active == label_for_nav, is_private)
                    };
                    // The home page isn't a real visited site - keep it out
                    // of history the same way a browser wouldn't log its
                    // own new-tab page. Push it its search engine setting
                    // instead, since it has no IPC access to fetch that
                    // itself (bookmarks no longer go to the home page - see
                    // the chrome-side bookmarks bar instead). The crash-
                    // recovery page isn't a real visit either, and needs
                    // the same kind of push (its real URL, so its Reload
                    // button knows where to go back to). A private tab's
                    // navigations are real visits, just deliberately never
                    // written to disk - see is_private's own doc comment.
                    if is_crash_page {
                        push_crashed_url_to_page(&app_for_nav, &label_for_nav);
                    } else if display_url == HOME_URL {
                        push_search_engine_to_home(&app_for_nav, &label_for_nav);
                    } else if !is_private {
                        record_history(&app_for_nav, &display_url);
                    }
                    emit_tabs_changed(&app_for_nav);
                    if is_active {
                        emit_active_url(&app_for_nav);
                    }
                    true
                })
                .on_document_title_changed(move |_webview, title| {
                    let state = app_for_title.state::<SharedTabState>();
                    let (tab_url, is_crashed, is_private) = {
                        let mut st = state.lock_recover();
                        if let Some(tab) = st.tabs.iter_mut().find(|t| t.label == label_for_title) {
                            // Neither the home page's static <title>Kite</title>
                            // nor the crash-recovery page's own static title
                            // should overwrite the tab's displayed title -
                            // mirrors the HOME_URL check, just keyed on the
                            // crashed flag too since a crashed tab keeps its
                            // real (non-HOME_URL) url the whole time.
                            if tab.url != HOME_URL && !tab.crashed {
                                tab.title = title.clone();
                            }
                            (Some(tab.url.clone()), tab.crashed, tab.is_private)
                        } else {
                            (None, false, false)
                        }
                    };
                    emit_tabs_changed(&app_for_title);
                    if let Some(url) = tab_url {
                        if is_crashed {
                            push_crashed_url_to_page(&app_for_title, &label_for_title);
                        } else if url == HOME_URL {
                            push_search_engine_to_home(&app_for_title, &label_for_title);
                        } else if !is_private {
                            // Guards against more than just "don't record
                            // this" - without this check, a private tab
                            // that happens to visit a URL already present
                            // in real history (a page you'd visited before
                            // going private) would overwrite that real
                            // entry's title via the .find() below, since
                            // update_history_title matches on URL alone
                            // with no notion of which tab it came from.
                            update_history_title(&app_for_title, &url, &title);
                        }
                    }
                })
                // Step 1: redirect into the Downloads folder and log
                // request/completion so we can confirm files land in the
                // right place before building the Downloads list UI.
                .on_download(|webview, event| {
                    match event {
                        DownloadEvent::Requested { url, destination } => {
                            let app = webview.app_handle();
                            // Free Download Manager handoff (opt-in). Returning
                            // false cancels Kite's own download of this file.
                            if try_hand_off_to_fdm(app, webview.label(), &url) {
                                return false;
                            }
                            match resolve_download_path(app, destination) {
                                Some(path) => {
                                    eprintln!(
                                        "[kite] download requested: {url} -> {}",
                                        path.display()
                                    );
                                    *destination = path;
                                }
                                None => {
                                    eprintln!(
                                        "[kite] download requested: {url} (Downloads folder not resolved, using default: {})",
                                        destination.display()
                                    );
                                }
                            }
                        }
                        DownloadEvent::Finished { url, path, success } => {
                            eprintln!(
                                "[kite] download finished: {url} -> {path:?}, success={success}"
                            );
                            let app = webview.app_handle();
                            let is_private = {
                                let state = app.state::<SharedTabState>();
                                let st = state.lock_recover();
                                st.tabs
                                    .iter()
                                    .find(|t| t.label == webview.label())
                                    .map(|t| t.is_private)
                                    .unwrap_or(false)
                            };
                            if is_private {
                                eprintln!("[kite] download from private tab, not logging: {url}");
                            } else {
                                record_download(app, url.as_str(), path.as_deref(), success);
                            }
                        }
                        _ => {}
                    }
                    true
                }),
            hidden_position(),
            {
                let (position, sidebar_width) = tab_bar_layout(app);
                content_size(win_w, win_h, &position, sidebar_width)
            },
        )
        .map_err(|e| format!("add_child failed for {url_for_error}: {e}"))?;

    // Windows-only, and the least-confirmed code in this project - see
    // watch_for_crash's own doc comment for why and what to do if it
    // doesn't compile as-is.
    #[cfg(windows)]
    watch_for_crash(&content_webview, app.clone(), label.clone());

    // Content blocking (see watch_for_requests) - installed the same way
    // as watch_for_crash above, right after the webview exists. Phase 1
    // (log-only) confirmed the hook fires; this now actually cancels
    // matched requests.
    #[cfg(windows)]
    watch_for_requests(&content_webview, app.clone(), label.clone());

    // Per-site permission memory (see watch_for_permission_requests) -
    // same install pattern as the two hooks above.
    #[cfg(windows)]
    watch_for_permission_requests(&content_webview, app.clone());

    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        st.tabs.push(TabInfo {
            label: label.clone(),
            title: "New Tab".into(),
            url: url.to_string(),
            zoom: 1.0,
            crashed: false,
            favicon: None,
            is_private: private,
            blocked_count: 0,
            site_allowlisted: false,
            suspended: false,
            muted: false,
        });
    }

    Ok(label)
}

fn activate_tab(app: &tauri::AppHandle, label: &str) -> Result<(), String> {
    let (prev_active, win_w, win_h, library_tab, tab_search_open, permission_prompt_open) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let prev = st.active.clone();
        st.active = label.to_string();
        (
            prev,
            st.window_size.0,
            st.window_size.1,
            st.library_tab.clone(),
            st.tab_search_open,
            st.permission_prompt_open,
        )
    };

    // The Library Panel (History/Bookmarks/Downloads/Settings) is a
    // full-window takeover of the chrome webview pinned to whichever tab
    // it was opened on (see library_tab's own comment on TabState), not
    // something that belongs to any tab's own content. Every tab-switch
    // path routes through this one function, so handling it here - rather
    // than separately in new_tab/switch_tab/close_tab/etc. - is the one
    // place that can't be missed.
    let is_library_tab = library_tab.as_deref() == Some(label);
    let was_library_tab = library_tab.as_deref() == Some(prev_active.as_str());
    let (position, sidebar_width) = tab_bar_layout(app);

    if is_library_tab {
        // Switching back to the tab the panel is pinned to - re-expand
        // chrome and let it reappear. The frontend's own "open"/
        // "library-mode" CSS was never removed while parked (only a real
        // close via hide_library does that), so nothing needs to be
        // re-sent to it here - it becomes visible again the instant
        // chrome's native size covers the window again. This tab's own
        // content webview is deliberately left alone below (not
        // repositioned/resized/focused) - it stays hidden underneath,
        // exactly like show_library_impl leaves it.
        if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
            let _ = chrome.set_size(LogicalSize::new(win_w, win_h));
        }
    } else if was_library_tab {
        // Switching away from the tab the panel is pinned to - shrink
        // chrome back down so the newly-active tab isn't hidden
        // underneath it (the original bug), but deliberately don't touch
        // library_tab or tell the frontend anything - it's parked, not
        // closed, and reopens automatically if the user comes back to
        // that tab. Chrome being shrunk means none of the frontend's
        // still-"open" state is even visible in the meantime regardless.
        //
        // Skipped while tab search or the permission prompt is open:
        // chrome needs to stay full-window for whichever overlay is
        // showing regardless of library_tab state in that case, and that
        // overlay's own hide_* command (not this function) is what
        // shrinks it back down once it actually closes.
        if !tab_search_open && !permission_prompt_open {
            if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
                let _ = chrome.set_size(chrome_normal_size(win_w, win_h, &position));
            }
        }
    }

    if !prev_active.is_empty() && prev_active != label {
        if let Some(prev_webview) = app.get_webview(&prev_active) {
            let _ = prev_webview.set_position(hidden_position());
        }
    }

    // While tab search or the permission prompt is open (see their own
    // show_*/hide_* commands), the active tab's own content webview must
    // stay parked off-screen regardless of which tab just became active -
    // this is exactly the bug that surfaced when closing the
    // currently-active tab from the search overlay: activate_tab picks a
    // new active tab under the hood, and without this guard it would
    // immediately un-park that new tab's webview and show it, burying the
    // still-open overlay underneath it (content webviews sit above chrome
    // in z-order - see show_tab_search's own comment). The overlay's own
    // close path (hide_tab_search / hide_permission_prompt) is what
    // un-parks whatever tab is active *then*.
    if !is_library_tab && !tab_search_open && !permission_prompt_open {
        if let Some(webview) = app.get_webview(label) {
            webview
                .set_position(visible_position(&position, sidebar_width))
                .map_err(|e| e.to_string())?;
            webview
                .set_size(content_size(win_w, win_h, &position, sidebar_width))
                .map_err(|e| e.to_string())?;
            // Positioning/resizing only makes it visible - it doesn't transfer
            // OS keyboard focus, which otherwise stays wherever it was before
            // the switch (a previous tab, or the chrome webview if switched
            // via a keyboard shortcut rather than a click into the page
            // itself). Without this, F12/typing/etc. keep targeting whatever
            // had focus before, not the tab now on screen - only a manual
            // click into the new tab's content was fixing that, which is
            // itself just an ordinary focus-follows-click, not activate_tab
            // doing anything right. Non-fatal if it fails (e.g. webview
            // briefly not ready) - the tab still displays correctly either
            // way, it just wouldn't have focus yet.
            let _ = webview.set_focus();
        }
    }

    emit_zoom_changed(app);

    Ok(())
}

// Swaps a tab's content over to the bundled crash-recovery page, in place -
// called once we've decided (see watch_for_crash) that its content
// webview's render process has died. Mirrors go_home's approach rather
// than calling webview.navigate() directly on the existing (crashed)
// webview: that would need the crashed page's exact platform-resolved
// asset URL (see is_home_asset_url's comment on why that's awkward), so -
// same as go_home - this builds a fresh webview at CRASHED_ASSET_MARKER
// and splices it into the old tab's spot, closing the old one after.
fn show_crashed_page(app: &tauri::AppHandle, old_label: &str) {
    let (real_url, real_title, real_is_private, was_muted) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        match st.tabs.iter().find(|t| t.label == old_label) {
            Some(t) => (t.url.clone(), t.title.clone(), t.is_private, t.muted),
            None => return, // tab was already closed
        }
    };

    let new_label = match create_tab_webview(app, CRASHED_ASSET_MARKER, real_is_private) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[kite] failed to show crashed page for {old_label}: {e}");
            return;
        }
    };

    let was_active = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let old_idx = st.tabs.iter().position(|t| t.label == old_label);
        // create_tab_webview always appends the new tab at the end of the
        // list, so new_idx is always > old_idx here - removing it first
        // doesn't shift old_idx before we insert at it.
        let new_idx = st.tabs.iter().position(|t| t.label == new_label);
        if let (Some(old_i), Some(new_i)) = (old_idx, new_idx) {
            let mut new_tab_info = st.tabs.remove(new_i);
            new_tab_info.url = real_url;
            new_tab_info.title = real_title;
            new_tab_info.crashed = true;
            st.tabs.insert(old_i, new_tab_info);
            st.tabs.remove(old_i + 1);
        }
        st.active == old_label
    };

    if let Some(old_webview) = app.get_webview(old_label) {
        let _ = old_webview.close();
    }

    if was_muted {
        apply_tab_muted(app, &new_label, true);
    }

    if was_active {
        let _ = activate_tab(app, &new_label);
    }

    push_crashed_url_to_page(app, &new_label);
    emit_tabs_changed(app);
    emit_active_url(app);
}

// Wakes a suspended tab back up - mirrors show_crashed_page's own "create
// a fresh webview under a brand new label, then splice it into the old
// tab's spot in the list" approach, and for the same reason: create_tab_webview
// always mints a new label via next_id internally, and duplicating its
// ~250-line WebviewBuilder setup (navigation/title/download handlers,
// extension script injection, crash/request watchers) just to be able to
// reuse the old label isn't worth maintaining two copies of all that in
// sync. The tab's visible identity - title, position in the strip, being
// "the same tab" as far as the person's concerned - survives the label
// swap underneath; nothing downstream holds onto a label across time
// (every consumer re-derives it fresh from the next get_tabs/tabs-changed
// snapshot), so the swap is invisible outside this function - EXCEPT to
// this function's own caller, which is why this returns the label to
// actually use from here on rather than assuming the caller's original
// label is still valid. switch_tab learned this the hard way: calling
// activate_tab with the pre-resume label after a real swap targeted a
// label nothing was listening on anymore (the actual webview now lived
// under new_label), so the tab silently stayed blank until a second
// click happened to hit it under its now-current label.
//
// If the tab was showing the crash-recovery page at the moment it got
// suspended, this incidentally "heals" it too: TabInfo.url always holds
// the real site address even while crashed (see that field's own
// comment), so create_tab_webview below loads that real address fresh
// rather than resuming into another dead page.
fn resume_tab(app: &tauri::AppHandle, old_label: &str) -> Result<String, String> {
    let (real_url, real_title, real_is_private, was_muted) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        let Some(tab) = st.tabs.iter().find(|t| t.label == old_label) else {
            // Tab was already closed - hand the label straight back
            // unchanged; the caller's own activate_tab/get_webview calls
            // against a nonexistent label already no-op harmlessly
            // elsewhere in this file, same as they would have before
            // suspension existed at all.
            return Ok(old_label.to_string());
        };
        if !tab.suspended {
            // Already awake - nothing to do, and critically: no label
            // change either, so the caller can keep using it as-is.
            return Ok(old_label.to_string());
        }
        (tab.url.clone(), tab.title.clone(), tab.is_private, tab.muted)
    };

    let new_label = create_tab_webview(app, &real_url, real_is_private)?;

    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let old_idx = st.tabs.iter().position(|t| t.label == old_label);
        // create_tab_webview always appends the new tab at the end of the
        // list, so new_idx is always > old_idx here - removing it first
        // doesn't shift old_idx before we insert at it (same guarantee
        // show_crashed_page's identical splice relies on).
        let new_idx = st.tabs.iter().position(|t| t.label == new_label);
        if let (Some(old_i), Some(new_i)) = (old_idx, new_idx) {
            let mut new_tab_info = st.tabs.remove(new_i);
            // Title only - favicon/blocked_count/site_allowlisted are
            // deliberately left at create_tab_webview's fresh defaults
            // rather than carried over from the old entry, since this is
            // a genuinely fresh page load (on_navigation will recompute
            // all three for real the moment it actually finishes loading,
            // same as any ordinary navigation would).
            new_tab_info.title = real_title;
            st.tabs.insert(old_i, new_tab_info);
            st.tabs.remove(old_i + 1);
        }
    }

    // Normally a no-op: suspend_tab already destroyed this webview, so
    // there's nothing left at old_label to close. Kept as a defensive
    // mirror of show_crashed_page's own cleanup in case resume_tab is
    // ever reached for a tab whose webview somehow still exists.
    if let Some(old_webview) = app.get_webview(old_label) {
        let _ = old_webview.close();
    }

    if was_muted {
        apply_tab_muted(app, &new_label, true);
    }

    // Deliberately doesn't call activate_tab itself (an earlier version
    // of this function did, gated on an "was this already the active
    // tab" check that turned out to always be false on the real call
    // path - switch_tab only ever calls resume_tab for a tab it's about
    // to switch *to*, which by definition isn't the currently-active one
    // yet). Activation is the caller's job, using the label returned here.
    Ok(new_label)
}

// WebView2's own render-process-crash signal isn't exposed through
// Tauri/wry's cross-platform Webview API - the only documented way to
// reach it is with_webview()'s escape hatch down to the raw WebView2 COM
// object (see tauri::webview::Webview::with_webview's own doc example,
// which uses this same ICoreWebView2Controller/webview2-com pattern for
// SetZoomFactor).
//
// Round 5: CoreWebView2() itself needs an unsafe block too, same as
// add_ProcessFailed below - both are raw COM calls.
#[cfg(windows)]
fn watch_for_crash(webview: &tauri::Webview, app: tauri::AppHandle, label: String) {
    let _ = webview.with_webview(move |platform_webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED;
        use webview2_com::ProcessFailedEventHandler;

        // ICoreWebView2 isn't handed to this closure directly - only the
        // controller is, matching Tauri's own with_webview() doc example
        // (which calls .controller().SetZoomFactor(...) the same way).
        // ICoreWebView2 comes from the controller's own CoreWebView2()
        // getter.
        let controller = platform_webview.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] watch_for_crash: couldn't get CoreWebView2: {e:?}");
                return;
            }
        };
        let app = app.clone();
        let label = label.clone();
        // The interface type ICoreWebView2ProcessFailedEventHandler has
        // no ::create - that's webview2-com's ergonomic wrapper struct
        // (ProcessFailedEventHandler, from its callback.rs, generated by
        // its #[event_callback] macro) implementing that interface, with
        // the closure taking (sender, args) - not just args.
        let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
            if let Some(args) = args {
                let mut kind = Default::default();
                unsafe {
                    let _ = args.ProcessFailedKind(&mut kind);
                }
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                    show_crashed_page(&app, &label);
                }
            }
            Ok(())
        }));
        // Round 4: add_ProcessFailed's actual signature in this resolved
        // version (per the compiler's own bindings.rs excerpt) takes the
        // token as a bare `*mut i64`, not an EventRegistrationToken
        // struct - the previous round's import was for a version of this
        // crate we're no longer pulling in at all (see Cargo.toml).
        // &mut i64 auto-coerces to *mut i64 at the call site.
        let mut token: i64 = 0;
        unsafe {
            let _ = core.add_ProcessFailed(&handler, &mut token);
        }
    });
}

// Embedded at compile time - see blocklist.txt's own header for source,
// license, and how to refresh it. This is only the seed/fallback list -
// see BLOCKLIST below for the live, swappable copy that refresh_blocklist
// replaces at runtime once it exists (this const never changes after
// compilation, same as before this feature).
const BLOCKLIST_SRC: &str = include_str!("blocklist.txt");

// File name for the on-disk override written once a runtime refresh
// succeeds - see blocklist_update_path/load_initial_blocklist. Lives
// next to kite_data.json in the app-data dir, but is deliberately a
// separate plain-text file rather than a field on PersistedData: at ~99k
// lines it has no business being serialized as a JSON string inside
// kite_data.json on every save.
const BLOCKLIST_UPDATE_FILE_NAME: &str = "blocklist_update.txt";

// A fetched/parsed list smaller than this is treated as a bad or
// truncated response rather than a real update - StevenBlack/hosts is
// ~99k entries, so anything drastically below that almost certainly
// means the fetch got an error/login page or was cut off mid-transfer.
// Also used to validate the on-disk override at startup, so a corrupted
// or hand-edited-into-garbage override file can't silently gut content
// blocking either.
const BLOCKLIST_MIN_SANE_ENTRIES: usize = 50_000;

// Swappable at runtime (see refresh_blocklist, added on top of this) -
// an RwLock rather than a plain HashSet since is_blocked_host sits on
// the hot path for every intercepted request across every tab (many
// concurrent readers; a refresh replacing the whole set is rare). The
// OnceLock only defers allocating the RwLock itself to first use;
// load_initial_blocklist (called once from setup(), before any tab
// exists to possibly trigger a request) overwrites its *contents*
// directly, so the lazy default built here is only ever a fallback in
// case that somehow didn't run first.
static BLOCKLIST: std::sync::OnceLock<std::sync::RwLock<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn parse_blocklist_text(text: &str) -> std::collections::HashSet<String> {
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_lowercase())
        .collect()
}

fn blocklist() -> &'static std::sync::RwLock<std::collections::HashSet<String>> {
    BLOCKLIST.get_or_init(|| std::sync::RwLock::new(parse_blocklist_text(BLOCKLIST_SRC)))
}

fn blocklist_update_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(BLOCKLIST_UPDATE_FILE_NAME))
}

// Called once from setup(), before the window/any tab webview exists -
// checks for a previously-refreshed list on disk and seeds BLOCKLIST
// from it instead of the compiled-in BLOCKLIST_SRC, if it's present and
// parses to a sane size. Silently falls back to the compiled-in list on
// any failure (no file yet, unreadable, too small/corrupted) - a refresh
// that's never succeeded, or a bad override file, should never leave
// content blocking worse off than a fresh install would be.
fn load_initial_blocklist(app: &tauri::AppHandle) {
    let Ok(path) = blocklist_update_path(app) else { return };
    let Ok(text) = fs::read_to_string(&path) else { return };
    let parsed = parse_blocklist_text(&text);
    let count = parsed.len();
    if count < BLOCKLIST_MIN_SANE_ENTRIES {
        eprintln!(
            "[kite] ignoring {BLOCKLIST_UPDATE_FILE_NAME} ({count} entries, expected at least {BLOCKLIST_MIN_SANE_ENTRIES}) - using bundled blocklist instead"
        );
        return;
    }
    *blocklist().write_recover() = parsed;
    eprintln!("[kite] loaded refreshed blocklist from disk: {count} entries");
}

// Matches a request host against the blocklist: either the host itself is
// listed, or one of its parent domains is (so "googlesyndication.com"
// being listed also blocks "pagead2.googlesyndication.com" without every
// subdomain needing its own entry). Walks up the label chain doing O(1)
// HashSet lookups rather than the old approach's per-entry string
// scan/format! - fine at 12 entries, not at 99k.
fn is_blocked_host(host: &str) -> bool {
    let host = host.to_lowercase();
    let list = blocklist().read_recover();
    if list.contains(&host) {
        return true;
    }
    let mut rest = host.as_str();
    while let Some(dot) = rest.find('.') {
        rest = &rest[dot + 1..];
        if rest.is_empty() {
            break;
        }
        if list.contains(rest) {
            return true;
        }
    }
    false
}

// Checks a host against the per-site allowlist (PersistedData.
// content_blocking_allowlist). Matches in both directions - host is (or
// is a subdomain of) an allowlisted entry, OR the allowlisted entry is a
// subdomain of host - rather than exact-string-only. That's a deliberate
// simplification: this is plain hostname comparison, not real
// public-suffix-list-aware "registrable domain" matching (no dependency
// on a PSL crate/data file for that yet), so allowlisting "www.
// nytimes.com" won't automatically cover "cooking.nytimes.com" - only
// exact matches and this host's own subdomains. Good enough for "turn
// blocking off for the site I'm actually on" in the common case; a real
// eTLD+1-aware allowlist is a possible future improvement, not this pass.
fn host_matches_allowlist(host: &str, allowlist: &[String]) -> bool {
    let host = host.to_lowercase();
    allowlist.iter().any(|entry| {
        let entry = entry.to_lowercase();
        host == entry || host.ends_with(&format!(".{entry}")) || entry.ends_with(&format!(".{host}"))
    })
}

// Single-host check against the live persisted allowlist - used from
// on_navigation, where recomputing per navigation (not per request) is
// cheap enough to just fetch the current list fresh each time.
fn is_host_allowlisted(app: &tauri::AppHandle, host: &str) -> bool {
    let allowlist = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        st.data.content_blocking_allowlist.clone()
    };
    host_matches_allowlist(host, &allowlist)
}

// Recomputes site_allowlisted for every open tab against the current
// allowlist - called after toggle_site_allowlist changes it, since the
// same host could be open in more than one tab (a toggle in one tab
// should be reflected everywhere that host is showing, not just the tab
// that triggered it). Fetches the allowlist once rather than per-tab, to
// avoid re-locking SharedAppData in a loop.
fn refresh_site_allowlisted_for_all_tabs(app: &tauri::AppHandle) {
    let allowlist = {
        let state = app.state::<SharedAppData>();
        let st = state.lock_recover();
        st.data.content_blocking_allowlist.clone()
    };
    let state = app.state::<SharedTabState>();
    let mut st = state.lock_recover();
    for tab in st.tabs.iter_mut() {
        let host = url::Url::parse(&tab.url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_lowercase()));
        tab.site_allowlisted = host
            .map(|h| host_matches_allowlist(&h, &allowlist))
            .unwrap_or(false);
    }
}

// Intercepts every outgoing resource request (main document, scripts,
// images, XHR, everything) for a content tab's webview and cancels the
// ones matching the blocklist by handing back an empty 200 response
// instead of letting them reach the network - Phase 2 of content
// blocking. Phase 1 (log every request, no blocking) confirmed this hook
// fires correctly, including for Kite's own internal traffic
// (ipc.localhost, 127.0.0.1) - so is_kite_internal below is deliberate
// defense in depth, not a hypothetical: without it, a bad future
// blocklist entry could break Kite's own IPC/asset loading, not just
// third-party ad requests.
//
// Same COM escape-hatch pattern as watch_for_crash: with_webview() ->
// controller -> CoreWebView2 -> raw ICoreWebView2 event registration.
// AddWebResourceRequestedFilter lives on ICoreWebView2_2 (added after the
// base ICoreWebView2 interface), so this needs a .cast() up first -
// confirmed working as of the Phase 1 build. get_Environment() is also on
// ICoreWebView2_2 (confirmed against Microsoft's own WebView2 sample
// code), so core2 covers both needs. CreateWebResourceResponse and
// args.SetResponse() are UNCONFIRMED against this exact webview2-com
// version - most likely spot for the next compile error if there is one.
#[cfg(windows)]
fn watch_for_requests(webview: &tauri::Webview, app: tauri::AppHandle, label: String) {
    let _ = webview.with_webview(move |platform_webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_2, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        };
        use webview2_com::WebResourceRequestedEventHandler;
        // .cast() (QueryInterface) is a trait method, not an inherent one -
        // needs this import or it's invisible, same as any other windows-rs
        // interface cast.
        use windows::core::Interface;

        let controller = platform_webview.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] watch_for_requests: couldn't get CoreWebView2: {e:?}");
                return;
            }
        };

        let core2: ICoreWebView2_2 = match core.cast() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] watch_for_requests: couldn't get ICoreWebView2_2: {e:?}");
                return;
            }
        };

        unsafe {
            let _ = core2.AddWebResourceRequestedFilter(
                windows::core::w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );
        }

        // Cloned so the closure below can call .Environment() on its own
        // copy while `core` itself is still needed afterward, for
        // add_WebResourceRequested - windows-rs COM interface wrappers are
        // just refcounted pointers, so .clone() here is a cheap AddRef,
        // not a deep copy. Environment() lives on ICoreWebView2_2 (core2),
        // not the base ICoreWebView2 - confirmed against Microsoft's own
        // WebView2 sample code (QueryInterface to ICoreWebView2_2, then
        // get_Environment).
        let core2_for_handler = core2.clone();
        let app_for_handler = app.clone();
        let label_for_log = label.clone();

        let handler = WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
            let content_blocking_enabled = {
                let state = app_for_handler.state::<SharedAppData>();
                let st = state.lock_recover();
                st.data.settings.content_blocking_enabled
            };
            if !content_blocking_enabled {
                return Ok(());
            }

            // Per-site exception (see toggle_site_allowlist / the shield
            // badge) - reads the cached flag on TabInfo rather than
            // re-parsing tab.url and re-checking the allowlist on every
            // single resource request, since this runs a lot more often
            // than a navigation does.
            let site_allowlisted = {
                let state = app_for_handler.state::<SharedTabState>();
                let st = state.lock_recover();
                st.tabs
                    .iter()
                    .find(|t| t.label == label_for_log)
                    .map(|t| t.site_allowlisted)
                    .unwrap_or(false)
            };
            if site_allowlisted {
                return Ok(());
            }

            let Some(args) = args else { return Ok(()) };
            let Ok(request) = (unsafe { args.Request() }) else { return Ok(()) };

            let mut uri_ptr = windows::core::PWSTR::null();
            let uri = unsafe {
                if request.Uri(&mut uri_ptr).is_ok() && !uri_ptr.is_null() {
                    uri_ptr.to_string().unwrap_or_default()
                } else {
                    return Ok(());
                }
            };

            let Some(host) = url::Url::parse(&uri).ok().and_then(|u| u.host_str().map(|h| h.to_string())) else {
                return Ok(());
            };

            // Never let the blocklist matter for Kite's own traffic, no
            // matter what ends up in that list later - see the function
            // doc comment above.
            let is_kite_internal = matches!(
                host.as_str(),
                "ipc.localhost" | "127.0.0.1" | "tauri.localhost" | "localhost"
            );

            if !is_kite_internal && is_blocked_host(&host) {
                eprintln!("[kite] ({label_for_log}) blocked: {uri}");
                if let Ok(environment) = unsafe { core2_for_handler.Environment() } {
                    if let Ok(response) = unsafe {
                        environment.CreateWebResourceResponse(
                            None,
                            200,
                            windows::core::w!("OK"),
                            windows::core::w!(""),
                        )
                    } {
                        let _ = unsafe { args.SetResponse(&response) };
                        increment_blocked_count(&app_for_handler, &label_for_log);
                    }
                }
            }

            Ok(())
        }));

        // Same *mut i64 token quirk watch_for_crash already worked out
        // for add_ProcessFailed - confirmed matching here too as of the
        // Phase 1 build.
        let mut token: i64 = 0;
        unsafe {
            let _ = core.add_WebResourceRequested(&handler, &mut token);
        }
    });
}

// Per-site permission memory's enforcement half (see the module comment
// above SitePermissions for the overall design). add_PermissionRequested
// lives on the base ICoreWebView2 interface - same interface watch_for_
// crash already gets via controller.CoreWebView2(), no ICoreWebView2_2
// cast needed here unlike watch_for_requests above.
//
// Only four of WebView2's permission kinds are handled (camera,
// microphone, geolocation, notifications - the four covered by this
// feature); anything else (autoplay, clipboard-read, local fonts, etc.)
// falls through the match's `_` arm untouched, leaving WebView2's own
// default behavior for those exactly as it was before this function
// existed.
//
// For each of those four kinds, this always calls SetSavesInProfile(false)
// (via ICoreWebView2PermissionRequestedEventArgs3 - added after the base
// args interface, needs a .cast() up) before looking anything up. Without
// that, WebView2 persists whatever answer it settles on - ours or its own
// native prompt's - into its own engine-level permission store and simply
// stops firing PermissionRequested for that origin+kind afterward,
// regardless of what Kite's own site_permissions map says later. An
// earlier version of this feature discovered that the hard way: clearing
// a decision back to "ask every time" in Settings had no effect, because
// WebView2 never asked again to find out. SetSavesInProfile(false) turns
// that persistence off per-request, so Kite's own site_permissions map
// stays the *only* place a decision is remembered - exactly what this
// feature is for. (An earlier revision worked around the same problem
// from the other side, via ICoreWebView2Profile4::SetPermissionState after
// the fact - that was real COM surface area doing a job this one call
// already does at the source; removed once this was found.)
//
// When Kite has a recorded decision, this also calls SetState and returns
// without taking a deferral - WebView2 treats an undeferred handler
// return as "the state I see now is final", so a synchronous SetState is
// enough (confirmed against the ProcessFailedEventHandler pattern
// watch_for_crash already uses for a similarly synchronous decision).
// When there's no recorded decision yet, SetState is left untouched -
// WebView2 still shows its own native permission prompt for that request,
// same as if this feature didn't exist, just now guaranteed to ask again
// next time too rather than silently adopting whatever the person picked
// once. Capturing that native prompt's own answer (via GetDeferral) so a
// first-time choice gets remembered automatically is a possible later
// addition, not this pass - recording a decision happens through
// set_site_permission (the Settings "Site permissions" list) instead.

// --- Per-site permission memory: custom prompt UI (Stage 1) ---
//
// WebView2's own native permission bar can't be repositioned or
// restyled via any public API (confirmed via Microsoft's own docs) -
// this replaces it with Kite's own centered prompt. Stage 1 (this) is
// just the backend plumbing: watch_for_permission_requests takes a
// deferral instead of leaving state untouched when there's no recorded
// decision, stashes it here, and emits "permission-requested" so a
// (future, Stage 2) frontend prompt can show something and eventually
// call resolve_permission_prompt. No UI exists yet as of this stage - a
// request just sits pending, and WebView2's native bar does NOT show
// (taking the deferral is what suppresses it) until something calls
// resolve_permission_prompt.
//
// The args/deferral COM objects have to survive the gap between "the
// request came in" (on the WebView2/UI thread) and "the person clicks a
// button" (whenever resolve_permission_prompt's IPC call lands, on
// whatever thread Tauri's blocking-command pool runs it on - not
// guaranteed to be that same thread). The first attempt at this used
// windows::core::AgileReference<T> to marshal them across that gap -
// confirmed against windows-core 0.61.0's own source that the API
// exists and does what its docs say - but that failed at runtime:
// AgileReference::new() on both these types returns HRESULT
// 0x80040155, "Failed to find proxy registration for IID". Unlike
// ordinary COM interfaces with a registered typelib/proxy, WebView2's
// interfaces were never set up for standard COM marshaling - they're
// only valid to call from the thread that owns the WebView2 controller,
// full stop.
//
// So instead: store the raw interface pointers as plain usize values,
// via windows::core::Interface::into_raw() (hands back a *mut c_void
// without releasing the object's held reference - confirmed against
// windows-core 0.61.0's own Interface trait source). Moving an integer
// between threads has no COM-apartment implications, unlike moving the
// wrapped interface type itself would - the pointers are only ever
// turned back into live interface objects (via Interface::from_raw(),
// which takes ownership of that same held reference back rather than
// adding a new one - exactly balancing the into_raw() call that
// produced it) inside a with_webview closure in
// resolve_permission_prompt_windows below, i.e. back on the correct
// thread, the same with_webview-as-thread-hop mechanism this file's
// sync_webview2_permission_state already established further down.
#[cfg(windows)]
struct PendingPermissionRequest {
    args_ptr: usize,
    deferral_ptr: usize,
    host: String,
    kind: String,
    // The content webview's own Tauri label (e.g. "content-3") - not used
    // for anything at request time, only so close_tab can find and clean
    // up entries belonging to a tab that's closing. See close_tab's own
    // sweep of this, mirroring the same thing it already does for
    // SharedPendingLogins.
    tab_label: String,
}

// SAFETY: args_ptr/deferral_ptr are opaque integers, not live interface
// handles - moving/storing them across threads is just moving data, no
// different from any other usize. They're only ever reconstituted into
// actual COM objects (via Interface::from_raw()) inside a with_webview
// closure that runs on the correct (WebView2 UI) thread - see
// resolve_permission_prompt_windows. host/kind are plain owned Strings,
// already Send+Sync on their own.
#[cfg(windows)]
unsafe impl Send for PendingPermissionRequest {}
#[cfg(windows)]
unsafe impl Sync for PendingPermissionRequest {}

#[cfg(windows)]
#[derive(Default)]
struct PendingPermissionRequests {
    next_id: u64,
    map: std::collections::HashMap<u64, PendingPermissionRequest>,
}

#[cfg(windows)]
type SharedPendingPermissionRequests = Mutex<PendingPermissionRequests>;

// Pushed to the chrome webview so the (future) Stage 2 prompt knows
// what to render - deliberately just id/host/kind, no COM types (those
// never leave Rust - see PendingPermissionRequest above).
#[cfg(windows)]
#[derive(Clone, Serialize)]
struct PermissionPromptPayload {
    id: u64,
    host: String,
    kind: String,
}

#[cfg(windows)]
fn watch_for_permission_requests(webview: &tauri::Webview, app: tauri::AppHandle) {
    // Captured before the with_webview closure below (which needs `move`
    // and can't hold a borrow of `webview` itself) - see close_tab's own
    // sweep of this tab's entries in SharedPendingPermissionRequests,
    // which is what this label is actually for.
    let tab_label = webview.label().to_string();
    let _ = webview.with_webview(move |platform_webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2PermissionRequestedEventArgs3, COREWEBVIEW2_PERMISSION_KIND_CAMERA,
            COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
            COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
            COREWEBVIEW2_PERMISSION_STATE_DENY,
        };
        use webview2_com::PermissionRequestedEventHandler;
        // .cast() (QueryInterface) is a trait method, not an inherent one -
        // needs this import, same as watch_for_requests's own ICoreWebView2_2
        // cast a few hundred lines up. Also brings in .into_raw(), used
        // below to stash args/deferral across the gap until
        // resolve_permission_prompt - see PendingPermissionRequest's own
        // doc comment.
        use windows::core::Interface;

        let controller = platform_webview.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] watch_for_permission_requests: couldn't get CoreWebView2: {e:?}");
                return;
            }
        };

        let app_for_handler = app.clone();
        let tab_label_for_handler = tab_label.clone();

        let handler = PermissionRequestedEventHandler::create(Box::new(move |_sender, args| {
            let Some(args) = args else { return Ok(()) };

            let mut kind = Default::default();
            if unsafe { args.PermissionKind(&mut kind) }.is_err() {
                return Ok(());
            }
            let field = match kind {
                COREWEBVIEW2_PERMISSION_KIND_CAMERA => "camera",
                COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => "microphone",
                COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => "geolocation",
                COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS => "notifications",
                _ => return Ok(()), // not one of the four kinds this feature manages
            };

            // See the function doc comment above for why this matters -
            // without it, WebView2's own engine-level store would end up
            // disagreeing with Kite's site_permissions the moment a
            // decision gets changed or cleared.
            if let Ok(args3) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                unsafe {
                    let _ = args3.SetSavesInProfile(false);
                }
            }

            // Same PWSTR -> String idiom watch_for_requests already uses
            // for WebResourceRequestedEventArgs::Request()::Uri - Args::
            // Uri here is the same shape (out-param PWSTR), just on a
            // different COM interface.
            let mut uri_ptr = windows::core::PWSTR::null();
            let uri = unsafe {
                if args.Uri(&mut uri_ptr).is_ok() && !uri_ptr.is_null() {
                    uri_ptr.to_string().unwrap_or_default()
                } else {
                    return Ok(());
                }
            };
            let Some(host) = url::Url::parse(&uri).ok().and_then(|u| u.host_str().map(normalize_host)) else {
                return Ok(());
            };

            let decision = {
                let state = app_for_handler.state::<SharedAppData>();
                let st = state.lock_recover();
                st.data.site_permissions.get(&host).and_then(|p| match field {
                    "camera" => p.camera,
                    "microphone" => p.microphone,
                    "geolocation" => p.geolocation,
                    "notifications" => p.notifications,
                    _ => unreachable!(),
                })
            };

            if let Some(decision) = decision {
                let win_state = match decision {
                    SitePermissionState::Allow => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
                    SitePermissionState::Deny => COREWEBVIEW2_PERMISSION_STATE_DENY,
                };
                unsafe {
                    let _ = args.SetState(win_state);
                }
                return Ok(());
            }

            // No recorded decision - Stage 1 of the custom prompt UI (see
            // PendingPermissionRequest's own doc comment above). Take a
            // deferral so returning from this handler doesn't finalize
            // anything, stash args+deferral under a fresh id, and tell the
            // chrome webview a prompt is needed. Nothing shows a prompt yet
            // (that's Stage 2) - until resolve_permission_prompt is called
            // for this id, the request just sits pending; WebView2's own
            // native bar does NOT show, since taking the deferral is what
            // suppresses it. Confirmed working end-to-end (manually, via
            // DevTools) before any Stage 2 UI was built.
            let deferral = match unsafe { args.GetDeferral() } {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[kite] watch_for_permission_requests: GetDeferral failed: {e:?}");
                    return Ok(());
                }
            };
            // into_raw() hands back the pointer without releasing the
            // reference each of these objects already holds - see
            // PendingPermissionRequest's own doc comment for why this,
            // and not AgileReference, is what's stored here.
            let args_ptr = args.into_raw() as usize;
            let deferral_ptr = deferral.into_raw() as usize;

            let id = {
                let state = app_for_handler.state::<SharedPendingPermissionRequests>();
                let mut st = state.lock_recover();
                let id = st.next_id;
                st.next_id += 1;
                st.map.insert(
                    id,
                    PendingPermissionRequest {
                        args_ptr,
                        deferral_ptr,
                        host: host.clone(),
                        kind: field.to_string(),
                        tab_label: tab_label_for_handler.clone(),
                    },
                );
                id
            };

            let _ = app_for_handler.emit_to(
                MAIN_WEBVIEW_LABEL,
                "permission-requested",
                PermissionPromptPayload {
                    id,
                    host,
                    kind: field.to_string(),
                },
            );

            Ok(())
        }));

        let mut token: i64 = 0;
        unsafe {
            let _ = core.add_PermissionRequested(&handler, &mut token);
        }
    });
}

// The belt to SetSavesInProfile's suspenders above. SetSavesInProfile(false)
// only stops WebView2 from caching a decision *from this point forward* -
// it does nothing to clear a decision WebView2 already cached before that
// fix existed (e.g. from earlier testing, or from any origin+kind pair
// resolved before this feature had SetSavesInProfile at all). Without
// this function, a stale cached answer from before just keeps getting
// silently honored forever, with WebView2 never asking - or calling
// SetSavesInProfile - again for that origin+kind, since it already
// considers the question settled. Confirmed the hard way: after clearing
// a decision back to "ask every time" in Settings, camera on a test site
// kept resolving instantly to whatever had been cached days earlier,
// with no prompt and no call into watch_for_permission_requests at all.
//
// So this actively resets WebView2's own persisted per-origin store via
// the separate ICoreWebView2Profile4::SetPermissionState API, called from
// set_site_permission/remove_site_permissions whenever a person changes
// something in Settings - independent of, and a different fix from,
// SetSavesInProfile above. The two together: SetSavesInProfile stops new
// staleness from accumulating; this clears out whatever's already there.
//
// Deliberately fire-and-forget (no wait_for_async_operation, no blocking
// on the result) - an earlier version of this exact function blocked on
// the async completion and froze Kite ("Not Responding") by nesting a
// message-pump wait inside with_webview's own call chain. There's nothing
// in the UI that depends on this having finished by the time the command
// returns (the Settings list reads Kite's own site_permissions map, not
// WebView2's engine-level store), so there's nothing to gain by waiting -
// only risk.
#[cfg(windows)]
fn sync_webview2_permission_state(
    app: &tauri::AppHandle,
    host: &str,
    kind: &str,
    decision: Option<SitePermissionState>,
) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Profile4, ICoreWebView2_13, COREWEBVIEW2_PERMISSION_KIND_CAMERA,
        COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
        COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        COREWEBVIEW2_PERMISSION_STATE_DEFAULT, COREWEBVIEW2_PERMISSION_STATE_DENY,
    };
    use webview2_com::SetPermissionStateCompletedHandler;
    use windows::core::{Interface, HSTRING};

    let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) else {
        return;
    };

    let permission_kind = match kind {
        "camera" => COREWEBVIEW2_PERMISSION_KIND_CAMERA,
        "microphone" => COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
        "geolocation" => COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION,
        "notifications" => COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS,
        _ => return,
    };
    // None -> DEFAULT is the reset-to-"ask again" case that motivated
    // this whole function - see the doc comment above.
    let permission_state = match decision {
        Some(SitePermissionState::Allow) => COREWEBVIEW2_PERMISSION_STATE_ALLOW,
        Some(SitePermissionState::Deny) => COREWEBVIEW2_PERMISSION_STATE_DENY,
        None => COREWEBVIEW2_PERMISSION_STATE_DEFAULT,
    };
    let origin = format!("https://{host}");
    let host_owned = host.to_string();
    let kind_owned = kind.to_string();
    // Separate clones for the inner (async completion) closure below,
    // since a `move` closure takes ownership at creation time regardless
    // of when/whether it runs - host_owned/kind_owned need to survive
    // untouched for the outer closure's own error branch further down.
    let host_for_completion = host_owned.clone();
    let kind_for_completion = kind_owned.clone();

    // No channel, no rx.recv() - with_webview's closure fires the async
    // call and returns immediately without waiting for it to land. Errors
    // still get logged, just asynchronously once WebView2 gets around to
    // invoking the completed handler on its own.
    let _ = chrome.with_webview(move |platform_webview| {
        let controller = platform_webview.controller();
        let outcome: webview2_com::Result<()> = (|| {
            let core = unsafe { controller.CoreWebView2() }?;
            let core13: ICoreWebView2_13 = core.cast()?;
            let profile = unsafe { core13.Profile() }?;
            let profile4: ICoreWebView2Profile4 = profile.cast()?;
            let origin_hstring = HSTRING::from(origin.as_str());

            let completed_handler = SetPermissionStateCompletedHandler::create(Box::new(move |result| {
                if let Err(e) = result {
                    eprintln!(
                        "[kite] sync_webview2_permission_state({host_for_completion}, {kind_for_completion}) completion: {e:?}"
                    );
                }
                Ok(())
            }));

            unsafe {
                profile4.SetPermissionState(permission_kind, &origin_hstring, permission_state, &completed_handler)
            }
            .map_err(webview2_com::Error::WindowsError)
        })();

        // Errors from actually *starting* the call (as opposed to errors
        // reported later via the completed handler above) surface here,
        // synchronously - still just logged, never propagated back to the
        // command's Result, since a failure here shouldn't block the
        // (already-succeeded) PersistedData write this is layered on top of.
        if let Err(e) = outcome {
            eprintln!("[kite] sync_webview2_permission_state({host_owned}, {kind_owned}): {e:?}");
        }
    });
}

// Vault must already be unlocked for "Fill card"/"Fill address" items to
// appear at all in the editable-field context menu below - offering
// items that would just error out with "Vault is locked" the instant
// they're clicked is worse than simply not offering them, so a locked
// (or empty) vault means the menu doesn't grow these entries rather than
// showing them disabled. Logins are skipped here entirely - a login has
// its own dedicated autofill prompt (see report_login_form_present) tied
// to the page's actual login form, not this generic right-click path.
fn vault_autofill_menu_labels(app: &tauri::AppHandle) -> (Vec<String>, Vec<String>) {
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let Some(key) = vst.key else {
        return (Vec::new(), Vec::new());
    };
    let Some(file) = load_vault_file(&vst.file_path) else {
        return (Vec::new(), Vec::new());
    };
    let mut card_labels = Vec::new();
    let mut address_labels = Vec::new();
    for e in &file.entries {
        if let Some(rec) = vault_decrypt(&key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
        {
            match rec {
                VaultRecordPlaintext::Card(c) => card_labels.push(c.label),
                VaultRecordPlaintext::Address(a) => address_labels.push(a.label),
                VaultRecordPlaintext::Login(_) => {}
            }
        }
    }
    card_labels.sort();
    address_labels.sort();
    (card_labels, address_labels)
}

// "Download Link with Free Download Manager" - only offered when FDM is
// actually installed, whether or not automatic handoff is switched on:
// it's the manual route for downloads the person wants in FDM without
// sending everything there.
fn fdm_link_menu_items(app: &tauri::AppHandle) -> Result<Vec<MenuItem<tauri::Wry>>, String> {
    let custom = {
        let state = app.state::<SharedAppData>();
        let c = state.lock_recover().data.settings.fdm_path.clone();
        c
    };
    if fdm::find(custom.as_deref()).is_none() {
        return Ok(Vec::new());
    }
    Ok(vec![MenuItem::with_id(
        app,
        "ctx-fdm-link",
        "Download Link with Free Download Manager",
        true,
        None::<&str>,
    )
    .map_err(|e| e.to_string())?])
}

// Builds the native popup menu shown for a given right-click target.
// target_type is already validated against a fixed set by the caller
// (report_context_menu) before reaching here.
fn build_context_menu(
    app: &tauri::AppHandle,
    target_type: &str,
    has_href: bool,
    has_src: bool,
    has_selection: bool,
) -> Result<Menu<tauri::Wry>, String> {
    let mut builder = MenuBuilder::new(app);
    builder = match target_type {
        "link" if has_href => builder
            .item(
                &MenuItem::with_id(app, "ctx-open-link", "Open Link in New Tab", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .item(
                &MenuItem::with_id(app, "ctx-copy-link", "Copy Link", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .items(&fdm_link_menu_items(app)?.iter().map(|i| i as &dyn tauri::menu::IsMenuItem<tauri::Wry>).collect::<Vec<_>>()),
        "image" if has_src => builder
            .item(
                &MenuItem::with_id(app, "ctx-open-image", "Open Image in New Tab", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .separator()
            .item(
                &MenuItem::with_id(app, "ctx-save-image", "Save Image As...", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .item(
                &MenuItem::with_id(app, "ctx-copy-image", "Copy Image", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .item(
                &MenuItem::with_id(app, "ctx-copy-image-src", "Copy Image Address", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            ),
        "editable" if has_selection => builder
            .item(&MenuItem::with_id(app, "ctx-cut-selection", "Cut", true, None::<&str>).map_err(|e| e.to_string())?)
            .item(&MenuItem::with_id(app, "ctx-copy-selection", "Copy", true, None::<&str>).map_err(|e| e.to_string())?)
            .item(&MenuItem::with_id(app, "ctx-paste", "Paste", true, None::<&str>).map_err(|e| e.to_string())?)
            .separator()
            .item(&MenuItem::with_id(app, "ctx-select-all", "Select All", true, None::<&str>).map_err(|e| e.to_string())?),
        "editable" => builder
            .item(&MenuItem::with_id(app, "ctx-paste", "Paste", true, None::<&str>).map_err(|e| e.to_string())?)
            .item(&MenuItem::with_id(app, "ctx-select-all", "Select All", true, None::<&str>).map_err(|e| e.to_string())?),
        "selection" if has_selection => builder
            .item(
                &MenuItem::with_id(app, "ctx-copy-selection", "Copy", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .item(
                &MenuItem::with_id(app, "ctx-select-all", "Select All", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            ),
        _ => builder
            .item(&MenuItem::with_id(app, "ctx-back", "Back", true, None::<&str>).map_err(|e| e.to_string())?)
            .item(
                &MenuItem::with_id(app, "ctx-forward", "Forward", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            )
            .item(
                &MenuItem::with_id(app, "ctx-reload", "Reload", true, None::<&str>)
                    .map_err(|e| e.to_string())?,
            ),
    };

    // Appended after the match (rather than folded into the "editable"
    // arms above) because the number of items depends on how many cards/
    // addresses are actually saved - a fixed method-chain can't express
    // "one .item() call per saved label" the way a plain loop with
    // reassignment can. A flat list ("Fill card: Personal Visa", "Fill
    // card: Work Amex", ...) rather than a submenu keeps this simple and
    // avoids introducing Submenu's own builder type into this function's
    // signature for what's realistically a short, glanceable list.
    if target_type == "editable" {
        let (card_labels, address_labels) = vault_autofill_menu_labels(app);
        if !card_labels.is_empty() || !address_labels.is_empty() {
            builder = builder.separator();
            for label in &card_labels {
                let id = format!("ctx-fill-card:{label}");
                let text = format!("Fill card: {label}");
                builder = builder.item(
                    &MenuItem::with_id(app, id.as_str(), text.as_str(), true, None::<&str>)
                        .map_err(|e| e.to_string())?,
                );
            }
            for label in &address_labels {
                let id = format!("ctx-fill-address:{label}");
                let text = format!("Fill address: {label}");
                builder = builder.item(
                    &MenuItem::with_id(app, id.as_str(), text.as_str(), true, None::<&str>)
                        .map_err(|e| e.to_string())?,
                );
            }
        }
    }

    builder.build().map_err(|e| e.to_string())
}

// Runs whichever action the user picked from the popup menu built above.
// Reads the target recorded by report_context_menu, since menu item clicks
// only carry an id, not the original click data. Save Image / Copy Image
// need to fetch the image's actual bytes (not just its URL) - see
// save_image_as/copy_image_to_clipboard below - and this handler fires
// on the main/menu-event thread, so those two are dispatched onto their
// own thread rather than blocking it on a network fetch + (for Save) a
// modal dialog.
fn handle_context_menu_event(app: &tauri::AppHandle, id: &str) {
    let target = {
        let state = app.state::<SharedContextMenu>();
        let st = state.lock_recover();
        st.clone()
    };
    let Some(target) = target else { return };
    let source_is_private = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == target.source_label)
            .map(|t| t.is_private)
            .unwrap_or(false)
    };

    match id {
        "ctx-open-link" => {
            if let Some(href) = target.href {
                if let Ok(label) = create_tab_webview(app, &href, source_is_private) {
                    let _ = activate_tab(app, &label);
                    emit_tabs_changed(app);
                    emit_active_url(app);
                }
            }
        }
        "ctx-copy-link" => {
            if let Some(href) = target.href {
                let _ = app.clipboard().write_text(href);
            }
        }
        "ctx-fdm-link" => {
            if let Some(href) = target.href {
                let (custom, args) = {
                    let state = app.state::<SharedAppData>();
                    let st = state.lock_recover();
                    (st.data.settings.fdm_path.clone(), st.data.settings.fdm_args.clone())
                };
                match (fdm::find(custom.as_deref()), Url::parse(&href)) {
                    (Some(exe), Ok(url)) => {
                        if let Err(e) = fdm::launch(&exe, &args, &url) {
                            eprintln!("[kite] FDM link handoff failed: {e}");
                        }
                    }
                    _ => eprintln!("[kite] FDM link handoff skipped (FDM not found or bad URL)"),
                }
            }
        }
        "ctx-copy-image-src" => {
            if let Some(src) = target.src {
                let _ = app.clipboard().write_text(src);
            }
        }
        "ctx-open-image" => {
            if let Some(src) = target.src {
                if let Ok(label) = create_tab_webview(app, &src, source_is_private) {
                    let _ = activate_tab(app, &label);
                    emit_tabs_changed(app);
                    emit_active_url(app);
                }
            }
        }
        "ctx-save-image" => {
            if let Some(src) = target.src {
                let app = app.clone();
                std::thread::spawn(move || save_image_as(&app, &src));
            }
        }
        "ctx-copy-image" => {
            if let Some(src) = target.src {
                let app = app.clone();
                std::thread::spawn(move || copy_image_to_clipboard(&app, &src));
            }
        }
        "ctx-copy-selection" => {
            if let Some(text) = target.selection_text {
                let _ = app.clipboard().write_text(text);
            }
        }
        "ctx-cut-selection" => {
            // Same as Copy, then remove the selected text from the page.
            // execCommand('insertText', false, '') replaces whatever's
            // currently selected with nothing, which is exactly a cut's
            // second half - and unlike execCommand('delete'), 'insertText'
            // is the same primitive ctx-paste below already relies on
            // working (see that comment for why it's the reliable one to
            // build on), so this stays consistent with it rather than
            // leaning on a second, less predictable execCommand variant.
            if let Some(text) = target.selection_text {
                let _ = app.clipboard().write_text(text);
            }
            if let Ok(w) = active_webview(app) {
                let _ = w.eval("document.execCommand('insertText', false, '')");
            }
        }
        "ctx-paste" => {
            // Reads the OS clipboard from Rust (which has real OS-level
            // access, no permission prompt involved) and inserts it via
            // execCommand('insertText', ...) rather than trying to make
            // the page's own JS call navigator.clipboard.readText() or
            // document.execCommand('paste') - both are blocked for
            // ordinary web content in Chromium-based engines (WebView2
            // included) without an explicit clipboard-read permission
            // grant, which content tabs never request. insertText simply
            // simulates typing at the current cursor position instead,
            // which needs no such permission and respects the page's own
            // undo stack the way a real paste would.
            if let Ok(text) = app.clipboard().read_text() {
                if let Ok(w) = active_webview(app) {
                    let script = format!(
                        "document.execCommand('insertText', false, {});",
                        serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".to_string())
                    );
                    let _ = w.eval(&script);
                }
            }
        }
        "ctx-select-all" => {
            if let Ok(w) = active_webview(app) {
                let _ = w.eval("document.execCommand('selectAll')");
            }
        }
        "ctx-back" => {
            if let Ok(w) = active_webview(app) {
                let _ = w.eval("history.back()");
            }
        }
        "ctx-forward" => {
            if let Ok(w) = active_webview(app) {
                let _ = w.eval("history.forward()");
            }
        }
        "ctx-reload" => {
            if let Ok(w) = active_webview(app) {
                let _ = w.eval("location.reload()");
            }
        }
        _ if id.starts_with("ctx-fill-card:") => {
            let label = id.trim_start_matches("ctx-fill-card:").to_string();
            if let Err(e) = fill_card_into_webview(app, &target.source_label, &label) {
                eprintln!("[kite] ctx-fill-card failed: {e}");
            }
        }
        _ if id.starts_with("ctx-fill-address:") => {
            let label = id.trim_start_matches("ctx-fill-address:").to_string();
            if let Err(e) = fill_address_into_webview(app, &target.source_label, &label) {
                eprintln!("[kite] ctx-fill-address failed: {e}");
            }
        }
        _ => {}
    }
}

// Decrypts the chosen saved card and writes it into whatever field was
// actually right-clicked (see build_card_autofill_script for how the
// script relocates that field) - targets source_label specifically
// (the exact tab the right-click happened in) rather than "whichever tab
// is active", same reasoning vault_autofill gives for doing the same
// with tab_label.
fn fill_card_into_webview(app: &tauri::AppHandle, source_label: &str, label: &str) -> Result<(), String> {
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_card_index(&file, &key, label).ok_or_else(|| "Card not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    let card = match parse_vault_record(&bytes) {
        Some(VaultRecordPlaintext::Card(c)) => c,
        _ => return Err("Card not found.".to_string()),
    };
    drop(vst);

    let target = app.get_webview(source_label).ok_or_else(|| "Tab not found.".to_string())?;
    let script = build_card_autofill_script(&card);
    target.eval(&script).map_err(|e| e.to_string())
}

fn fill_address_into_webview(app: &tauri::AppHandle, source_label: &str, label: &str) -> Result<(), String> {
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_address_index(&file, &key, label).ok_or_else(|| "Address not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    let address = match parse_vault_record(&bytes) {
        Some(VaultRecordPlaintext::Address(a)) => a,
        _ => return Err("Address not found.".to_string()),
    };
    drop(vst);

    let target = app.get_webview(source_label).ok_or_else(|| "Tab not found.".to_string())?;
    let script = build_address_autofill_script(&address);
    target.eval(&script).map_err(|e| e.to_string())
}

// Unlike build_autofill_script (which anchors on the page's one password
// field), a checkout/shipping form has no single unambiguous anchor -
// name, number, expiry and CVV are frequently four separate inputs, or
// even a <select> for the expiry month/year. This anchors on whatever was
// actually right-clicked instead: WebView2 keeps DOM focus on the
// right-clicked element while Kite's native popup menu is open (the same
// assumption ctx-paste already relies on for document.execCommand to
// land in the right place), so document.activeElement is still that
// field by the time this eval runs, even though the click happened in a
// different native surface (the menu) in between.
//
// Field-finding prefers the standardized autocomplete token (cc-name,
// cc-number, etc.) and falls back to sniffing name/id/placeholder text -
// same two-tier approach build_autofill_script uses for the username
// field, since plenty of real checkout forms skip autocomplete tokens
// entirely. This is still heuristic, not exhaustive - an unusual form
// layout can defeat it, same honest limitation as any browser's built-in
// payment autofill.
fn build_card_autofill_script(card: &VaultCardPlaintext) -> String {
    let name_json = serde_json::to_string(&card.cardholder_name).unwrap_or_else(|_| "\"\"".to_string());
    let number_json = serde_json::to_string(&card.card_number).unwrap_or_else(|_| "\"\"".to_string());
    let month_json = serde_json::to_string(&card.expiry_month).unwrap_or_else(|_| "\"\"".to_string());
    let year_json = serde_json::to_string(&card.expiry_year).unwrap_or_else(|_| "\"\"".to_string());
    let cvv_json = serde_json::to_string(&card.cvv).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function() {{
  function setNativeValue(el, value) {{
    const proto =
      el.tagName === 'SELECT' ? window.HTMLSelectElement.prototype :
      el.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype :
      window.HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
    setter.call(el, value);
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }}

  function findField(form, autocompleteTokens, keywordRegex) {{
    const fields = Array.from(form.querySelectorAll('input, select, textarea'));
    for (const token of autocompleteTokens) {{
      const match = fields.find((el) => (el.autocomplete || '').toLowerCase() === token);
      if (match) return match;
    }}
    if (keywordRegex) {{
      return fields.find(
        (el) => keywordRegex.test(el.name || '') || keywordRegex.test(el.id || '') || keywordRegex.test(el.placeholder || '')
      ) || null;
    }}
    return null;
  }}

  const active = document.activeElement;
  const form = (active && active.closest && active.closest('form')) || document;

  const nameField = findField(form, ['cc-name'], /card.*name|cardholder/i);
  const numberField = findField(form, ['cc-number'], /card.*num|cc-?num/i);
  const monthField = findField(form, ['cc-exp-month'], /exp.*month/i);
  const yearField = findField(form, ['cc-exp-year'], /exp.*year/i);
  const combinedExpField = findField(form, ['cc-exp'], /^exp(iry)?$|exp.*date/i);
  const cvvField = findField(form, ['cc-csc'], /cvv|cvc|security.*code/i);

  const name = {name_json};
  const number = {number_json};
  const month = {month_json};
  const year = {year_json};
  const cvv = {cvv_json};
  const yearShort = year.length === 4 ? year.slice(2) : year;

  if (nameField && name) setNativeValue(nameField, name);
  if (numberField && number) setNativeValue(numberField, number);

  if (monthField && month) {{
    setNativeValue(monthField, monthField.tagName === 'SELECT' && !Array.from(monthField.options).some((o) => o.value === month)
      ? String(parseInt(month, 10))
      : month);
  }}
  if (yearField && year) {{
    const opts = yearField.tagName === 'SELECT' ? Array.from(yearField.options).map((o) => o.value) : null;
    setNativeValue(yearField, opts && !opts.includes(year) && opts.includes(yearShort) ? yearShort : year);
  }}
  if (!monthField && !yearField && combinedExpField && month && year) {{
    setNativeValue(combinedExpField, `${{month}}/${{yearShort}}`);
  }}
  if (cvvField && cvv) setNativeValue(cvvField, cvv);
}})();"#
    )
}

fn build_address_autofill_script(address: &VaultAddressPlaintext) -> String {
    let name_json = serde_json::to_string(&address.full_name).unwrap_or_else(|_| "\"\"".to_string());
    let line1_json = serde_json::to_string(&address.address_line1).unwrap_or_else(|_| "\"\"".to_string());
    let line2_json = serde_json::to_string(&address.address_line2).unwrap_or_else(|_| "\"\"".to_string());
    let city_json = serde_json::to_string(&address.city).unwrap_or_else(|_| "\"\"".to_string());
    let state_json = serde_json::to_string(&address.state).unwrap_or_else(|_| "\"\"".to_string());
    let postal_json = serde_json::to_string(&address.postal_code).unwrap_or_else(|_| "\"\"".to_string());
    let country_json = serde_json::to_string(&address.country).unwrap_or_else(|_| "\"\"".to_string());
    let phone_json = serde_json::to_string(&address.phone).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function() {{
  function setNativeValue(el, value) {{
    const proto =
      el.tagName === 'SELECT' ? window.HTMLSelectElement.prototype :
      el.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype :
      window.HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
    setter.call(el, value);
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }}

  function findField(form, autocompleteTokens, keywordRegex) {{
    const fields = Array.from(form.querySelectorAll('input, select, textarea'));
    for (const token of autocompleteTokens) {{
      const match = fields.find((el) => (el.autocomplete || '').toLowerCase() === token);
      if (match) return match;
    }}
    if (keywordRegex) {{
      return fields.find(
        (el) => keywordRegex.test(el.name || '') || keywordRegex.test(el.id || '') || keywordRegex.test(el.placeholder || '')
      ) || null;
    }}
    return null;
  }}

  const active = document.activeElement;
  const form = (active && active.closest && active.closest('form')) || document;

  const nameField = findField(form, ['name'], /full.*name|^name$/i);
  const line1Field = findField(form, ['address-line1'], /address.*(line)?.?1|street/i);
  const line2Field = findField(form, ['address-line2'], /address.*(line)?.?2|apt|suite|unit/i);
  const cityField = findField(form, ['address-level2'], /city|town/i);
  const stateField = findField(form, ['address-level1'], /state|province|region/i);
  const postalField = findField(form, ['postal-code'], /postal|zip/i);
  const countryField = findField(form, ['country', 'country-name'], /country/i);
  const phoneField = findField(form, ['tel'], /phone|tel(ephone)?/i);

  const name = {name_json};
  const line1 = {line1_json};
  const line2 = {line2_json};
  const city = {city_json};
  const state = {state_json};
  const postal = {postal_json};
  const country = {country_json};
  const phone = {phone_json};

  if (nameField && name) setNativeValue(nameField, name);
  if (line1Field && line1) setNativeValue(line1Field, line1);
  if (line2Field && line2) setNativeValue(line2Field, line2);
  if (cityField && city) setNativeValue(cityField, city);
  if (stateField && state) setNativeValue(stateField, state);
  if (postalField && postal) setNativeValue(postalField, postal);
  if (countryField && country) setNativeValue(countryField, country);
  if (phoneField && phone) setNativeValue(phoneField, phone);
}})();"#
    )
}

fn active_webview(app: &tauri::AppHandle) -> Result<tauri::webview::Webview, String> {
    let label = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.active.clone()
    };
    app.get_webview(&label)
        .ok_or_else(|| "active webview not found".to_string())
}

// Fetches the bytes behind an <img> src for Save Image As / Copy Image.
// Handles both real http(s) URLs and inline `data:` URIs (common for
// small/lazy-loaded thumbnails) - the latter never touches the network.
// Returns the content-type too, when known, so the caller can guess a
// sensible file extension. Only base64-encoded data URIs are decoded;
// the rare unencoded form is passed through as raw bytes, which is
// technically wrong (it should be percent-decoded first) but harmless
// here since it's an edge case real sites almost never use.
fn fetch_image_bytes(src: &str) -> Result<(Vec<u8>, Option<String>), String> {
    if let Some(rest) = src.strip_prefix("data:") {
        let comma = rest.find(',').ok_or_else(|| "malformed data URI".to_string())?;
        let meta = &rest[..comma];
        let payload = &rest[comma + 1..];
        let content_type = meta.split(';').next().filter(|s| !s.is_empty()).map(|s| s.to_string());
        let bytes = if meta.contains("base64") {
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .map_err(|e| e.to_string())?
        } else {
            payload.as_bytes().to_vec()
        };
        Ok((bytes, content_type))
    } else {
        let parsed = Url::parse(src).map_err(|e| e.to_string())?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err("unsupported image URL scheme".to_string());
        }
        let resp = reqwest::blocking::get(src).map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("failed to fetch image: HTTP {}", resp.status()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = resp.bytes().map_err(|e| e.to_string())?.to_vec();
        Ok((bytes, content_type))
    }
}

fn extension_for_content_type(ct: &str) -> Option<&'static str> {
    match ct.split(';').next().unwrap_or("").trim() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        _ => None,
    }
}

// Suggested file name for the Save Image As dialog: the URL's own last
// path segment when it looks like a real file name, otherwise a generic
// name using the extension implied by the fetched content-type.
fn suggested_image_file_name(src: &str, content_type: Option<&str>) -> String {
    if !src.starts_with("data:") {
        if let Ok(parsed) = Url::parse(src) {
            if let Some(last) = parsed.path_segments().and_then(|mut s| s.next_back()) {
                if !last.is_empty() && last.contains('.') {
                    return last.to_string();
                }
            }
        }
    }
    let ext = content_type.and_then(extension_for_content_type).unwrap_or("png");
    format!("image.{ext}")
}

// Fetches the right-clicked image and lets the user pick where to save it
// via a native Save dialog, then writes the bytes there directly. This
// isn't a real WebView2-initiated download (see the on_download hook in
// create_tab_webview), so it doesn't go through resolve_download_path,
// but it's still recorded into the same Downloads list afterwards for a
// consistent history. Always called on its own thread (see
// handle_context_menu_event) since both the fetch and the modal dialog
// would otherwise block the main/menu-event thread.
fn save_image_as(app: &tauri::AppHandle, src: &str) {
    use tauri_plugin_dialog::DialogExt;

    let (bytes, content_type) = match fetch_image_bytes(src) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[kite] save image failed to fetch {src}: {e}");
            return;
        }
    };
    let file_name = suggested_image_file_name(src, content_type.as_deref());
    let starting_dir = configured_downloads_dir(app);

    let (tx, rx) = std::sync::mpsc::channel();
    let mut builder = app.dialog().file().set_file_name(&file_name);
    if let Some(dir) = &starting_dir {
        builder = builder.set_directory(dir);
    }
    builder.save_file(move |picked| {
        let _ = tx.send(picked);
    });

    let Ok(picked) = rx.recv() else { return };
    let Some(file_path) = picked else { return }; // user cancelled
    let Ok(path) = file_path.into_path() else { return };

    match fs::write(&path, &bytes) {
        Ok(()) => {
            eprintln!("[kite] image saved: {src} -> {}", path.display());
            record_download(app, src, Some(path.as_path()), true);
        }
        Err(e) => {
            eprintln!("[kite] failed to write saved image to {}: {e}", path.display());
            record_download(app, src, None, false);
        }
    }
}

// Fetches the right-clicked image and decodes it to raw RGBA for the
// system clipboard, so it can be pasted as an actual image somewhere else
// (ctx-copy-image-src already covers copying just the URL as text).
// NOTE: write_image's exact signature is the one thing here I couldn't
// fully confirm without this plugin version's docs open - if this doesn't
// compile, check tauri-plugin-clipboard-manager's ClipboardExt for the
// installed version's method name/signature and adjust this call.
fn copy_image_to_clipboard(app: &tauri::AppHandle, src: &str) {
    let (bytes, _content_type) = match fetch_image_bytes(src) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[kite] copy image failed to fetch {src}: {e}");
            return;
        }
    };
    let decoded = match image::load_from_memory(&bytes) {
        Ok(img) => img.to_rgba8(),
        Err(e) => {
            eprintln!("[kite] copy image failed to decode {src}: {e}");
            return;
        }
    };
    let (width, height) = decoded.dimensions();
    let rgba = decoded.into_raw();
    if let Err(e) = app.clipboard().write_image(&Image::new(&rgba, width, height)) {
        eprintln!("[kite] copy image failed to write to clipboard: {e}");
    }
}

#[derive(Serialize)]
struct TabsSnapshot {
    tabs: Vec<TabInfo>,
    active: String,
}

// Lets main.js pull the current tab list once its own listeners are ready,
// rather than relying solely on the "tabs-changed" push event. Startup
// calls emit_tabs_changed() for the very first tab before the chrome
// webview's own JS has necessarily finished registering its listener -
// Tauri doesn't replay events emitted before a listener exists, so that
// first push can be missed and the tab bar would show nothing until the
// next tabs-changed event (e.g. opening a second tab, which is what made
// this look like "the home tab only appears once you open a new one").
#[tauri::command]
fn get_tabs(webview: tauri::Webview, app: tauri::AppHandle) -> Result<TabsSnapshot, String> {
    require_chrome(&webview)?;
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    Ok(TabsSnapshot {
        tabs: st.tabs.clone(),
        active: st.active.clone(),
    })
}

#[tauri::command]
async fn new_tab(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    url: Option<String>,
    private: Option<bool>,
) -> Result<String, String> {
    require_chrome(&webview)?;
    let private = private.unwrap_or(false);
    let engine = current_search_engine(&app);
    let target = url
        .map(|u| normalize_url(&u, &engine))
        .unwrap_or_else(|| startup_target(&app));
    let label = create_tab_webview(&app, &target, private)?;
    activate_tab(&app, &label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(label)
}

// Lets a content-tab's own injected script (e.g. the keyboard-nav
// extension's "F" hint mode) open a link in a new tab, mirroring what
// ctx-open-link already does for the native right-click menu - but unlike
// that flow, there's no human "pick a menu item" gate here, just a direct
// invoke() call. Per content.json's own warning, ANY script running in a
// content webview - not just Kite's own extensions, since a hostile
// page's own JS shares the same realm under the userscript-style
// injection model - can call this directly. Two things guard against this
// becoming a tab-spam vector the way unthrottled window.open() popups
// historically were:
//   1. Only http(s) hrefs are accepted, blocking javascript:/data: etc.
//      from laundering through create_tab_webview's Url::parse +
//      WebviewUrl::External.
//   2. LinkOpenThrottle rate-limits to one new tab per source webview per
//      LINK_OPEN_RATE_LIMIT_MS, regardless of how many times a page's
//      script calls it.
const LINK_OPEN_RATE_LIMIT_MS: u128 = 500;

struct LinkOpenThrottle(std::collections::HashMap<String, std::time::Instant>);
type SharedLinkOpenThrottle = Mutex<LinkOpenThrottle>;

#[tauri::command]
async fn open_link_in_new_tab(webview: tauri::Webview, app: tauri::AppHandle, href: String) -> Result<(), String> {
    require_content(&webview)?;

    let parsed = Url::parse(&href).map_err(|e| e.to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("only http/https links can be opened".to_string());
    }

    {
        let state = app.state::<SharedLinkOpenThrottle>();
        let mut st = state.lock_recover();
        let now = std::time::Instant::now();
        if let Some(last) = st.0.get(webview.label()) {
            if now.duration_since(*last).as_millis() < LINK_OPEN_RATE_LIMIT_MS {
                return Err("rate limited".to_string());
            }
        }
        st.0.insert(webview.label().to_string(), now);
    }

    let source_is_private = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == webview.label())
            .map(|t| t.is_private)
            .unwrap_or(false)
    };

    let label = create_tab_webview(&app, href.as_str(), source_is_private)?;
    activate_tab(&app, &label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(())
}

// Navigates the *current* tab to Home, in place, rather than opening a new
// one - unlike new_tab, this can't just point the existing webview at
// home.html directly (that'd need its exact resolved URL, which is
// platform-specific - see is_home_asset_url's comment). Instead it builds
// a fresh webview the same tested way new_tab does, then splices its
// TabInfo into the old tab's spot in the list (create_tab_webview always
// appends at the end, which would otherwise jump this tab to the end of
// the tab bar) and closes the old webview - so from the tab bar's
// perspective it looks and behaves like an in-place navigation.
#[tauri::command]
async fn go_home(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;

    let (old_label, is_private, was_muted) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        let tab = st.tabs.iter().find(|t| t.label == st.active);
        (
            st.active.clone(),
            tab.map(|t| t.is_private).unwrap_or(false),
            tab.map(|t| t.muted).unwrap_or(false),
        )
    };
    if old_label.is_empty() {
        return Err("no active tab".to_string());
    }

    let target = startup_target(&app);
    let new_label = create_tab_webview(&app, &target, is_private)?;

    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let old_idx = st.tabs.iter().position(|t| t.label == old_label);
        let new_idx = st.tabs.iter().position(|t| t.label == new_label);
        // new_idx is always the last index (create_tab_webview just
        // pushed it) and old_idx is always earlier, so removing new_idx
        // first never invalidates old_idx.
        if let (Some(old_i), Some(new_i)) = (old_idx, new_idx) {
            let new_tab_info = st.tabs.remove(new_i);
            st.tabs.insert(old_i, new_tab_info);
            st.tabs.remove(old_i + 1);
        }
    }

    if let Some(old_webview) = app.get_webview(&old_label) {
        let _ = old_webview.close();
    }

    if was_muted {
        apply_tab_muted(&app, &new_label, true);
    }

    activate_tab(&app, &new_label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(())
}

// Opens a second copy of a tab right beside the original. It is a fresh
// load of the same address (back/forward history is not copied), and it
// keeps the original's private and muted settings.
#[tauri::command]
async fn duplicate_tab(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<String, String> {
    require_chrome(&webview)?;

    let (url, is_private, muted) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        let tab = st.tabs.iter().find(|t| t.label == label).ok_or("no such tab")?;
        (tab.url.clone(), tab.is_private, tab.muted)
    };

    let new_label = create_tab_webview(&app, &url, is_private)?;
    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        move_tab_after(&mut st.tabs, &new_label, &label);
    }
    if muted {
        apply_tab_muted(&app, &new_label, true);
    }

    activate_tab(&app, &new_label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(new_label)
}

// Moves the tab labelled `label` to sit directly after `after`. Leaves the
// list alone if either one is gone.
fn move_tab_after(tabs: &mut Vec<TabInfo>, label: &str, after: &str) {
    let Some(from) = tabs.iter().position(|t| t.label == label) else {
        return;
    };
    if !tabs.iter().any(|t| t.label == after) {
        return;
    }
    let tab = tabs.remove(from);
    let to = tabs.iter().position(|t| t.label == after).map_or(tabs.len(), |i| i + 1);
    tabs.insert(to, tab);
}

// Records whether a tab is muted and applies it to its webview. A sleeping
// tab has no webview; resume_tab re-applies the flag when it wakes.
fn apply_tab_muted(app: &tauri::AppHandle, label: &str, muted: bool) {
    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        if let Some(tab) = st.tabs.iter_mut().find(|t| t.label == label) {
            tab.muted = muted;
        }
    }
    #[cfg(windows)]
    if let Some(content_webview) = app.get_webview(label) {
        set_webview_muted(&content_webview, muted);
    }
}

#[cfg(windows)]
fn set_webview_muted(webview: &tauri::Webview, muted: bool) {
    let _ = webview.with_webview(move |platform_webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
        use windows::core::Interface;

        let controller = platform_webview.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] set_webview_muted: couldn't get CoreWebView2: {e:?}");
                return;
            }
        };
        let core8: ICoreWebView2_8 = match core.cast() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[kite] set_webview_muted: couldn't get ICoreWebView2_8: {e:?}");
                return;
            }
        };
        if let Err(e) = unsafe { core8.SetIsMuted(muted) } {
            eprintln!("[kite] set_webview_muted failed: {e:?}");
        }
    });
}

#[tauri::command]
fn set_tab_muted(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    label: String,
    muted: bool,
) -> Result<(), String> {
    require_chrome(&webview)?;
    apply_tab_muted(&app, &label, muted);
    emit_tabs_changed(&app);
    Ok(())
}

#[tauri::command]
async fn switch_tab(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<(), String> {
    require_chrome(&webview)?;
    // A suspended tab wakes up transparently on an ordinary click/switch -
    // there's no separate "wake up" step the person has to think about.
    // resume_tab itself no-ops (returning the same label unchanged) if
    // the tab isn't actually suspended, so this is safe to call
    // unconditionally rather than checking first. Critically, activate_tab
    // below targets whatever label resume_tab actually returns, not the
    // one the frontend originally asked for - a real wake-up recreates
    // the webview under a brand new label (see resume_tab's own comment),
    // so activating the original label would target a webview that no
    // longer exists under that name.
    let label = resume_tab(&app, &label)?;
    activate_tab(&app, &label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(())
}

// Backs the tab strip's right-click "Suspend tab" item - destroys the
// tab's content webview (the actual memory win: its whole native render
// process goes away, not just something in Kite's own memory) while
// keeping its TabInfo entry - title, url, favicon, position - exactly as
// it was, so it still looks like an ordinary tab everywhere (tab strip,
// tab search, get_tabs) except that switch_tab has to resume_tab it
// first the moment it's clicked back to life.
#[tauri::command]
fn suspend_tab(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<(), String> {
    require_chrome(&webview)?;

    let (is_active, already_suspended, is_library_tab, tab_exists) = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        (
            st.active == label,
            st.tabs.iter().find(|t| t.label == label).map(|t| t.suspended).unwrap_or(true),
            st.library_tab.as_deref() == Some(label.as_str()),
            st.tabs.iter().any(|t| t.label == label),
        )
    };

    if !tab_exists || already_suspended {
        // Nothing to do - either it's already asleep or it's gone. Not an
        // error: the tab strip re-renders from a fresh get_tabs snapshot
        // on every tabs-changed push, so a menu click racing a tab close
        // elsewhere is a normal, harmless thing to happen here.
        return Ok(());
    }
    if is_active {
        return Err("Can't suspend the tab you're currently viewing.".to_string());
    }
    if is_library_tab {
        // The Library Panel keeps this specific tab's content webview
        // parked (hidden, not destroyed) so it can reappear the instant
        // you switch back to it - see library_tab's own comment on
        // TabState. Suspending would destroy the very webview the panel
        // expects to still be there, so this is refused outright rather
        // than silently breaking that guarantee.
        return Err("Can't suspend a tab while the Library panel is open on it.".to_string());
    }

    // Same cleanup close_tab does, and for the same reason: a pending
    // login capture only makes sense while the page it came from is still
    // actually loaded (see report_login_submit) - destroying this tab's
    // webview leaves nothing for a later "Save password?" prompt to be
    // about, so there's no reason to keep it in memory once suspended.
    {
        let pending_state = app.state::<SharedPendingLogins>();
        pending_state.lock_recover().0.remove(&label);
    }

    if let Some(content_webview) = app.get_webview(&label) {
        let _ = content_webview.close();
    }

    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        if let Some(tab) = st.tabs.iter_mut().find(|t| t.label == label) {
            tab.suspended = true;
        }
    }

    emit_tabs_changed(&app);
    Ok(())
}

#[tauri::command]
async fn close_tab(webview: tauri::Webview, app: tauri::AppHandle, label: String) -> Result<(), String> {
    require_chrome(&webview)?;

    // A pending capture for this tab (see report_login_submit) is only
    // useful while the tab it came from still exists to show a prompt
    // for - drop it now rather than leaving a plaintext password sitting
    // in memory indefinitely for a tab that's gone.
    {
        let pending_state = app.state::<SharedPendingLogins>();
        pending_state.lock_recover().0.remove(&label);
    }

    // Same reasoning, for any permission request(s) this tab took a
    // WebView2 deferral for but never got answered (see
    // PendingPermissionRequest's own doc comment) - closing the tab
    // means there's no longer anyone who could ever answer them, and
    // leaving the entries sitting in the map would leak the raw COM
    // pointers they hold for the rest of the session. Resolves each as a
    // denial (matching the frontend's own Escape/backdrop-dismiss
    // behavior for an unanswered prompt) rather than just discarding the
    // pointers outright, so WebView2's side of the request - and
    // whatever getUserMedia()/Notification.requestPermission() promise
    // the page itself is still waiting on - doesn't hang forever either;
    // the tab's about to be destroyed anyway, so this is mostly about
    // leaving WebView2's own bookkeeping in a clean state, not about
    // anything the person will see.
    //
    // Dispatched via spawn_blocking, detached, rather than called
    // directly: resolve_permission_prompt_windows does a blocking
    // std::sync::mpsc::Receiver::recv() while it hops onto the WebView2
    // UI thread via with_webview - safe for resolve_permission_prompt
    // itself only because that command is deliberately NOT async fn, so
    // Tauri runs it on its own blocking-command thread pool. close_tab IS
    // async fn, so calling that blocking function directly here would
    // block whatever tokio worker thread happens to be running this
    // task - spawn_blocking moves it onto a proper blocking-pool thread
    // instead, and this is fire-and-forget (not .await-ed) since
    // close_tab has no reason to wait around for cleanup of a tab it's
    // already committed to destroying.
    #[cfg(windows)]
    {
        let ids_to_resolve: Vec<u64> = {
            let state = app.state::<SharedPendingPermissionRequests>();
            let st = state.lock_recover();
            st.map
                .iter()
                .filter(|(_, req)| req.tab_label == label)
                .map(|(id, _)| *id)
                .collect()
        };
        if !ids_to_resolve.is_empty() {
            eprintln!(
                "[kite] close_tab: resolving {} stranded permission request(s) for {label} as deny",
                ids_to_resolve.len()
            );
            if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
                let app_for_cleanup = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    for id in ids_to_resolve {
                        let _ = resolve_permission_prompt_windows(
                            chrome.clone(),
                            app_for_cleanup.clone(),
                            id,
                            "deny".to_string(),
                            false,
                        );
                    }
                });
            }
        }
    }

    let (was_active, remaining_empty, next_active, closed_the_library_tab) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let idx = st.tabs.iter().position(|t| t.label == label);
        if let Some(i) = idx {
            // Same reasoning as history keeping the home page out - it's
            // not a real site, so "reopen closed tab" reopening it isn't
            // useful. Crashed tabs still get pushed: their stored url is
            // whatever real page crashed, which is exactly what reopening
            // should restore.
            let closed_url = st.tabs[i].url.clone();
            let closed_was_private = st.tabs[i].is_private;
            // Same reasoning as the home-page exclusion, plus: a private
            // tab's whole point is that closing it forgets it - "reopen
            // closed tab" bringing it back (as a private OR a regular
            // tab) would defeat that, so it's simply never pushed here.
            if closed_url != HOME_URL && !closed_was_private {
                st.closed_tabs.push(closed_url);
                let len = st.closed_tabs.len();
                if len > CLOSED_TABS_LIMIT {
                    let excess = len - CLOSED_TABS_LIMIT;
                    st.closed_tabs.drain(0..excess);
                }
            }
            st.tabs.remove(i);
        }
        // The tab being closed might be the one the Library Panel is
        // currently parked on (see library_tab on TabState) - if so,
        // there's nothing left to return to, so this needs to be a real
        // close, not just leaving it parked on a tab that no longer
        // exists.
        let closed_the_library_tab = st.library_tab.as_deref() == Some(label.as_str());
        if closed_the_library_tab {
            st.library_tab = None;
        }
        let was_active = st.active == label;
        let remaining_empty = st.tabs.is_empty();
        let next = if was_active && !remaining_empty {
            let new_idx = idx.unwrap_or(0).min(st.tabs.len() - 1);
            Some(st.tabs[new_idx].label.clone())
        } else if !was_active {
            Some(st.active.clone())
        } else {
            None
        };
        (was_active, remaining_empty, next, closed_the_library_tab)
    };

    // Mirrors hide_library's own event - the tab's gone, so if the
    // frontend's "open"/"library-mode" CSS was still sitting there from
    // being parked, it needs to be told to drop it. Harmless/no-op if the
    // library was never opened this session.
    if closed_the_library_tab {
        let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "library-closed", ());
    }

    if let Some(webview) = app.get_webview(&label) {
        let _ = webview.close();
    }

    if remaining_empty {
        let new_label = create_tab_webview(&app, HOME_URL, false)?;
        activate_tab(&app, &new_label)?;
        emit_tabs_changed(&app);
        emit_active_url(&app);
    } else if let Some(next_label) = next_active {
        if was_active {
            activate_tab(&app, &next_label)?;
        }
        emit_tabs_changed(&app);
        emit_active_url(&app);
    }

    Ok(())
}

// Ctrl+Shift+T - reopens the most recently closed tab (see close_tab's
// closed_tabs push). Only the URL is restored, not scroll position, zoom,
// or anything else about the page's prior state - same scope as any other
// browser's "reopen closed tab" for a single level of undo (no history of
// several reopens deep beyond what's still in the stack).
#[tauri::command]
async fn reopen_closed_tab(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let url = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        st.closed_tabs.pop()
    };
    let Some(url) = url else {
        return Ok(());
    };
    let label = create_tab_webview(&app, &url, false)?;
    activate_tab(&app, &label)?;
    emit_tabs_changed(&app);
    emit_active_url(&app);
    Ok(())
}

// Backs Ctrl+1-8 (literal tab position, 0-based here) and Ctrl+9 (always
// the last tab, per the Chrome/Firefox convention - see the shortcut
// handler in main() for why that one's `index: None`) - a position past
// the end of the tab strip (e.g. Ctrl+8 with only 3 tabs open) is simply a
// no-op rather than an error, same as those browsers.
#[tauri::command]
async fn activate_tab_at(webview: tauri::Webview, app: tauri::AppHandle, index: Option<usize>) -> Result<(), String> {
    require_chrome(&webview)?;
    let label = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        match index {
            Some(i) => st.tabs.get(i).map(|t| t.label.clone()),
            None => st.tabs.last().map(|t| t.label.clone()),
        }
    };
    if let Some(label) = label {
        activate_tab(&app, &label)?;
        emit_tabs_changed(&app);
        emit_active_url(&app);
    }
    Ok(())
}

// Backs Ctrl+Tab / Ctrl+Shift+Tab - cycles to the next/previous tab in
// strip order, wrapping around at either end.
#[tauri::command]
async fn cycle_active_tab(webview: tauri::Webview, app: tauri::AppHandle, forward: bool) -> Result<(), String> {
    require_chrome(&webview)?;
    let label = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        if st.tabs.is_empty() {
            None
        } else {
            let current = st.tabs.iter().position(|t| t.label == st.active).unwrap_or(0);
            let len = st.tabs.len();
            let next = if forward {
                (current + 1) % len
            } else {
                (current + len - 1) % len
            };
            Some(st.tabs[next].label.clone())
        }
    };
    if let Some(label) = label {
        activate_tab(&app, &label)?;
        emit_tabs_changed(&app);
        emit_active_url(&app);
    }
    Ok(())
}

fn show_library_impl(app: tauri::AppHandle) -> Result<(), String> {
    let (win_w, win_h, active) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        // Pins the library to whichever tab is active right now - if it
        // was previously pinned to some other tab, that tab silently goes
        // back to being a normal tab (there's only one library instance).
        st.library_tab = Some(st.active.clone());
        (st.window_size.0, st.window_size.1, st.active.clone())
    };
    if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
        chrome
            .set_size(LogicalSize::new(win_w, win_h))
            .map_err(|e| e.to_string())?;
    }
    if let Some(active_webview) = app.get_webview(&active) {
        let _ = active_webview.set_position(hidden_position());
    }
    Ok(())
}

#[tauri::command]
fn show_library(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    show_library_impl(app)
}

#[tauri::command]
fn hide_library(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (win_w, win_h, active, other_open) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        // A real close (the "Back to browsing" button, or Esc) - unlike
        // just switching tabs away from it, this actually forgets the
        // pin, so returning to this tab later shows its own page again,
        // not the library.
        st.library_tab = None;
        // Don't shrink chrome (or unpark the active tab) out from under
        // tab search or the permission prompt if either is still open -
        // same guard hide_tab_search already has for the library, now
        // symmetric. Whichever overlay is actually still showing is
        // responsible for shrinking chrome back down itself, once it closes.
        let other_open = st.tab_search_open || st.permission_prompt_open;
        (st.window_size.0, st.window_size.1, st.active.clone(), other_open)
    };
    if !other_open {
        restore_normal_layout(&app, win_w, win_h, &active)?;
    }
    // The address bar was showing a kite:// page while the library was
    // open; put the active tab's real URL back now that it's visible again
    // (or will be, once whatever else is holding chrome open finishes).
    emit_active_url(&app);
    Ok(())
}

// Tab search (Ctrl+K) needs the exact same "chrome webview temporarily
// fills the whole window, active tab's content webview parks off-screen
// underneath it" treatment as the library panel above - the overlay is
// plain HTML/CSS living inside the chrome webview's own document, so it
// can only ever be as big as that webview currently is. Deliberately
// simpler than show_library_impl/hide_library though: no library_tab-
// style pinning, since this overlay isn't meant to persist per tab - it's
// opened, used for a few keystrokes, and closed, always by the frontend
// itself (Enter/Escape/backdrop-click/close button), never re-shown
// automatically by switching tabs the way a parked library view is.
#[tauri::command]
fn show_tab_search(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (win_w, win_h, active) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        st.tab_search_open = true;
        (st.window_size.0, st.window_size.1, st.active.clone())
    };
    if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
        chrome
            .set_size(LogicalSize::new(win_w, win_h))
            .map_err(|e| e.to_string())?;
    }
    if let Some(active_webview) = app.get_webview(&active) {
        let _ = active_webview.set_position(hidden_position());
    }
    Ok(())
}

#[tauri::command]
fn hide_tab_search(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (win_w, win_h, active) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        // Don't clobber the library panel's or permission prompt's own
        // full-window takeover if either is actually open right now -
        // only shrink chrome back down when tab search was the thing
        // holding it open. This matters for the Ctrl+K-while-library-is-
        // open path: the frontend already calls hide_library (not this)
        // to close the library first in that case, but this guard keeps
        // these features from ever fighting over chrome's size if that
        // ordering assumption ever breaks.
        st.tab_search_open = false;
        let other_open = st.library_tab.as_deref() == Some(st.active.as_str())
            || st.permission_prompt_open;
        (st.window_size.0, st.window_size.1, if other_open { None } else { Some(st.active.clone()) })
    };
    if active.is_none() {
        return Ok(());
    }
    let active = active.unwrap();
    restore_normal_layout(&app, win_w, win_h, &active)?;
    Ok(())
}

// Stage 2 of the custom permission-prompt work (see PendingPermissionRequest's
// own doc comment further down this file for why this exists at all - in
// short, WebView2's own permission bar can't be repositioned or restyled).
// Same "chrome webview temporarily fills the whole window, active tab's
// content webview parks off-screen underneath it" treatment as the library
// panel and tab search above, for the same reason: the prompt is plain
// HTML/CSS living inside chrome's own document, which normally only covers
// the thin toolbar strip. Deliberately shaped just like show_tab_search/
// hide_tab_search (plain bool, not pinned to any tab) rather than
// show_library_impl/hide_library's per-tab pinning - a permission prompt
// belongs to whichever request triggered it, not to "the tab that's
// currently active," and the frontend's own queue (main.js) is what decides
// when to call hide_permission_prompt (once nothing's left to show), not
// tab-switching.
#[tauri::command]
fn show_permission_prompt(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (win_w, win_h, active) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        st.permission_prompt_open = true;
        (st.window_size.0, st.window_size.1, st.active.clone())
    };
    if let Some(chrome) = app.get_webview(MAIN_WEBVIEW_LABEL) {
        chrome
            .set_size(LogicalSize::new(win_w, win_h))
            .map_err(|e| e.to_string())?;
    }
    if let Some(active_webview) = app.get_webview(&active) {
        let _ = active_webview.set_position(hidden_position());
    }
    Ok(())
}

#[tauri::command]
fn hide_permission_prompt(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let (win_w, win_h, active) = {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        // Same "don't clobber whichever other overlay is still open"
        // guard as hide_library/hide_tab_search above.
        st.permission_prompt_open = false;
        let other_open = st.tab_search_open || st.library_tab.as_deref() == Some(st.active.as_str());
        (st.window_size.0, st.window_size.1, if other_open { None } else { Some(st.active.clone()) })
    };
    if active.is_none() {
        return Ok(());
    }
    let active = active.unwrap();
    restore_normal_layout(&app, win_w, win_h, &active)?;
    Ok(())
}

// kite://history and kite://bookmarks aren't real navigable URLs - there's
// nothing for a content webview to load - so navigate() intercepts them
// before they'd otherwise get treated as a search query, and routes to
// the same library panel the toolbar button opens.
fn open_internal_page(app: &tauri::AppHandle, page: &str) -> Result<(), String> {
    let view = match page.trim_end_matches('/') {
        "history" => "history",
        "bookmarks" => "bookmarks",
        "downloads" => "downloads",
        "settings" => "settings",
        "passwords" => "passwords",
        "extensions" => "extensions",
        other => return Err(format!("unknown internal page: kite://{other}")),
    };
    show_library_impl(app.clone())?;
    {
        let state = app.state::<SharedTabState>();
        state.lock_recover().library_view = view.to_string();
    }
    let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "open-library-view", view);
    let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "url-changed", format!("kite://{view}"));
    Ok(())
}

#[tauri::command]
fn navigate(webview: tauri::Webview, app: tauri::AppHandle, url: String) -> Result<(), String> {
    require_chrome(&webview)?;
    let trimmed = url.trim();
    if let Some(page) = trimmed.strip_prefix("kite://") {
        return open_internal_page(&app, page);
    }
    let target = normalize_url(&url, &current_search_engine(&app));
    let active = active_webview(&app)?;
    active
        .navigate(Url::parse(&target).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn go_back(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    active_webview(&app)?
        .eval("history.back()")
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn go_forward(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    active_webview(&app)?
        .eval("history.forward()")
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn reload(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    active_webview(&app)?
        .eval("location.reload()")
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn toggle_find_in_page(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    active_webview(&app)?
        .eval(FIND_IN_PAGE_SCRIPT)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn report_context_menu(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    target_type: String,
    href: Option<String>,
    src: Option<String>,
    selection_text: Option<String>,
    x: f64,
    y: f64,
) -> Result<(), String> {
    require_content(&webview)?;

    // Untrusted input: capabilities/content.json grants this command to
    // any http(s) origin (not just context_menu.js), since content tabs
    // load arbitrary remote sites by design. A malicious page's own JS
    // could call this directly with fabricated values, so target_type is
    // checked against a fixed set rather than trusted as-is, and href/src
    // are only ever used as opaque navigation targets / clipboard text -
    // never executed or path-concatenated.
    let target_type = match target_type.as_str() {
        "link" | "image" | "selection" | "editable" => target_type,
        _ => "page".to_string(),
    };

    {
        let state = app.state::<SharedContextMenu>();
        let mut st = state.lock_recover();
        *st = Some(ContextMenuTarget {
            href: href.clone(),
            src: src.clone(),
            selection_text: selection_text.clone(),
            source_label: webview.label().to_string(),
        });
    }

    let menu = build_context_menu(
        &app,
        &target_type,
        href.is_some(),
        src.is_some(),
        selection_text.is_some(),
    )?;

    let window = app.get_window("main").ok_or("main window missing")?;
    // x/y are relative to the content webview's own viewport; popup_menu_at
    // wants window-relative coordinates, so add the content webview's
    // fixed offset (it always sits at visible_position() while active) -
    // both x and y now, since "left" mode's offset isn't purely vertical
    // the way "top" mode's is.
    let (tab_bar_position, sidebar_width) = tab_bar_layout(&app);
    let content_offset = visible_position(&tab_bar_position, sidebar_width);
    let popup_position =
        Position::Logical(LogicalPosition::new(x + content_offset.x, y + content_offset.y));
    window
        .popup_menu_at(&menu, popup_position)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn report_content_click(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_content(&webview)?;
    // Lets chrome-side floating UI (currently just the new-tab right-click
    // menu, see newTabMenuEl in main.js) close itself on a click anywhere
    // in the actual page - chrome's own click-away listener only ever sees
    // clicks inside its own webview (toolbar, tab bar, library panel),
    // since content-* tabs are entirely separate native child webviews
    // that never bubble anything into chrome's DOM. No payload needed:
    // this is just a "something was clicked in content" signal, not a
    // description of what.
    let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "content-clicked", ());
    Ok(())
}

// Guesses a MIME type from the icon URL's extension, for the (common)
// case where the fetch response has no usable Content-Type header - most
// often plain .ico files served by static hosts with no content-type
// configured at all. "image/x-icon" is the safe fallback since a bare
// favicon.ico is the single most common case.
fn guess_favicon_mime(icon_url: &str) -> &'static str {
    let lower = icon_url.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        "image/x-icon"
    }
}

fn build_favicon_data_url(bytes: &[u8], content_type: Option<&str>, icon_url: &str) -> String {
    let mime = content_type
        .map(|ct| ct.split(';').next().unwrap_or(ct).trim().to_string())
        .filter(|ct| ct.starts_with("image/"))
        .unwrap_or_else(|| guess_favicon_mime(icon_url).to_string());
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime};base64,{encoded}")
}

// Bumps a tab's blocked_count and pushes the change to the UI, same
// "tab may already be gone" guard as apply_favicon_to_tab - a blocked
// request's callback can arrive after the tab's been closed or navigated
// away. Nothing here is persisted to disk (unlike favicons/history) -
// blocked_count is a live per-page counter, not something that should
// survive a restart.
fn increment_blocked_count(app: &tauri::AppHandle, label: &str) {
    let state = app.state::<SharedTabState>();
    let found = {
        let mut st = state.lock_recover();
        match st.tabs.iter_mut().find(|t| t.label == label) {
            Some(tab) => {
                tab.blocked_count += 1;
                true
            }
            None => false,
        }
    };
    if found {
        emit_tabs_changed(app);
    }
}

// Sets a tab's favicon and pushes the change to the UI, but only if the
// tab is still around - it may have been closed, or navigated somewhere
// else entirely, by the time a background fetch (see report_favicon)
// completes. Also records it in PersistedData.favicons (page URL -> data
// URL) so bookmarks/history keep their icons across restarts - same
// save_persisted_data pattern as add_bookmark/record_history: mutate
// inside a scoped lock, then save once that lock's dropped (calling it
// while still held would deadlock on SharedAppData's own mutex).
fn apply_favicon_to_tab(app: &tauri::AppHandle, label: &str, data_url: &str) {
    let state = app.state::<SharedTabState>();
    let (found, persist_url) = {
        let mut st = state.lock_recover();
        match st.tabs.iter_mut().find(|t| t.label == label) {
            Some(tab) => {
                tab.favicon = Some(data_url.to_string());
                // Still shown live in the tab either way - just never
                // written to disk for a private tab.
                let persist_url = if tab.is_private { None } else { Some(tab.url.clone()) };
                (true, persist_url)
            }
            None => (false, None),
        }
    };
    if !found {
        return;
    }
    if let Some(page_url) = persist_url {
        let app_state = app.state::<SharedAppData>();
        let mut st = app_state.lock_recover();
        st.data.favicons.insert(page_url, data_url.to_string());
        drop(st);
        save_persisted_data(app);
    }
    emit_tabs_changed(app);
}

// Caps how large a "favicon" we'll accept - real favicons are a few KB;
// this just guards against a misbehaving or hostile site handing back
// something large under that URL.
const MAX_FAVICON_BYTES: usize = 512 * 1024;

#[tauri::command]
fn report_favicon(webview: tauri::Webview, app: tauri::AppHandle, href: String) -> Result<(), String> {
    require_content(&webview)?;

    // Untrusted input, same caveat as report_context_menu - favicon.js
    // reports this, but a malicious remote page's own JS could call this
    // command directly too, so it's parsed and scheme-checked rather than
    // trusted outright.
    let Ok(parsed) = Url::parse(&href) else {
        return Ok(());
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Ok(());
    }
    let icon_url = parsed.to_string();
    let label = webview.label().to_string();

    // Skip Kite's own internal pages (home/crashed) - favicon.js's
    // /favicon.ico fallback fires for them too (there's a dev server
    // behind kite://home locally), but they're not real sites and the UI
    // has no use for an icon on them.
    let should_process = {
        let state = app.state::<SharedTabState>();
        let st = state.lock_recover();
        st.tabs
            .iter()
            .find(|t| t.label == label)
            .map(|t| t.url != HOME_URL && !t.crashed)
            .unwrap_or(false)
    };
    if !should_process {
        return Ok(());
    }

    // Already fetched this exact icon URL before (e.g. every page on the
    // same site sharing one favicon) - apply straight from cache, no
    // network round-trip needed.
    let cached = {
        let state = app.state::<SharedFaviconCache>();
        let cache = state.lock_recover();
        cache.0.get(&icon_url).cloned()
    };
    if let Some(data_url) = cached {
        apply_favicon_to_tab(&app, &label, &data_url);
        return Ok(());
    }

    // Fetch on its own thread, same reasoning as save_image_as: this runs
    // on report_content's invoke_handler thread, and a blocking network
    // call there would stall other commands until it finishes.
    let app_for_fetch = app.clone();
    std::thread::spawn(move || {
        let (bytes, content_type) = match fetch_image_bytes(&icon_url) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[kite] favicon fetch failed for {icon_url}: {e}");
                return;
            }
        };
        if bytes.is_empty() || bytes.len() > MAX_FAVICON_BYTES {
            eprintln!(
                "[kite] favicon fetch skipped for {icon_url}: unexpected size ({} bytes)",
                bytes.len()
            );
            return;
        }
        let data_url = build_favicon_data_url(&bytes, content_type.as_deref(), &icon_url);
        {
            let state = app_for_fetch.state::<SharedFaviconCache>();
            let mut cache = state.lock_recover();
            cache.0.insert(icon_url.clone(), data_url.clone());
        }
        apply_favicon_to_tab(&app_for_fetch, &label, &data_url);
    });

    Ok(())
}

// Shared by report_login_submit and report_login_form_present - both
// receive a `host` from content-tab JS that has to be treated as
// untrusted (capabilities/content.json grants their commands to the
// page's own origin too, not just password_capture.js - a malicious
// page could call either directly with a fabricated host). Cross-checks
// against the tab's own current URL (set by a real on_navigation event,
// never from anything the page handed us) and skips private/crashed
// tabs, mirroring history/downloads/favicons - see TabInfo::is_private's
// own comment. Returns the tab's real host only when everything lines
// up; None means "silently ignore this report".
fn eligible_tab_host(app: &tauri::AppHandle, label: &str) -> Option<String> {
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    let tab = st.tabs.iter().find(|t| t.label == label)?;
    if tab.is_private || tab.crashed {
        return None;
    }
    Url::parse(&tab.url).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase()))
}

// Called by password_capture.js.new(){...} - see that script's DOMContentLoaded
// listener - whenever a page loads with what looks like a login form.
// Rust decides whether there's anything worth offering: only if the
// vault's unlocked (autofill never prompts to unlock the way saving
// does - filling in a password is a more sensitive action than saving
// one, so this stays a no-op rather than a prompt on a locked vault) and
// only if a saved entry actually exists for this host.
#[tauri::command]
fn report_login_form_present(webview: tauri::Webview, app: tauri::AppHandle, host: String) -> Result<(), String> {
    require_content(&webview)?;

    let host = host.trim().to_lowercase();
    if host.is_empty() {
        return Ok(());
    }
    let label = webview.label().to_string();
    let Some(tab_host) = eligible_tab_host(&app, &label) else {
        return Ok(());
    };
    if tab_host != host {
        return Ok(());
    }

    let usernames = {
        let vault_state = app.state::<SharedVaultState>();
        let vst = vault_state.lock_recover();
        let Some(key) = vst.key else {
            return Ok(());
        };
        let Some(file) = load_vault_file(&vst.file_path) else {
            return Ok(());
        };
        let mut usernames: Vec<String> = file
            .entries
            .iter()
            .filter_map(|e| {
                vault_decrypt(&key, &e.nonce, &e.ciphertext)
                    .ok()
                    .and_then(|bytes| parse_vault_record(&bytes))
                    .and_then(|rec| match rec {
                        VaultRecordPlaintext::Login(p) => Some(p),
                        _ => None,
                    })
                    .filter(|p| p.host.eq_ignore_ascii_case(&host))
                    .map(|p| p.username)
            })
            .collect();
        usernames.sort();
        usernames.dedup();
        usernames
    };
    if usernames.is_empty() {
        return Ok(());
    }

    let _ = app.emit_to(
        MAIN_WEBVIEW_LABEL,
        "autofill-available",
        AutofillAvailablePayload {
            tab_label: label,
            host,
            usernames,
        },
    );
    Ok(())
}

// Backs the autofill prompt's "Fill" button - decrypts the chosen saved
// entry and writes both fields into the page via a one-shot eval'd
// script, targeting tab_label directly (not just "whichever tab is
// active" the way ctx-back/ctx-forward do) since the person could in
// principle switch tabs between the prompt appearing and clicking Fill.
// Doesn't submit the form - filling is already an explicit action (the
// Fill click); submitting on top of that would be a second one the
// person didn't ask for.
#[tauri::command]
fn vault_autofill(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    tab_label: String,
    host: String,
    username: String,
) -> Result<(), String> {
    require_chrome(&webview)?;

    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let key = vst.key.ok_or_else(|| "Vault is locked.".to_string())?;
    let file = load_vault_file(&vst.file_path).ok_or_else(|| "Vault file missing.".to_string())?;
    let idx = find_vault_entry_index(&file, &key, &host, &username).ok_or_else(|| "Login not found.".to_string())?;
    let bytes = vault_decrypt(&key, &file.entries[idx].nonce, &file.entries[idx].ciphertext)?;
    let plaintext: VaultEntryPlaintext = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    drop(vst);

    let target = app.get_webview(&tab_label).ok_or_else(|| "Tab not found.".to_string())?;
    let script = build_autofill_script(&plaintext.username, &plaintext.password);
    target.eval(&script).map_err(|e| e.to_string())
}

// Sets a value the same way a real keystroke would, rather than just
// `el.value = ...` - plain assignment doesn't fire the events a
// framework's controlled-input state relies on, so a React/Vue-backed
// login form would visually show the filled value but the framework's
// own state (and therefore what actually gets submitted) would still be
// empty. Going through the native property setter and then dispatching
// a real 'input' event is the standard workaround: it makes the
// assignment indistinguishable from typing as far as the framework's
// change-detection is concerned.
fn build_autofill_script(username: &str, password: &str) -> String {
    let username_json = serde_json::to_string(username).unwrap_or_else(|_| "\"\"".to_string());
    let password_json = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(function() {{
  function setNativeValue(el, value) {{
    const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
    setter.call(el, value);
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }}

  const passwordField = document.querySelector('input[type="password"]');
  if (!passwordField) return;

  const form = passwordField.closest('form') || document;
  const candidates = Array.from(
    form.querySelectorAll(
      'input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not([type=submit]):not([type=button])'
    )
  ).filter((el) => el !== passwordField && el.type !== 'password');
  let usernameField = candidates.find((el) => el.autocomplete === 'username');
  if (!usernameField) {{
    const before = candidates.filter(
      (el) => el.compareDocumentPosition(passwordField) & Node.DOCUMENT_POSITION_FOLLOWING
    );
    usernameField = before.length ? before[before.length - 1] : candidates[0];
  }}

  const username = {username_json};
  const password = {password_json};
  if (usernameField && username) setNativeValue(usernameField, username);
  setNativeValue(passwordField, password);
}})();"#
    )
}


// Called by password_capture.js on every detected login-form submit -
// see that script's own comment for what it does and doesn't catch.
// Nothing is saved to the vault here; this just records the candidate
// credentials in memory (SharedPendingLogins) for a later phase's
// save-password prompt to read and decide on. The password never gets
// logged, returned to any webview, or written to disk by this command.
#[tauri::command]
fn report_login_submit(
    webview: tauri::Webview,
    app: tauri::AppHandle,
    host: String,
    username: String,
    password: String,
) -> Result<(), String> {
    require_content(&webview)?;

    let host = host.trim().to_lowercase();
    if host.is_empty() || password.is_empty() {
        return Ok(());
    }
    let label = webview.label().to_string();

    let Some(tab_host) = eligible_tab_host(&app, &label) else {
        return Ok(());
    };
    if tab_host != host {
        return Ok(());
    }

    // If the vault's unlocked and these exact credentials are already
    // saved for this host, there's nothing for a save prompt to offer -
    // this is what stops the same login from re-prompting on every
    // single visit once it's been saved once. If the vault's locked,
    // this can't be checked (nothing to decrypt against), so it falls
    // through to prompting as normal - better an occasional redundant
    // prompt than silently missing a real password change.
    if login_already_saved(&app, &host, &username, &password) {
        return Ok(());
    }

    eprintln!(
        "[kite] login capture on tab {label} ({host}): username={:?}, password=<{} chars>",
        username,
        password.len()
    );

    let state = app.state::<SharedPendingLogins>();
    let mut pending = state.lock_recover();
    pending.0.insert(
        label.clone(),
        PendingLoginCapture {
            host: host.clone(),
            username: username.clone(),
            password,
        },
    );
    drop(pending);

    let _ = app.emit_to(
        MAIN_WEBVIEW_LABEL,
        "login-capture-available",
        LoginCapturePayload {
            tab_label: label,
            host,
            username,
        },
    );

    Ok(())
}

// Shared by report_login_submit's re-prompt suppression above. Returns
// false (rather than erroring) whenever it can't actually check - locked
// vault, no vault yet, or a decrypt failure on some entry - since "can't
// tell" should fall back to prompting, not to silently skipping a save.
fn login_already_saved(app: &tauri::AppHandle, host: &str, username: &str, password: &str) -> bool {
    let vault_state = app.state::<SharedVaultState>();
    let vst = vault_state.lock_recover();
    let Some(key) = vst.key else {
        return false;
    };
    let Some(file) = load_vault_file(&vst.file_path) else {
        return false;
    };
    file.entries.iter().any(|e| {
        vault_decrypt(&key, &e.nonce, &e.ciphertext)
            .ok()
            .and_then(|bytes| parse_vault_record(&bytes))
            .is_some_and(|rec| matches!(
                rec,
                VaultRecordPlaintext::Login(existing)
                    if existing.host.eq_ignore_ascii_case(host)
                        && existing.username == username
                        && existing.password == password
            ))
    })
}


// rather than a fixed +/-10% multiply, so repeated zooming lands on the
// same "nice" percentages a person would expect (100%, 125%, 150%...).
const ZOOM_LEVELS: [f64; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

fn closest_zoom_index(zoom: f64) -> usize {
    ZOOM_LEVELS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - zoom).abs().partial_cmp(&(*b - zoom).abs()).unwrap())
        .map(|(i, _)| i)
        .unwrap_or(7) // index of 1.0, if the list is ever somehow empty
}

fn active_tab_zoom(app: &tauri::AppHandle) -> Result<f64, String> {
    let state = app.state::<SharedTabState>();
    let st = state.lock_recover();
    Ok(st
        .tabs
        .iter()
        .find(|t| t.label == st.active)
        .map(|t| t.zoom)
        .unwrap_or(1.0))
}

fn set_active_zoom(app: &tauri::AppHandle, zoom: f64) -> Result<(), String> {
    {
        let state = app.state::<SharedTabState>();
        let mut st = state.lock_recover();
        let active = st.active.clone();
        if let Some(tab) = st.tabs.iter_mut().find(|t| t.label == active) {
            tab.zoom = zoom;
        }
    }
    active_webview(app)?
        .set_zoom(zoom)
        .map_err(|e| e.to_string())?;
    emit_zoom_changed(app);
    Ok(())
}

#[tauri::command]
fn zoom_in(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let idx = closest_zoom_index(active_tab_zoom(&app)?);
    let next = ZOOM_LEVELS[(idx + 1).min(ZOOM_LEVELS.len() - 1)];
    set_active_zoom(&app, next)
}

#[tauri::command]
fn zoom_out(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    let idx = closest_zoom_index(active_tab_zoom(&app)?);
    let next = ZOOM_LEVELS[idx.saturating_sub(1)];
    set_active_zoom(&app, next)
}

#[tauri::command]
fn zoom_reset(webview: tauri::Webview, app: tauri::AppHandle) -> Result<(), String> {
    require_chrome(&webview)?;
    set_active_zoom(&app, 1.0)
}

fn main() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() != ShortcutState::Pressed {
                        return;
                    }

                    // These are OS-level hotkeys, registered so they still
                    // reach us even when a page's own content webview (not
                    // our chrome) has keyboard focus. Without this focus
                    // check they'd also fire while some other application
                    // is in the foreground, which isn't what a browser
                    // shortcut should do.
                    let focused = app_is_foreground();
                    if !focused {
                        return;
                    }

                    let action = if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyT) {
                        Some("new_tab")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyW) {
                        Some("close_tab")
                    } else if *shortcut
                        == Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyT)
                    {
                        Some("reopen_closed_tab")
                    } else if *shortcut
                        == Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyN)
                    {
                        Some("new_private_tab")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyL) {
                        Some("focus_address")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyD) {
                        Some("toggle_bookmark")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyH) {
                        Some("open_history")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyK) {
                        Some("toggle_tab_search")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyF) {
                        Some("find_in_page")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Equal) {
                        Some("zoom_in")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Minus) {
                        Some("zoom_out")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit0) {
                        Some("zoom_reset")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit1) {
                        Some("switch_tab_1")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit2) {
                        Some("switch_tab_2")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit3) {
                        Some("switch_tab_3")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit4) {
                        Some("switch_tab_4")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit5) {
                        Some("switch_tab_5")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit6) {
                        Some("switch_tab_6")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit7) {
                        Some("switch_tab_7")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit8) {
                        Some("switch_tab_8")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Digit9) {
                        // Matches Chrome/Firefox convention: Ctrl+9 always
                        // jumps to the LAST tab, not literally "tab 9" -
                        // Ctrl+1-8 are the only ones that mean a literal
                        // position.
                        Some("switch_tab_last")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::Tab) {
                        Some("switch_tab_next")
                    } else if *shortcut
                        == Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Tab)
                    {
                        Some("switch_tab_prev")
                    // Browser-convention navigation shortcuts - Alt+Left/
                    // Right for back/forward and Alt+Home for home page
                    // match Firefox's defaults (Chrome has no default
                    // keybinding for these at all, so there's no existing
                    // convention to clash with there); Ctrl+R for reload
                    // matches both.
                    } else if *shortcut == Shortcut::new(Some(Modifiers::ALT), Code::ArrowLeft) {
                        Some("go_back")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::ALT), Code::ArrowRight) {
                        Some("go_forward")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::CONTROL), Code::KeyR) {
                        Some("reload")
                    } else if *shortcut == Shortcut::new(Some(Modifiers::ALT), Code::Home) {
                        Some("go_home")
                    } else {
                        None
                    };

                    if let Some(action) = action {
                        let _ = app.emit_to(MAIN_WEBVIEW_LABEL, "shortcut", action);
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_clipboard_manager::init())
        // The opener plugin's default init script swallows every left-click on
        // a target="_blank" link (and Ctrl/Shift-clicks): it calls
        // preventDefault() and then asks the *plugin* to open the URL in the
        // system browser - a call that is denied for web pages (no opener
        // permission is granted to content webviews) and whose failure is never
        // reported. Net effect before this was switched off: such links did
        // nothing at all, and WebView2 never got to raise the new-window
        // request that handle_new_window_request turns into a Kite tab. We
        // only use the plugin's Rust side (reveal_item_in_dir etc.), so the
        // click script stays off.
        .plugin(tauri_plugin_opener::Builder::new().open_js_links_on_click(false).build())
        .plugin(tauri_plugin_dialog::init())
        .manage(Mutex::new(TabState {
            tabs: Vec::new(),
            active: String::new(),
            next_id: 0,
            window_size: (1200.0, 800.0),
            library_tab: None,
            library_view: "history".to_string(),
            tab_search_open: false,
            permission_prompt_open: false,
            closed_tabs: Vec::new(),
        }))
        .manage(Mutex::new(None::<ContextMenuTarget>) as SharedContextMenu)
        .manage(Mutex::new(FaviconCache(std::collections::HashMap::new())) as SharedFaviconCache)
        .manage(Mutex::new(PendingLogins(std::collections::HashMap::new())) as SharedPendingLogins)
        .manage(Mutex::new(LinkOpenThrottle(std::collections::HashMap::new())) as SharedLinkOpenThrottle)
        .invoke_handler(tauri::generate_handler![
            navigate,
            go_back,
            go_forward,
            reload,
            new_tab,
            open_link_in_new_tab,
            switch_tab,
            suspend_tab,
            duplicate_tab,
            set_tab_muted,
            suggest_addresses,
            set_suggestions_bottom,
            close_tab,
            reopen_closed_tab,
            activate_tab_at,
            cycle_active_tab,
            get_history,
            clear_history,
            remove_history_entry,
            get_bookmarks,
            list_bookmark_sources,
            import_browser_bookmarks,
            import_bookmarks_file,
            get_downloads,
            open_download,
            show_download_in_folder,
            clear_downloads,
            remove_download_entry,
            add_bookmark,
            remove_bookmark,
            get_settings,
            get_blocklist_status,
            set_search_engine,
            set_homepage,
            set_content_blocking,
            set_tab_bar_position,
            set_sidebar_width,
            preview_sidebar_width,
            toggle_site_allowlist,
            get_site_permissions,
            set_site_permission,
            remove_site_permissions,
            resolve_permission_prompt,
            refresh_blocklist,
            choose_downloads_dir,
            sync_choose_folder,
            sync_status,
            sync_now,
            get_tabs,
            go_home,
            show_library,
            hide_library,
            show_tab_search,
            hide_tab_search,
            show_permission_prompt,
            hide_permission_prompt,
            toggle_find_in_page,
            report_context_menu,
            report_content_click,
            report_favicon,
            report_login_submit,
            report_login_form_present,
            zoom_in,
            zoom_out,
            zoom_reset,
            vault_status,
            vault_create,
            vault_unlock,
            vault_lock,
            vault_save_login,
            vault_unlock_and_save_login,
            vault_autofill,
            vault_dismiss_login,
            vault_list_logins,
            vault_reveal_login,
            vault_copy_login_password,
            vault_delete_login,
            vault_save_card,
            vault_save_address,
            vault_list_cards,
            vault_list_addresses,
            vault_reveal_card,
            vault_reveal_address,
            vault_delete_card,
            vault_delete_address,
            list_extensions,
            set_extension_enabled,
            reload_extensions,
            open_extensions_folder,
            scan_importable_extensions,
            pick_extension_source,
            import_extensions,
            get_fdm_status,
            set_fdm_enabled,
            choose_fdm_path,
            set_fdm_args,
            send_test_link_to_fdm
        ])
        .setup(|app| {
            install_panic_hook(&app.handle());

            let width = 1200.0;
            let height = 800.0;

            // Load (or initialize) persisted history/bookmarks before anything
            // else touches SharedAppData.
            let data_path = app_data_path(&app.handle())?;
            let persisted = load_persisted_data(&data_path);
            app.manage(Mutex::new(AppData {
                data: persisted,
                file_path: data_path,
            }) as SharedAppData);

            // Extensions - on first run only, seed app-data's extensions
            // dir from what's bundled as resources (see
            // seed_bundled_extensions's own comment for why it's
            // one-way/first-run-only). Must run before load_extensions
            // below, which is what actually reads app-data and populates
            // SharedExtensions from whatever's on disk there.
            seed_bundled_extensions(&app.handle());

            // Extensions - scans the extensions directory once at startup
            // (see load_extensions's own comment); reload_extensions
            // re-runs this on demand from kite://extensions. Must come
            // after SharedAppData is managed above (load_extensions reads
            // the persisted disabled-ids list) and before the first
            // create_tab_webview call below (it reads SharedExtensions).
            let loaded_extensions = load_extensions(&app.handle());
            app.manage(Mutex::new(loaded_extensions) as SharedExtensions);

            // Password vault - separate file, separate lock (see the
            // "password vault" module comment above SharedAppData for
            // why). Starts locked (key: None) every launch, regardless
            // of whether kite_passwords.json exists yet - vault_status
            // tells the UI which of "no vault" / "locked" / "unlocked" to
            // show, and vault_create/vault_unlock are what ever populate
            // `key`.
            let passwords_path = vault_file_path(&app.handle())?;
            app.manage(Mutex::new(VaultRuntime {
                file_path: passwords_path,
                key: None,
            }) as SharedVaultState);

            // Permission requests taken as a deferral by watch_for_
            // permission_requests, awaiting a decision from the (future)
            // custom prompt UI - see PendingPermissionRequest's own doc
            // comment. Only meaningful on Windows (WebView2 deferrals),
            // same reasoning as this file's other #[cfg(windows)]-gated
            // pieces of state.
            #[cfg(windows)]
            app.manage(Mutex::new(PendingPermissionRequests::default()) as SharedPendingPermissionRequests);

            // Before any tab exists to possibly trigger a blocked-host
            // check, seed BLOCKLIST from a previously-refreshed on-disk
            // copy if one exists - see load_initial_blocklist.
            load_initial_blocklist(&app.handle());

            let window = WindowBuilder::new(app, "main")
                .title("Kite")
                .inner_size(width, height)
                .min_inner_size(480.0, 360.0)
                .build()?;

            // NOTE: CONTROL here targets Windows/Linux. If Kite ever ships
            // on macOS, these should switch to Modifiers::SUPER (Cmd) for
            // that platform - CmdOrCtrl-style cross-platform shortcut
            // helpers aren't part of this plugin's API, so it'd need a
            // #[cfg(target_os = "macos")] split.
            for shortcut in [
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyT),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyW),
                Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyT),
                Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyN),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyL),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyD),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyH),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyK),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyF),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Equal),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Minus),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit0),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit1),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit2),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit3),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit4),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit5),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit6),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit7),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit8),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Digit9),
                Shortcut::new(Some(Modifiers::CONTROL), Code::Tab),
                Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Tab),
                Shortcut::new(Some(Modifiers::ALT), Code::ArrowLeft),
                Shortcut::new(Some(Modifiers::ALT), Code::ArrowRight),
                Shortcut::new(Some(Modifiers::CONTROL), Code::KeyR),
                Shortcut::new(Some(Modifiers::ALT), Code::Home),
            ] {
                match app.global_shortcut().register(shortcut) {
                    Ok(()) => {}
                    Err(e) => eprintln!("[kite] failed to register shortcut {:?}: {e}", shortcut),
                }
            }

            let (initial_tab_bar_position, _initial_sidebar_width) = tab_bar_layout(&app.handle());
            window.add_child(
                WebviewBuilder::new(MAIN_WEBVIEW_LABEL, WebviewUrl::App("index.html".into())),
                LogicalPosition::new(0.0, 0.0),
                chrome_normal_size(width, height, &initial_tab_bar_position),
            )?;

            // Dispatches whichever item the user picked from the context
            // menu built in report_context_menu. NOTE: event.id's exact
            // form (field vs. method, i.e. `event.id.as_ref()` vs.
            // `event.id().as_ref()`) is the one thing here I couldn't
            // fully pin down against this Tauri version - if this line
            // is the compile error, try the other form.
            let app_handle_menu = app.handle().clone();
            window.on_menu_event(move |_window, event| {
                handle_context_menu_event(&app_handle_menu, event.id.as_ref());
            });

            let app_handle = app.handle().clone();
            let (initial_urls, initial_active_index) = initial_session_tabs(&app_handle);
            let mut restored_labels = Vec::with_capacity(initial_urls.len());
            for url in &initial_urls {
                match create_tab_webview(&app_handle, url, false) {
                    Ok(label) => restored_labels.push(label),
                    Err(e) => eprintln!("[kite] failed to restore tab for {url}: {e}"),
                }
            }
            // If every restored tab failed (e.g. a saved URL no longer
            // parses), fall back to a single Home tab rather than leaving
            // the browser with zero tabs and nothing to activate below.
            if restored_labels.is_empty() {
                restored_labels.push(create_tab_webview(&app_handle, HOME_URL, false)?);
            }
            let active_label = restored_labels
                .get(initial_active_index)
                .cloned()
                .unwrap_or_else(|| restored_labels[0].clone());
            activate_tab(&app_handle, &active_label)?;
            emit_tabs_changed(&app_handle);
            emit_active_url(&app_handle);

            // Window and tabs are already up at this point, so this can't
            // delay first paint - it only ever spawns a background thread
            // (if the list is actually stale) and returns immediately.
            maybe_auto_refresh_blocklist_on_startup(&app_handle);

            let window_clone = window.clone();
            let app_handle_resize = app.handle().clone();
            // Shared by both WindowEvent::Resized and WindowEvent::Focused
            // below - see the Focused arm's own comment for why a second
            // trigger is needed at all, on top of Resized.
            let sync_layout_to_window = {
                let app_handle_resize = app_handle_resize.clone();
                move |logical: LogicalSize<f64>| {
                    let state = app_handle_resize.state::<SharedTabState>();
                    let (active_label, lib_open) = {
                        let mut st = state.lock_recover();
                        st.window_size = (logical.width, logical.height);
                        // Tab search and the permission prompt get the same
                        // full-window chrome treatment as the library panel
                        // for this sync - all three mean "the active tab's
                        // content webview is parked and chrome covers the
                        // whole window right now", so a live window resize
                        // needs to keep chrome full-size (not shrink to
                        // CHROME_HEIGHT) in any of those cases.
                        let lib_open = st.library_tab.as_deref() == Some(st.active.as_str())
                            || st.tab_search_open
                            || st.permission_prompt_open;
                        (st.active.clone(), lib_open)
                    };

                    let (position, sidebar_width) = tab_bar_layout(&app_handle_resize);

                    if let Some(chrome) = app_handle_resize.get_webview(MAIN_WEBVIEW_LABEL) {
                        let chrome_size = if lib_open {
                            LogicalSize::new(logical.width, logical.height)
                        } else {
                            chrome_normal_size(logical.width, logical.height, &position)
                        };
                        let _ = chrome.set_size(chrome_size);
                    }

                    if !lib_open {
                        if let Some(active) = app_handle_resize.get_webview(&active_label) {
                            let _ = active.set_size(content_size(
                                logical.width,
                                logical.height,
                                &position,
                                sidebar_width,
                            ));
                        }
                    }
                }
            };

            window.on_window_event(move |event| match event {
                tauri::WindowEvent::Resized(phys_size) => {
                    if let Ok(factor) = window_clone.scale_factor() {
                        sync_layout_to_window(phys_size.to_logical::<f64>(factor));
                    }
                }
                // Resized doesn't reliably fire on Windows for every
                // minimize -> maximize/restore transition (a known class
                // of Tauri/tao issue on Windows - e.g. tauri-apps/tauri#7664,
                // "minimize triggers onResized while maximize does not"),
                // and that gap seems to be what's behind the home-page
                // content getting stuck at a stale size after the window's
                // sat idle and is then maximized or restored (see Francis's
                // report). Focused(true), on the other hand, is a genuine
                // top-level-window activation and fires reliably for
                // exactly those transitions (unlike the child-webview-click
                // case noted elsewhere in this file, which is a different,
                // narrower gap) - re-querying and reapplying the actual
                // current window size here is a cheap, idempotent safety
                // net that self-heals regardless of whether Resized fired
                // correctly for a given transition.
                tauri::WindowEvent::Focused(true) => {
                    if let (Ok(phys_size), Ok(factor)) =
                        (window_clone.inner_size(), window_clone.scale_factor())
                    {
                        sync_layout_to_window(phys_size.to_logical::<f64>(factor));
                    }
                }
                _ => {}
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Kite");
}

#[cfg(test)]
mod tab_order_tests {
    use super::*;

    fn tabs(labels: &[&str]) -> Vec<TabInfo> {
        labels
            .iter()
            .map(|l| TabInfo {
                label: l.to_string(),
                title: String::new(),
                url: String::new(),
                zoom: 1.0,
                crashed: false,
                favicon: None,
                is_private: false,
                blocked_count: 0,
                site_allowlisted: false,
                suspended: false,
                muted: false,
            })
            .collect()
    }

    fn order(t: &[TabInfo]) -> Vec<&str> {
        t.iter().map(|t| t.label.as_str()).collect()
    }

    #[test]
    fn duplicate_lands_beside_the_original() {
        let mut t = tabs(&["a", "b", "c", "copy"]);
        move_tab_after(&mut t, "copy", "a");
        assert_eq!(order(&t), ["a", "copy", "b", "c"]);
    }

    #[test]
    fn missing_original_leaves_the_order_alone() {
        let mut t = tabs(&["a", "copy"]);
        move_tab_after(&mut t, "copy", "gone");
        assert_eq!(order(&t), ["a", "copy"]);
    }
}
