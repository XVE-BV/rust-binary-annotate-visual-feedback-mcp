//! annotate: an MCP server (stdio) that opens a Chromium browser window with an
//! overlay. The user drags a rectangle (or clicks an element) and types a
//! prompt; Claude Code reads the annotations, with a WebP crop, over MCP, can
//! talk back per pin, and can inspect, screenshot, highlight and resize the
//! page to check its work. Code changes in the project reload the page live.
//! stdout carries JSON-RPC only, so all diagnostics go to stderr.
//!
//! Storage: annotations in `<project>/.annotate/` (the directory Claude Code
//! starts the server in, or $ANNOTATE_DIR); the browser profile, with its
//! logins, is shared across projects in the user's local data directory.

mod model;
mod skills;
mod snapshot;
mod store;
mod watch;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chromiumoxide::{
    Page,
    browser::{Browser, BrowserConfig},
    cdp::browser_protocol::{
        emulation::{ClearDeviceMetricsOverrideParams, SetDeviceMetricsOverrideParams},
        network::SetCookieParams,
        page::{
            AddScriptToEvaluateOnNewDocumentParams, CaptureScreenshotFormat, EventLoadEventFired,
            EventNavigatedWithinDocument, Viewport,
        },
        target::{CloseTargetParams, GetTargetsParams},
    },
    cdp::js_protocol::runtime::{
        AddBindingParams, EvaluateParams, EventBindingCalled, EventExecutionContextCreated,
        EventExecutionContextsCleared, ExecutionContextId,
    },
    handler::Handler,
    page::ScreenshotParams,
};
use futures::StreamExt;
use model::{Annotation, Message, Payload, Rect, page_key, where_from};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetSkillRequestParams, GetSkillResult, Implementation, ListResourcesResult,
        ListSkillsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
        ReadResourceResult, ResourceContents, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::Deserialize;
use serde_json::{Value, json};
use store::{Claim, Owner, now_millis};
use tokio::sync::{Mutex, Notify};

const OVERLAY_JS: &str = include_str!("overlay.js");
/// Isolated script world: the page's own JS can't see or break the overlay.
const WORLD: &str = "annotate";
const BINDING: &str = "__annotate";
/// Sent to the opened site so it can add source hints (see the WordPress mu-plugin).
const COOKIE: &str = "annotate";
/// The guide to working pins (skills/feedback-loop-skill): tools wait until
/// the session has read it.
const GUIDE: &str = "skill://feedback-loop-skill/SKILL.md";
/// Re-requests the stylesheets whose file name is in `names` and returns the
/// names it found, so CSS changes show without a reload.
const CSS_SWAP_JS: &str = "(names) => { const v = Date.now(), found = []; for (const l of document.querySelectorAll('link[rel=\"stylesheet\"]')) { const u = new URL(l.href, location.href); const name = decodeURIComponent(u.pathname.split('/').pop()); if (!names.includes(name)) continue; u.searchParams.set('annotate-v', v); l.href = u.href; found.push(name); } return found; }";

struct Session {
    browser: Browser,
    page: Page,
    /// Which launch this is: tasks of an older window stop when it changes.
    generation: u64,
    /// Dropping it stops live reload.
    _watcher: Option<notify::RecommendedWatcher>,
    /// Held for as long as this session has the window, so that no other
    /// session takes it over meanwhile (see `own_window`).
    _window: std::fs::File,
}

#[derive(Clone)]
struct Annotate {
    session: Arc<Mutex<Option<Session>>>,
    /// Project folder: watched for live reload.
    root: PathBuf,
    /// Annotation JSON and WebP files, shared with other sessions (see store.rs).
    store: PathBuf,
    /// Browser profile (logins), shared by every project.
    profile: PathBuf,
    /// Wakes wait_for_annotation when a new annotation or reply arrives in this
    /// process; changes by other sessions are found by looking every second.
    arrived: Arc<Notify>,
    /// Live reload on code changes (the ⟳ button / live_reload tool).
    live: Arc<AtomicBool>,
    /// Counts browser launches, see Session::generation.
    launches: Arc<AtomicU64>,
    /// The overlay's isolated world in the window's top frame: the server talks
    /// to the overlay only there, so the page's own scripts can't read the
    /// prompts, threads and screenshots, or forge pins.
    overlay: Arc<Mutex<Option<ExecutionContextId>>>,
    /// This server process: claims belong to a session.
    process: u32,
    /// Name on this session's claims, unless the agent gives its own.
    agent: String,
    /// How many of a pin's messages each agent of this session has been given,
    /// by pin id and agent name: a later pickup brings only what came after.
    given: Arc<std::sync::Mutex<HashMap<(String, String), usize>>>,
    /// Whether this session has read the guide. Until then every tool but
    /// `guide` refuses, so no agent works pins without knowing the loop.
    guided: Arc<AtomicBool>,
    /// Why live reload can't be on: the file watcher did not start.
    unwatched: Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct OpenPageArgs {
    /// Page to open, e.g. https://wordpress-site.test/
    url: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WaitArgs {
    /// Seconds to wait before giving up (default 120, max 600)
    timeout_secs: Option<u64>,
    /// Your name on the pins you take, e.g. "frontend" (default: agent-<process id>)
    agent: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListArgs {
    /// "open" (default), "doing", "waiting", "done", "approved" or "all"
    status: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct IdArgs {
    /// Annotation id, e.g. a-1764590000123
    id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ResolveArgs {
    /// Annotation id
    id: String,
    /// What was changed, shown to the user in the pin's thread
    note: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ReplyArgs {
    /// Annotation id
    id: String,
    /// Shown to the user in the pin's thread
    message: String,
    /// True when you need an answer: the pin turns purple until the user replies
    question: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ClearArgs {
    /// Only annotations on this page
    url: Option<String>,
    /// Only annotations with this status: "open", "doing", "waiting", "done" or "approved"
    status: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct LinkArgs {
    /// Annotation id
    id: String,
    /// The other annotation's id
    other: String,
    /// "conflicts" (they can't both be done as asked), "duplicates", "depends_on" (do the other one first), "related", or "none" to remove the link
    relation: String,
    /// Why, shown to the user in both pins' panels
    note: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SelectorArgs {
    /// CSS selector, e.g. from an annotation
    selector: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ScreenshotArgs {
    /// Only this element (CSS selector); without it, the visible page
    selector: Option<String>,
    /// The whole page instead of the visible part (ignored with a selector)
    full_page: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct HighlightArgs {
    /// CSS selector of the element to point out
    selector: String,
    /// Short message shown next to it
    message: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ViewportArgs {
    /// "mobile" (390x844), "tablet" (820x1180) or "desktop" (the window's own size)
    preset: Option<String>,
    /// Custom width in CSS pixels (with height, instead of a preset)
    width: Option<i64>,
    /// Custom height in CSS pixels
    height: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct LiveArgs {
    /// true to reload the page on code changes, false to stop; omit to just see the setting
    on: Option<bool>,
}

/// Screenshot scale that keeps the longest side of the output under WebP's
/// 16383 px limit (a tall element or page at a high pixel ratio).
fn fit_scale(width: f64, height: f64, device_pixel_ratio: f64) -> f64 {
    (16_000.0 / (width.max(height) * device_pixel_ratio.max(1.0))).min(1.0)
}

const SAME_TREES: &str = " The project's git trees before and after your change are the same, so the change was outside what git tracks here (a nested repository, an ignored path, the database). Revert it from your note in messages. Then call resolve_annotation again.";

const PRUNED: &str = " Git no longer has the snapshots of this work: they were in no commit, and its garbage collection removed them. So there is no diff to reverse: revert the change by hand, from your notes in messages.";

/// How to undo a pin from its stretches of work: one diff each, newest first.
fn undo_route(work: &[model::Work], alongside: &[&str]) -> String {
    let stretches: Vec<&model::Work> = work.iter().filter(|w| w.before != w.after).collect();
    if stretches.is_empty() {
        return SAME_TREES.to_string();
    }
    let diffs: Vec<String> = stretches
        .iter()
        .rev()
        .map(|w| format!("`git diff {} {} | git apply -R --check`", w.before, w.after))
        .collect();
    if !alongside.is_empty() {
        return format!(
            " Other pins were being worked on in the same time window ({}), so these diffs may contain that work too: don't reverse them as a whole. Review each (the same commands without `| git apply -R --check`) and revert only this pin's lines by hand, newest first: {}. Undo any database changes you made too. Then call resolve_annotation again.",
            alongside.join(", "),
            diffs.join(", then ")
        );
    }
    format!(
        " Your change is in {} stretch{} of work on this pin, each the difference between two git trees; whatever changed in the project between those stretches is in none of them. From the project root, newest first: {}. Run each without --check once its check passes. If a check fails, later work touched the same lines: revert those by hand and keep the later work. Undo any database changes you made too. Then call resolve_annotation again.",
        stretches.len(),
        if stretches.len() == 1 { "" } else { "es" },
        diffs.join(", then ")
    )
}

fn internal(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

/// A failed read or change of an annotation, for the caller. An id that names
/// no pin is the caller's to fix; anything else went wrong in the store.
fn store_error(id: &str, e: std::io::Error) -> ErrorData {
    use std::io::ErrorKind::{InvalidInput, NotFound};
    if matches!(e.kind(), NotFound | InvalidInput) {
        ErrorData::invalid_params(format!("no annotation {id}"), None)
    } else {
        internal(format!("annotation {id}: {e}"))
    }
}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

/// Where the browsers annotate can drive are installed, preferred first. All
/// are Chromium: the window is driven over the Chrome DevTools Protocol.
fn browser_candidates() -> Vec<PathBuf> {
    let bases: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .collect();
    // One browser in every folder before the next browser: Chrome installed
    // for one user only still comes before Edge.
    let windows = |path: &str| -> Vec<PathBuf> { bases.iter().map(|b| b.join(path)).collect() };
    let mut candidates = windows(r"Google\Chrome\Application\chrome.exe");
    candidates.extend(windows(r"Microsoft\Edge\Application\msedge.exe"));
    candidates.extend(
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/microsoft-edge",
        ]
        .map(PathBuf::from),
    );
    // For people who have neither Chrome nor Edge.
    candidates.extend(windows(r"Chromium\Application\chrome.exe"));
    candidates.extend(windows(
        r"BraveSoftware\Brave-Browser\Application\brave.exe",
    ));
    candidates.extend(
        [
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/usr/bin/brave-browser",
        ]
        .map(PathBuf::from),
    );
    candidates
}

/// A browser annotate isn't tested with, by how it was found. It has to prove
/// that it runs on annotate's profile before any tab is touched.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Untested {
    /// $ANNOTATE_BROWSER names it.
    Named,
    /// The system's default browser, tried when none of the others is installed.
    Default,
}

impl Untested {
    /// What the user can do when this browser can't be used.
    fn advice(self) -> String {
        match self {
            Untested::Named => {
                "Tell the user to unset ANNOTATE_BROWSER or to name another browser.".into()
            }
            Untested::Default => format!(
                "It is the system's default browser, tried because Chrome, Edge, Chromium and Brave are not installed. Tell the user and let them choose: install one of those ({}), or set ANNOTATE_BROWSER to the executable of another Chromium-based browser.",
                install_hint()
            ),
        }
    }
}

/// How to get a browser annotate is tested with, for the messages that ask
/// for one. annotate downloads none itself: the system's package manager
/// installs one and keeps it current, and Claude can run it after a yes.
fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "`brew install --cask google-chrome`; you can run that for them once they say yes"
    } else if cfg!(windows) {
        "`winget install Google.Chrome`; you can run that for them once they say yes"
    } else {
        "the chromium or google-chrome package of their distribution"
    }
}

/// The browsers annotate launches when one of them is the system's default
/// browser, by the start of the executable's name: other builds of Chrome,
/// Chromium, Edge and Brave (a beta, a snap, an unusual folder), Vivaldi and
/// Opera. A list of what drives like Chrome, not of what doesn't: launching a
/// browser that turns out not to be Chromium (Firefox, Safari, Orion, GNOME
/// Web, a flatpak wrapper) opens a window annotate can neither drive nor
/// close. Two that are Chromium are left out: Arc opens the user's own
/// profile whatever --user-data-dir says, and Dia shows only its sign-in on
/// a new profile, with no page to look at or to screenshot. Any browser can
/// still be named in ANNOTATE_BROWSER.
const DRIVABLE: [&str; 10] = [
    "chrome",
    "google chrome",
    "google-chrome",
    "chromium",
    "msedge",
    "microsoft edge",
    "microsoft-edge",
    "brave",
    "vivaldi",
    "opera",
];

fn can_be_driven(exe: &std::path::Path) -> bool {
    let name = exe
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    DRIVABLE.iter().any(|known| name.starts_with(known))
}

/// The browser to launch, and whether it is one annotate isn't tested with.
/// `wanted` is $ANNOTATE_BROWSER: a browser the user names is used or is an
/// error, never passed over for another one. `default` looks up the system's
/// default browser, and is asked only when none of `candidates` is installed:
/// those are tested, and a profile opened by a different browser than the one
/// that made it can lose its logins, so an installed browser keeps its place.
fn pick_browser(
    wanted: Option<PathBuf>,
    candidates: Vec<PathBuf>,
    default: impl FnOnce() -> Option<PathBuf>,
) -> Result<(PathBuf, Option<Untested>), String> {
    if let Some(exe) = wanted {
        return if exe.exists() {
            Ok((exe, Some(Untested::Named)))
        } else {
            Err(format!(
                "ANNOTATE_BROWSER is set to {}, which doesn't exist. It must be the executable of a Chromium-based browser (on macOS the file inside the app, like /Applications/Chromium.app/Contents/MacOS/Chromium). Tell the user.",
                exe.display()
            ))
        };
    }
    if let Some(exe) = candidates.into_iter().find(|p| p.exists()) {
        return Ok((exe, None));
    }
    if let Some(exe) = default().filter(|exe| exe.exists() && can_be_driven(exe)) {
        return Ok((exe, Some(Untested::Default)));
    }
    Err(format!(
        "No browser found that annotate can drive: it looks for Chrome, Edge, Chromium and Brave, then uses the system's default browser when that is another build of one of them, Vivaldi or Opera. Tell the user and let them choose: install one ({}), or set the ANNOTATE_BROWSER environment variable to the executable of another Chromium-based browser they have and restart Claude Code (other browsers are untested and may not open a window of their own). Then call open_page again.",
        install_hint()
    ))
}

fn browser_executable() -> Result<(PathBuf, Option<Untested>), String> {
    let mut candidates = browser_candidates();
    // On the PATH, or where the Windows registry says Chrome is.
    candidates.extend(chromiumoxide::detection::default_executable(Default::default()).ok());
    pick_browser(
        std::env::var_os("ANNOTATE_BROWSER").map(PathBuf::from),
        candidates,
        default_browser,
    )
}

/// `browser_executable`, off the threads that serve tool calls: looking up
/// the default browser can run a command.
async fn find_browser() -> Result<(PathBuf, Option<Untested>), String> {
    tokio::task::spawn_blocking(browser_executable)
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

/// The browser the system opens https links with. On Windows the user's
/// choice names a class, and the class has the command that opens a link.
#[cfg(windows)]
fn default_browser() -> Option<PathBuf> {
    use windows_registry::{CLASSES_ROOT, CURRENT_USER};
    let class = CURRENT_USER
        .open(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice")
        .and_then(|key| key.get_string("ProgId"))
        .ok()?;
    let command = CLASSES_ROOT
        .open(format!(r"{class}\shell\open\command"))
        .and_then(|key| key.get_string(""))
        .ok()?;
    command_executable(&command)
}

/// The executable in a Windows open command, such as
/// `"C:\Program Files\Google\Chrome\Application\chrome.exe" --single-argument %1`.
#[cfg(windows)]
fn command_executable(command: &str) -> Option<PathBuf> {
    let command = command.trim();
    let exe = match command.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        // Not quoted: the path runs up to its .exe, spaces included.
        None => &command[..command.to_ascii_lowercase().find(".exe")? + 4],
    };
    Some(PathBuf::from(exe))
}

/// What a lookup command prints, if it answers within three seconds: a tool
/// call must not hang on one that doesn't (no desktop session, a question
/// for permission). The answers are a line long, so the pipe never fills.
#[cfg(unix)]
fn answer(command: &mut std::process::Command) -> Option<String> {
    use std::{io::Read, process::Stdio, time::Instant};
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let until = Instant::now() + Duration::from_secs(3);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut printed = String::new();
    child.stdout.take()?.read_to_string(&mut printed).ok()?;
    Some(printed)
}

/// The browser the system opens https links with. On macOS LaunchServices
/// knows the app, and the app's bundle names its executable; JavaScript for
/// Automation reaches both.
#[cfg(target_os = "macos")]
fn default_browser() -> Option<PathBuf> {
    const SCRIPT: &str = r#"ObjC.import("AppKit"); $.NSBundle.bundleWithURL($.NSWorkspace.sharedWorkspace.URLForApplicationToOpenURL($.NSURL.URLWithString("https://example.com"))).executablePath.js"#;
    let path =
        answer(std::process::Command::new("osascript").args(["-l", "JavaScript", "-e", SCRIPT]))?;
    Some(PathBuf::from(path.trim())).filter(|exe| exe.is_absolute())
}

/// The browser the system opens https links with. On Linux xdg-settings names
/// a desktop entry, such as vivaldi-stable.desktop, whose Exec line names the
/// program.
#[cfg(all(unix, not(target_os = "macos")))]
fn default_browser() -> Option<PathBuf> {
    let entry =
        answer(std::process::Command::new("xdg-settings").args(["get", "default-web-browser"]))?;
    let shared =
        std::env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let file = dirs::data_dir()
        .into_iter()
        .chain(std::env::split_paths(&shared))
        .map(|dir| dir.join("applications").join(entry.trim()))
        .find(|file| file.is_file())?;
    let program = desktop_executable(&std::fs::read_to_string(file).ok()?)?;
    if program.is_absolute() {
        return Some(program);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&program))
        .find(|exe| exe.is_file())
}

/// The program in a desktop entry's first Exec line, such as
/// `Exec=/usr/bin/vivaldi-stable %U` or, for a snap,
/// `Exec=env BAMF_DESKTOP_FILE_HINT=… /snap/bin/chromium %U`.
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_executable(entry: &str) -> Option<PathBuf> {
    let exec = entry.lines().find_map(|line| line.strip_prefix("Exec="))?;
    let program = match exec.trim_start().strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => exec
            .split_whitespace()
            .find(|word| *word != "env" && !word.contains('='))?,
    };
    Some(PathBuf::from(program))
}

/// Closes a browser annotate launched and can't use. Killing it is not
/// enough: that ends the process annotate started, and when that is a
/// launcher (a shell wrapper, a snap) the browser it started stays open. So
/// the browser is asked to close over DevTools, and killed only when it
/// doesn't. True once the browser is gone.
async fn stop(mut browser: Browser, mut handler: Handler) -> bool {
    // ws://127.0.0.1:<port>/devtools/browser/<id>
    let address = browser
        .websocket_address()
        .split('/')
        .nth(2)
        .unwrap_or_default()
        .to_owned();
    // The request goes out through the handler, which ends at the answer.
    let asked = async {
        tokio::join!(browser.close(), async {
            while handler.next().await.is_some() {}
        })
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), asked).await;
    if gone(&address, 10).await {
        return true;
    }
    let _ = browser.kill().await;
    gone(&address, 3).await
}

/// Whether the browser that listened at `address` (host:port) is gone: a
/// connection there is refused. Looks for up to `secs` seconds.
async fn gone(address: &str, secs: u64) -> bool {
    let until = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < until {
        match tokio::net::TcpStream::connect(address).await {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return true,
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    false
}

/// The lock a session holds while it has the annotate window. The profile is
/// shared by every project, so a second session finds the first one's browser
/// on it. Without the lock it would take that window over as if its server
/// had been killed, and close it when it ends. The system releases the lock
/// when the process exits, however that happens.
fn own_window(profile: &std::path::Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(profile).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(profile.join("annotate-window.lock"))
        .map_err(|e| e.to_string())?;
    match lock.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err("The annotate window is open in another Claude Code session, and one session has it at a time (the browser profile is shared by every project). Work the pins from that session, or close it and call open_page again.".into()),
        // A file system without locks: the window is used unguarded, as before.
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("annotate: no lock on the browser profile: {e}");
            Ok(lock)
        }
        Ok(()) => Ok(lock),
    }
}

impl Annotate {
    fn new() -> anyhow::Result<Self> {
        let root = std::env::current_dir()?;
        let store = match std::env::var_os("ANNOTATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => root.join(".annotate"),
        };
        std::fs::create_dir_all(&store)?;
        // Annotations, claims, heartbeats and the snapshot index are this
        // tool's own state: keep them out of git status and out of snapshots.
        let ignore = store.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "*\n")?;
        }
        // ANNOTATE_PROFILE: a separate browser profile, e.g. per client, or a
        // throwaway one for tests.
        let profile = match std::env::var_os("ANNOTATE_PROFILE") {
            Some(dir) => PathBuf::from(dir),
            None => dirs::data_local_dir()
                .ok_or_else(|| anyhow::anyhow!("no local data dir"))?
                .join("xve-annotate")
                .join("profile"),
        };
        Ok(Self::at(root, store, profile))
    }

    /// A server for one project folder, annotation store and browser profile.
    fn at(root: PathBuf, store: PathBuf, profile: PathBuf) -> Self {
        let process = std::process::id();
        Self {
            session: Arc::new(Mutex::new(None)),
            root,
            store,
            profile,
            arrived: Arc::new(Notify::new()),
            live: Arc::new(AtomicBool::new(true)),
            launches: Arc::new(AtomicU64::new(0)),
            overlay: Arc::new(Mutex::new(None)),
            process,
            agent: format!("agent-{process}"),
            given: Arc::default(),
            guided: Arc::default(),
            unwatched: Arc::default(),
        }
    }

    /// Every tool but `guide` waits until the session has read the guide.
    fn gate(&self, tool: &str) -> Result<(), ErrorData> {
        if tool == "guide" || self.guided.load(Ordering::Relaxed) {
            return Ok(());
        }
        Err(ErrorData::invalid_request(
            format!(
                "guide-gate: this session has not read the annotate guide. Call the annotate tool guide (or load feedback-loop-skill, the same text) and follow it, then retry this exact {tool} call."
            ),
            None,
        ))
    }

    fn load(&self, id: &str) -> Result<Annotation, ErrorData> {
        store::load(&self.store, id).map_err(|e| store_error(id, e))
    }

    fn save(&self, a: &Annotation) -> Result<(), ErrorData> {
        store::save(&self.store, a).map_err(internal)
    }

    /// Changes one annotation under its lock: other sessions may be changing it too.
    async fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut Annotation) + Send + 'static,
    ) -> Result<Annotation, ErrorData> {
        let (dir, key) = (self.store.clone(), id.to_string());
        tokio::task::spawn_blocking(move || store::update(&dir, &key, change))
            .await
            .map_err(internal)?
            .map_err(|e| store_error(id, e))
    }

    /// Check-and-set under the lock: saves only when `change` returns true.
    async fn update_if(
        &self,
        id: &str,
        change: impl FnOnce(&mut Annotation) -> bool + Send + 'static,
    ) -> Result<Option<Annotation>, ErrorData> {
        let (dir, key) = (self.store.clone(), id.to_string());
        tokio::task::spawn_blocking(move || store::update_if(&dir, &key, change))
            .await
            .map_err(internal)?
            .map_err(|e| store_error(id, e))
    }

    fn me(&self, agent: Option<&str>) -> Claim {
        Claim {
            agent: agent.map_or_else(|| self.agent.clone(), str::to_owned),
            process: self.process,
            at: now_millis(),
        }
    }

    /// Git tree of the project as it is now (see snapshot.rs).
    async fn snapshot(&self) -> Option<String> {
        let root = self.root.clone();
        let index = store::index_path(&self.store);
        tokio::task::spawn_blocking(move || snapshot::tree(&root, &index))
            .await
            .ok()
            .flatten()
    }

    /// All annotations, oldest first.
    fn all(&self) -> Vec<Annotation> {
        model::load_all(&self.store)
    }

    /// The pin's screenshot. A regular file only: a link put in the store
    /// could point at any file on the machine.
    fn image_of(&self, a: &Annotation) -> Option<Vec<u8>> {
        let path = self.store.join(a.image.as_ref()?);
        std::fs::symlink_metadata(&path)
            .is_ok_and(|file| file.is_file())
            .then(|| std::fs::read(&path).ok())
            .flatten()
    }

    /// Deletes an annotation: its JSON, image, claim and lock file.
    async fn remove(&self, id: &str) -> Result<(), ErrorData> {
        let (dir, key) = (self.store.clone(), id.to_string());
        tokio::task::spawn_blocking(move || store::remove(&dir, &key))
            .await
            .map_err(internal)?
            .map_err(|e| store_error(id, e))
    }

    /// Deletes every annotation matching `pick`; returns how many.
    async fn remove_where(&self, pick: impl Fn(&Annotation) -> bool) -> usize {
        let mut removed = 0;
        for a in self.all().into_iter().filter(|a| pick(a)) {
            if self.remove(&a.id).await.is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Full annotation as text, plus its image. A user reply or Undo is called
    /// out first, and annotations that may overlap or contradict it are listed.
    fn content(&self, a: &Annotation) -> Result<Vec<ContentBlock>, ErrorData> {
        self.content_as(a, a, None)
    }

    /// `seen` is the annotation as it was before a pickup, which decides the
    /// leading note (a reply or Undo is only one while the status is "open");
    /// `a` is what is stored now and is what the JSON shows. `given` is how
    /// many of its messages the agent got at an earlier pickup: it then gets
    /// what came after, not the whole pin and its image once more.
    fn content_as(
        &self,
        seen: &Annotation,
        a: &Annotation,
        given: Option<usize>,
    ) -> Result<Vec<ContentBlock>, ErrorData> {
        let all = self.all();
        let mut content = Vec::new();
        if seen.undo_requested() {
            let alongside: Vec<&str> = all
                .iter()
                .filter(|o| a.worked_alongside(o))
                .map(|o| o.id.as_str())
                .collect();
            // Snapshots are in no commit: git's garbage collection drops old ones.
            let (kept, pruned): (Vec<model::Work>, Vec<model::Work>) =
                a.work.iter().cloned().partition(|w| {
                    snapshot::has_tree(&self.root, &w.before)
                        && snapshot::has_tree(&self.root, &w.after)
                });
            let how = if a.work.is_empty() {
                // Pins resolved before stretches were recorded: one diff from the
                // first pickup to the last resolve, which can hold unrelated edits.
                match (&a.baseline, &a.after) {
                    (Some(before), Some(after)) if before == after => SAME_TREES.to_string(),
                    (Some(before), Some(after)) => format!(
                        " Your change is somewhere in `git diff {before} {after}`, but that diff spans everything that changed in the project between your first pickup and your last resolve of this pin, edits outside it included: don't reverse it as a whole. Go through it per file and revert only this pin's lines by hand. Undo any database changes you made too. Then call resolve_annotation again."
                    ),
                    _ => " Revert the files and any database changes you made for it (your note in messages says what). Then call resolve_annotation again.".to_string(),
                }
            } else if pruned.is_empty() {
                undo_route(&a.work, &alongside)
            } else if kept.is_empty() {
                format!(
                    "{PRUNED} Undo any database changes you made too. Then call resolve_annotation again."
                )
            } else {
                format!(
                    "{PRUNED} That goes for {} of the {} stretches of work on this pin; the others follow.{}",
                    pruned.len(),
                    a.work.len(),
                    undo_route(&kept, &alongside)
                )
            };
            content.push(ContentBlock::text(format!(
                "Undo requested on {}: the user wants your change reverted.{how}",
                a.id
            )));
        } else if seen.is_follow_up() {
            let reply = seen
                .follow_up()
                .map(|m| m.text.as_str())
                .unwrap_or_default();
            content.push(ContentBlock::text(format!(
                "Follow-up on {}: the user replied \"{reply}\".{}",
                a.id,
                if given.is_none() {
                    " The whole thread is in messages."
                } else {
                    ""
                }
            )));
        }
        let related = related_lines(a, &all);
        if !related.is_empty() {
            content.push(ContentBlock::text(format!(
                "Related annotations. Check whether one conflicts with, duplicates or contradicts this one and record it with link_annotations; when two requests contradict, ask the user with reply_annotation(question=true) before changing anything. A pin another running agent has is theirs to change.\n{}",
                related.join("\n")
            )));
        }
        match given {
            Some(given) => content.push(ContentBlock::text(format!(
                "This session was given {} before, so only what its thread gained since then follows. If the rest is no longer in your context (HTML, styles, source hints, image, earlier messages), get_annotation returns the whole pin.\n{}",
                a.id,
                serde_json::to_string_pretty(&a.since(given)).map_err(internal)?
            ))),
            None => {
                content.push(ContentBlock::text(
                    serde_json::to_string_pretty(a).map_err(internal)?,
                ));
                if let Some(bytes) = self.image_of(a) {
                    content.push(ContentBlock::image(B64.encode(bytes), "image/webp"));
                }
            }
        }
        Ok(content)
    }

    /// The open annotate window, without launching one.
    async fn current(&self) -> Result<Page, ErrorData> {
        self.session
            .lock()
            .await
            .as_ref()
            .map(|s| s.page.clone())
            .ok_or_else(|| {
                ErrorData::invalid_request(
                    "No annotate window is open; call open_page first.",
                    None,
                )
            })
    }

    /// Hands the overlay one piece of state (pins, live, ack, failed, image,
    /// toast, highlight, hidden; `Value::Null` clears it), in its own isolated world.
    async fn signal(&self, page: &Page, name: &str, value: Value) -> Result<(), ErrorData> {
        let ctx = self.overlay_context().await.ok_or_else(|| {
            internal("the annotate overlay isn't on this page (an error page, a PDF?)")
        })?;
        Self::signal_in(ctx, page, name, value).await
    }

    async fn signal_in(
        ctx: ExecutionContextId,
        page: &Page,
        name: &str,
        value: Value,
    ) -> Result<(), ErrorData> {
        let js = format!(
            "globalThis.__annotateReceive?.({}, {value})",
            serde_json::to_string(name).map_err(internal)?
        );
        let call = EvaluateParams::builder()
            .expression(js)
            .context_id(ctx)
            .build()
            .map_err(internal)?;
        page.execute(call).await.map_err(internal)?;
        Ok(())
    }

    /// The overlay's context. Right after a load it can take a moment to
    /// exist; a page without the overlay (error page, PDF) never has one, so
    /// the wait is short.
    async fn overlay_context(&self) -> Option<ExecutionContextId> {
        for _ in 0..5 {
            if let Some(ctx) = *self.overlay.lock().await {
                return Some(ctx);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    /// A short notice above the dock, e.g. "Updated: style.css".
    async fn toast(&self, page: &Page, message: &str) {
        let _ = self
            .signal(
                page,
                "toast",
                json!({ "text": message, "at": now_millis() }),
            )
            .await;
    }

    /// What the overlay tells about one element (`__annotateInspect` in
    /// overlay.js), asked in the overlay's world and not in the page's.
    async fn inspect_on(&self, page: &Page, selector: &str) -> Result<Option<Value>, ErrorData> {
        let ctx = self.overlay_context().await.ok_or_else(|| {
            internal("the annotate overlay isn't on this page (an error page, a PDF?)")
        })?;
        let call = EvaluateParams::builder()
            .expression(format!(
                "globalThis.__annotateInspect({})",
                serde_json::to_string(selector).map_err(internal)?
            ))
            .context_id(ctx)
            .build()
            .map_err(internal)?;
        page.evaluate_expression(call)
            .await
            .map_err(internal)?
            .into_value::<Option<Value>>()
            .map_err(internal)
    }

    /// Hands the overlay what it shows for this page: pins (with their threads)
    /// and whether live reload is on.
    async fn push_state(&self, page: &Page) {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        let all = self.all();
        let here: Vec<&Annotation> = all
            .iter()
            .filter(|a| page_key(&a.url) == page_key(&url))
            .collect();
        let pins: Vec<Value> = here
            .iter()
            .enumerate()
            .map(|(i, a)| {
                // A linked pin on this page gets its number, so the panel can jump to it.
                let links: Vec<Value> = a
                    .links
                    .iter()
                    .map(|l| {
                        let n = here.iter().position(|o| o.id == l.id).map(|p| p + 1);
                        let prompt = all.iter().find(|o| o.id == l.id).map(|o| &o.prompt);
                        json!({ "id": l.id, "relation": l.relation, "note": l.note, "n": n, "prompt": prompt })
                    })
                    .collect();
                json!({
                    "id": a.id, "n": i + 1, "status": a.status, "prompt": a.prompt, "mode": a.mode,
                    "selector": a.selector, "x": a.rect.x + a.scroll_x, "y": a.rect.y + a.scroll_y,
                    "width": a.rect.width, "height": a.rect.height, "messages": a.messages,
                    "where": where_from(&a.source), "agent": a.agent, "links": links,
                    "image": a.image.is_some(),
                    // The prompt is read once an agent has picked the pin up.
                    "read": a.claimed_at.is_some() || a.status != "open",
                })
            })
            .collect();
        // One lookup for both: on a page without the overlay this costs one short wait.
        let Some(ctx) = self.overlay_context().await else {
            return;
        };
        if let Err(e) = Self::signal_in(ctx, page, "pins", Value::Array(pins)).await {
            eprintln!("annotate: pin update failed: {}", e.message);
        }
        let live = self.live.load(Ordering::Relaxed);
        let _ = Self::signal_in(ctx, page, "live", json!(live)).await;
    }

    async fn push_current(&self) {
        if let Ok(page) = self.current().await {
            self.push_state(&page).await;
        }
    }

    /// Claims an annotation for this session and marks it "doing"; returns it in
    /// full. None when another running session has it or won the race for it.
    async fn take(
        &self,
        id: &str,
        agent: Option<&str>,
    ) -> Result<Option<CallToolResult>, ErrorData> {
        let me = self.me(agent);
        let took_over = match store::owner(&self.store, id, self.process) {
            Owner::Free if store::try_claim(&self.store, id, &me).map_err(internal)? => None,
            Owner::Mine => None,
            Owner::Stale(old)
                if store::take_over(&self.store, id, &old, &me).map_err(internal)? =>
            {
                Some(old.agent)
            }
            _ => return Ok(None),
        };
        let a = self.load(id)?;
        // A reply goes to the named agent that made the change first.
        if a.held_for_other(agent, &self.agent, now_millis()) {
            return Ok(None);
        }
        // The project at the start of this stretch of work, for an undo. A
        // stretch runs from pickup to resolve: a reply while it runs, or taking
        // over a stopped agent, continues it, so no edit falls between two.
        let snapshot = match a.picked_up {
            None => self.snapshot().await,
            Some(_) => None,
        };
        let key = (id.to_string(), me.agent.clone());
        let (name, from) = (me.agent, took_over.clone());
        // Under the lock, so of several agents in this session (which share the
        // claim) only one moves it: open becomes doing, or a stopped agent's
        // "doing" is taken over. Anything else means someone got there first.
        let moved = self
            .update_if(id, move |a| {
                let abandoned = a.status == "doing" && from.is_some();
                if a.status != "open" && !abandoned {
                    return false;
                }
                if a.picked_up.is_none() {
                    a.picked_up = snapshot.clone();
                }
                a.status = "doing".into();
                if a.baseline.is_none() {
                    a.baseline = snapshot;
                    a.claimed_at = Some(now_millis());
                }
                if let (true, Some(old)) = (abandoned, from) {
                    a.messages.push(Message::new(
                        "claude",
                        format!("{name} took this over from {old}, whose session stopped."),
                        now_millis(),
                    ));
                }
                // This pickup hands the agent the whole thread: the user's
                // messages are read now (✓✓ in the panel).
                let read = now_millis();
                for m in a.messages.iter_mut().filter(|m| m.from == "user") {
                    m.read_at.get_or_insert(read);
                }
                a.agent = Some(name);
                true
            })
            .await?;
        let Some(taken) = moved else {
            return Ok(None);
        };
        // What this agent got at an earlier pickup isn't sent again: a thread
        // of replies would otherwise repeat the pin and its image every time.
        let given = self.given.lock().unwrap().insert(key, taken.messages.len());
        let mut content = self.content_as(&a, &taken, given)?;
        if let Some(old) = took_over {
            content.insert(0, ContentBlock::text(format!(
                "Taken over from {old}, whose session stopped. Check the thread and the project for work it may have left half done."
            )));
        }
        self.push_current().await;
        Ok(Some(CallToolResult::success(content)))
    }

    /// Replies and resolves belong to the session that has the annotation; one
    /// nobody has (or whose session stopped) is claimed on the way.
    fn ensure_mine(&self, id: &str) -> Result<(), ErrorData> {
        // An id that names no pin gets no claim.
        self.load(id)?;
        let me = self.me(None);
        let mine = match store::owner(&self.store, id, self.process) {
            Owner::Mine => true,
            Owner::Free => store::try_claim(&self.store, id, &me).map_err(internal)?,
            Owner::Stale(old) => store::take_over(&self.store, id, &old, &me).map_err(internal)?,
            Owner::Other(_) => false,
        };
        if mine {
            return Ok(());
        }
        let who =
            store::claim_of(&self.store, id).map_or_else(|| "another agent".into(), |c| c.agent);
        Err(ErrorData::invalid_request(
            format!(
                "{id} belongs to {who}, in another session that was running a moment ago. Leave it to that agent; link_annotations can record how it relates to yours. If that session has just stopped (a /mcp reconnect does that), its pins can be taken over within half a minute: wait_for_annotation then hands this one to you."
            ),
            None,
        ))
    }

    /// Screenshot with the overlay hidden, so pins don't end up in the picture.
    /// A page without the overlay is captured as it is.
    async fn screenshot_clean(
        &self,
        page: &Page,
        params: ScreenshotParams,
    ) -> Result<Vec<u8>, ErrorData> {
        let hidden = self.signal(page, "hidden", json!(true)).await.is_ok();
        if hidden {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        let shot = page.screenshot(params).await.map_err(internal);
        if hidden {
            let _ = self.signal(page, "hidden", Value::Null).await;
        }
        shot
    }

    /// Launches the browser on first use, never at server start: Claude Code
    /// starts plugin servers every session and a window each time would annoy.
    async fn page(&self) -> Result<Page, ErrorData> {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            // A window the user closed (or a browser that died) is noticed here,
            // so open_page launches a new one instead of failing on a dead
            // connection. The browser is asked for its tabs, not the page for an
            // answer: a page that shows a dialog or stands on a breakpoint says
            // nothing, and that is no reason to close the window on the user.
            let tabs = s.browser.execute(GetTargetsParams::default());
            let open = tokio::time::timeout(Duration::from_secs(3), tabs)
                .await
                .ok()
                .and_then(Result::ok)
                .is_some_and(|tabs| {
                    let mut tabs = tabs.result.target_infos.iter();
                    tabs.any(|tab| &tab.target_id == s.page.target_id())
                });
            if open {
                return Ok(s.page.clone());
            }
            if let Some(dead) = guard.take() {
                Self::close(dead).await;
            }
        }
        let window = own_window(&self.profile).map_err(internal)?;
        let (exe, untested) = find_browser().await.map_err(internal)?;
        let config = BrowserConfig::builder()
            .chrome_executable(&exe)
            .with_head()
            .respect_https_errors()
            .viewport(None)
            .window_size(1400, 950)
            .user_data_dir(&self.profile)
            .build()
            .map_err(internal)?;
        let (browser, mut handler) = match Browser::launch(config).await {
            Ok((browser, handler)) => {
                // An untested browser may ignore --user-data-dir and show the
                // user's own tabs, and the cleanup below closes the tabs it
                // finds: close that browser instead.
                if let Some(untested) = untested
                    && !self.on_own_profile(&browser).await
                {
                    let closed = if stop(browser, handler).await {
                        " and closed it again"
                    } else {
                        ", and could not close it: its window is still open, with a debugging port. Tell the user to close that window"
                    };
                    return Err(internal(format!(
                        "{} did not start with annotate's own profile, so annotate can't use it{closed}. {}",
                        exe.display(),
                        untested.advice()
                    )));
                }
                (browser, handler)
            }
            // The profile is in use, usually by the window of an annotate server
            // that was killed (a /mcp reconnect does that): take that window over.
            Err(launch) => self.running_browser().await.ok_or_else(|| {
                let advice = untested.map_or_else(String::new, |untested| {
                    format!(
                        " If none is, {} may be a browser annotate can't drive. {}",
                        exe.display(),
                        untested.advice()
                    )
                });
                internal(format!(
                    "{launch}. If a browser window from an earlier annotate session is still open, close it and call open_page again.{advice}"
                ))
            })?,
        };
        let generation = self.launches.fetch_add(1, Ordering::Relaxed) + 1;
        let session = self.session.clone();
        tokio::spawn(async move {
            while handler.next().await.is_some() {}
            // The browser is gone (window closed, process ended): forget it, so
            // the next open_page launches a new one and this window's tasks stop.
            let mut current = session.lock().await;
            if current.as_ref().is_some_and(|s| s.generation == generation) {
                *current = None;
            }
        });

        let page = browser.new_page("about:blank").await.map_err(internal)?;
        // Tabs that were already there: the first tab of a new window, or the
        // tabs of a taken-over window, whose overlay talks to a dead server.
        // The browser is asked which: chromiumoxide itself learns of the tabs
        // it didn't open only some time after it connects.
        if let Ok(tabs) = browser.execute(GetTargetsParams::default()).await {
            for tab in &tabs.result.target_infos {
                if tab.r#type == "page" && &tab.target_id != page.target_id() {
                    let _ = browser
                        .execute(CloseTargetParams::new(tab.target_id.clone()))
                        .await;
                }
            }
        }
        // Follow the overlay's world in the top frame: a new one per document.
        *self.overlay.lock().await = None;
        let mut created = page
            .event_listener::<EventExecutionContextCreated>()
            .await
            .map_err(internal)?;
        let (overlay, p) = (self.overlay.clone(), page.clone());
        tokio::spawn(async move {
            while let Some(event) = created.next().await {
                let context = &event.context;
                let frame = context
                    .aux_data
                    .as_ref()
                    .and_then(|aux| aux["frameId"].as_str().map(str::to_owned));
                let top = p.mainframe().await.ok().flatten();
                if context.name == WORLD
                    && frame.is_some()
                    && frame == top.map(|f| f.inner().clone())
                {
                    *overlay.lock().await = Some(context.id);
                }
            }
        });
        let mut cleared = page
            .event_listener::<EventExecutionContextsCleared>()
            .await
            .map_err(internal)?;
        let overlay = self.overlay.clone();
        tokio::spawn(async move {
            while cleared.next().await.is_some() {
                *overlay.lock().await = None;
            }
        });
        page.execute(
            AddBindingParams::builder()
                .name(BINDING)
                .execution_context_name(WORLD)
                .build()
                .map_err(internal)?,
        )
        .await
        .map_err(internal)?;
        page.execute(
            AddScriptToEvaluateOnNewDocumentParams::builder()
                .source(OVERLAY_JS)
                .world_name(WORLD)
                .build()
                .map_err(internal)?,
        )
        .await
        .map_err(internal)?;

        let mut bindings = page
            .event_listener::<EventBindingCalled>()
            .await
            .map_err(internal)?;
        let (this, p) = (self.clone(), page.clone());
        tokio::spawn(async move {
            while let Some(event) = bindings.next().await {
                if event.name == BINDING
                    && let Err(e) = this.on_binding(&p, &event.payload).await
                {
                    eprintln!("annotate: {e:?}");
                }
            }
        });

        // Every page load: show that page's pins and the live-reload state again.
        let mut loads = page
            .event_listener::<EventLoadEventFired>()
            .await
            .map_err(internal)?;
        let (this, p) = (self.clone(), page.clone());
        tokio::spawn(async move {
            while loads.next().await.is_some() {
                this.push_state(&p).await;
            }
        });
        // A single-page app changing route (history.pushState, a #/route): same
        // document, other page, so its own pins (see page_key). The trash then
        // clears the right ones.
        let mut routes = page
            .event_listener::<EventNavigatedWithinDocument>()
            .await
            .map_err(internal)?;
        let (this, p) = (self.clone(), page.clone());
        tokio::spawn(async move {
            while routes.next().await.is_some() {
                this.push_state(&p).await;
            }
        });

        // Other sessions claim, answer and resolve pins in the same folder: show it.
        let (this, p) = (self.clone(), page.clone());
        tokio::spawn(async move {
            let mut seen = store::fingerprint(&this.store);
            loop {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if !this.is_current(generation).await {
                    break;
                }
                let now = store::fingerprint(&this.store);
                if now != seen {
                    seen = now;
                    this.push_state(&p).await;
                }
            }
        });

        // Live reload. A watcher that can't start only costs live reload.
        let watcher = match watch::watch(&self.root) {
            Ok((watcher, mut batches)) => {
                let (this, p) = (self.clone(), page.clone());
                tokio::spawn(async move {
                    while let Some(mut changed) = batches.recv().await {
                        if !this.live.load(Ordering::Relaxed) {
                            continue;
                        }
                        // As long as the user is typing; stops when the window is gone.
                        if !this.wait_until_idle(&p, generation).await {
                            break;
                        }
                        // What changed in the meantime goes into the same update.
                        while let Ok(more) = batches.try_recv() {
                            changed.extend(more);
                        }
                        this.on_files_changed(&p, changed).await;
                    }
                });
                *self.unwatched.lock().unwrap() = None;
                Some(watcher)
            }
            Err(e) => {
                eprintln!("annotate: live reload unavailable: {e}");
                // Say so in status and in the ⟳ button instead of claiming it's
                // on, and when someone turns it on.
                self.live.store(false, Ordering::Relaxed);
                *self.unwatched.lock().unwrap() = Some(e.to_string());
                None
            }
        };

        *guard = Some(Session {
            browser,
            page: page.clone(),
            generation,
            _watcher: watcher,
            _window: window,
        });
        Ok(page)
    }

    /// Whether the window of `generation` is still the open one.
    async fn is_current(&self, generation: u64) -> bool {
        self.session
            .lock()
            .await
            .as_ref()
            .is_some_and(|s| s.generation == generation)
    }

    /// Where a browser on annotate's profile writes its DevTools port and
    /// path. Chrome writes `DevToolsActivePort` into the profile; Dia keeps
    /// its profile one folder down, in `User Data`.
    fn devtools_files(&self) -> [PathBuf; 2] {
        [
            self.profile.join("DevToolsActivePort"),
            self.profile.join("User Data").join("DevToolsActivePort"),
        ]
    }

    /// Whether a browser we launched runs on annotate's profile: the browser
    /// that uses a profile writes its DevTools path there, just after it
    /// reports the address.
    async fn on_own_profile(&self, browser: &Browser) -> bool {
        for _ in 0..30 {
            for file in self.devtools_files() {
                if let Ok(written) = tokio::fs::read_to_string(file).await
                    && let Some(path) = written.lines().nth(1).map(str::trim)
                    && !path.is_empty()
                    && browser.websocket_address().ends_with(path)
                {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// The browser a killed annotate server left running on this profile.
    async fn running_browser(&self) -> Option<(Browser, Handler)> {
        for file in self.devtools_files() {
            let Ok(written) = tokio::fs::read_to_string(file).await else {
                continue;
            };
            let mut lines = written.lines();
            let (Some(port), Some(path)) = (lines.next(), lines.next()) else {
                continue;
            };
            let address = format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
            if let Ok(found) = Browser::connect(address).await {
                return Some(found);
            }
        }
        None
    }

    /// On a clean exit (Claude Code closed the session): close the window too.
    async fn close_browser(&self) {
        if let Some(session) = self.session.lock().await.take() {
            Self::close(session).await;
        }
    }

    /// Closes a session's browser and waits for its process to end, so the
    /// profile is free for the next one.
    async fn close(mut session: Session) {
        let _ = tokio::time::timeout(Duration::from_secs(3), session.browser.close()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), session.browser.wait()).await;
    }

    /// Turns live reload on or off. It can't be on without the file watcher:
    /// the error says why that did not start.
    fn set_live(&self, on: bool) -> Result<(), String> {
        if on && let Some(why) = self.unwatched.lock().unwrap().as_ref() {
            return Err(format!(
                "Live reload is unavailable: the file watcher did not start ({why})."
            ));
        }
        self.live.store(on, Ordering::Relaxed);
        Ok(())
    }

    /// Waits while the user is typing a prompt or reply, or the overlay is
    /// sending one, however long that takes. False when the window is gone.
    async fn wait_until_idle(&self, page: &Page, generation: u64) -> bool {
        loop {
            if !self.is_current(generation).await {
                return false;
            }
            // An error means the page is between documents: nothing to lose.
            // An error means the page is between documents: nothing to lose.
            let ctx = *self.overlay.lock().await;
            let busy = match ctx {
                Some(ctx) => EvaluateParams::builder()
                    .expression("globalThis.__annotateBusy === true")
                    .context_id(ctx)
                    .return_by_value(true)
                    .build()
                    .ok(),
                None => None,
            };
            let busy = match busy {
                Some(call) => page
                    .execute(call)
                    .await
                    .ok()
                    .and_then(|r| r.result.result.value.clone())
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                None => false,
            };
            if !busy {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Code changed: swap the changed stylesheets in place when every changed
    /// file is CSS loaded with a <link>; reload otherwise (PHP, templates, JS,
    /// CSS that is inlined or @imported).
    async fn on_files_changed(&self, page: &Page, mut changed: Vec<PathBuf>) {
        changed.sort();
        changed.dedup();
        let names: Vec<String> = changed
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
            .collect();
        let mut swapped = false;
        if changed.iter().all(|p| watch::is_css(p))
            && let Ok(list) = serde_json::to_string(&names)
            && let Ok(found) = page.evaluate(format!("({CSS_SWAP_JS})({list})")).await
        {
            let found: Vec<String> = found.into_value().unwrap_or_default();
            swapped = names.iter().all(|n| found.contains(n));
        }
        if !swapped && let Err(e) = page.reload().await {
            eprintln!("annotate: reload failed: {e}");
            return;
        }
        let more = names.len().saturating_sub(3);
        let shown = names[..names.len().min(3)].join(", ");
        let label = if more > 0 {
            format!("{shown} and {more} more")
        } else {
            shown
        };
        self.toast(page, &format!("Updated: {label}")).await;
    }

    /// Messages from the overlay: a new annotation, a reply in a pin's thread,
    /// the live-reload switch, or "clear" from the trash button.
    async fn on_binding(&self, page: &Page, raw: &str) -> anyhow::Result<()> {
        // What can't be read is a new annotation with half a character in it
        // (no other message carries text of the page). It goes to capture,
        // which tells the overlay: it is waiting for its answer.
        let msg: Value = serde_json::from_str(raw).unwrap_or_default();
        match msg["type"].as_str() {
            Some("clear") => {
                let url = msg["url"].as_str().unwrap_or_default();
                self.remove_where(|a| page_key(&a.url) == page_key(url))
                    .await;
                self.push_state(page).await;
            }
            Some("image") => {
                // The side panel shows the annotation's screenshot; sent on demand
                // because a few hundred KB per pin would make every pin update heavy.
                let a = self
                    .load(msg["id"].as_str().unwrap_or_default())
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                if let Some(bytes) = self.image_of(&a) {
                    let value = json!({ "id": a.id, "src": format!("data:image/webp;base64,{}", B64.encode(bytes)) });
                    self.signal(page, "image", value)
                        .await
                        .map_err(|e| anyhow::anyhow!(e.message))?;
                }
            }
            Some("live") => {
                if let Err(why) = self.set_live(msg["on"].as_bool().unwrap_or(true)) {
                    self.toast(page, &why).await;
                }
                self.push_state(page).await;
            }
            Some("reply") | Some("undo") => {
                let id = msg["id"].as_str().unwrap_or_default();
                let undo = msg["type"] == "undo";
                let reply = if undo {
                    "Undo this change, please."
                } else {
                    msg["text"].as_str().unwrap_or_default().trim()
                };
                if !reply.is_empty() {
                    let mut message = Message::new("user", reply, now_millis());
                    if undo {
                        message = message.action("undo");
                    }
                    // Back in the queue as a follow-up, for the agent that has it.
                    self.update(id, move |a| {
                        a.messages.push(message);
                        a.status = "open".into();
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                    self.push_state(page).await;
                    self.arrived.notify_waiters();
                }
            }
            Some("approve") => {
                let id = msg["id"].as_str().unwrap_or_default();
                self.update(id, |a| {
                    a.messages
                        .push(Message::new("user", "Looks good.", now_millis()).action("approve"));
                    a.status = "approved".into();
                })
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
                // Finished: no agent needs to hold it any more.
                store::release(&self.store, id);
                self.push_state(page).await;
            }
            _ => self.capture(page, raw).await?,
        }
        Ok(())
    }

    /// A new annotation from the overlay, which hid itself for the screenshot
    /// and waits for the answer: "ack" once the annotation is in the store, or
    /// "failed" with the reason, and then it puts the prompt back in its box.
    async fn capture(&self, page: &Page, raw: &str) -> anyhow::Result<()> {
        let kept = self.keep(page, raw).await;
        self.push_state(page).await;
        let answer = match &kept {
            Ok(client_ref) => {
                self.arrived.notify_waiters();
                self.signal(page, "ack", json!(client_ref)).await
            }
            Err(e) => {
                let text = format!("Not saved: {e}. Your prompt is back.");
                self.signal(page, "failed", json!({ "text": text })).await
            }
        };
        kept?;
        answer.map_err(|e| anyhow::anyhow!(e.message))
    }

    /// Stores a new annotation, also when its screenshot fails, and returns
    /// the name the overlay gave it.
    async fn keep(&self, page: &Page, raw: &str) -> anyhow::Result<String> {
        let p: Payload = serde_json::from_str(raw)?;
        let id = format!("a-{}", now_millis());
        let image = match self.capture_image(page, &p, &id).await {
            Ok(name) => Some(name),
            Err(e) => {
                eprintln!("annotate: no screenshot for {id}: {e}");
                None
            }
        };
        let a = Annotation {
            id,
            created: now_millis(),
            status: "open".into(),
            url: p.url,
            title: p.title,
            prompt: p.prompt,
            mode: p.mode,
            rect: p.rect,
            scroll_x: p.scroll_x,
            scroll_y: p.scroll_y,
            viewport_width: p.viewport_width,
            viewport_height: p.viewport_height,
            device_pixel_ratio: p.device_pixel_ratio,
            selector: p.selector,
            html: p.html,
            text: p.text,
            source: p.source,
            styles: p.styles,
            image,
            resolution: None,
            messages: Vec::new(),
            baseline: None,
            after: None,
            picked_up: None,
            work: Vec::new(),
            agent: None,
            claimed_at: None,
            done_at: None,
            files: Vec::new(),
            links: Vec::new(),
        };
        self.save(&a).map_err(|e| anyhow::anyhow!(e.message))?;
        Ok(p.client_ref)
    }

    /// The selected area as WebP, scaled down when it would pass WebP's limit.
    async fn capture_image(&self, page: &Page, p: &Payload, id: &str) -> anyhow::Result<String> {
        let (width, height) = (p.rect.width.max(1.0), p.rect.height.max(1.0));
        // Clip is in document coordinates: viewport rect plus scroll offset.
        let clip = Viewport {
            x: (p.rect.x + p.scroll_x).max(0.0),
            y: (p.rect.y + p.scroll_y).max(0.0),
            width,
            height,
            scale: fit_scale(width, height, p.device_pixel_ratio),
        };
        let bytes = page
            .screenshot(
                ScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Webp)
                    .quality(80)
                    .clip(clip)
                    .build(),
            )
            .await?;
        let image = format!("{id}.webp");
        tokio::fs::write(self.store.join(&image), &bytes).await?;
        Ok(image)
    }
}

#[tool_router]
impl Annotate {
    #[tool(
        description = "Returns the guide to working annotate pins and unlocks the other annotate tools: each of them refuses until this session has read the guide, through this tool or as feedback-loop-skill (the same text). Call it once, first, and follow it."
    )]
    async fn guide(&self) -> Result<CallToolResult, ErrorData> {
        self.guided.store(true, Ordering::Relaxed);
        Ok(text(skills::read(GUIDE).unwrap_or_default()))
    }

    #[tool(
        description = "Opens a page in the annotate browser window (Chrome, Edge, Chromium or Brave, with its own profile; launched on first use). There the user clicks Annotate or presses Alt+A, drags a rectangle or clicks an element, and types what to change. Then call wait_for_annotation. Code changes in the project reload the page live."
    )]
    async fn open_page(
        &self,
        Parameters(args): Parameters<OpenPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.page().await?;
        // Lets the site add source hints for this window only (see
        // data-annotate-* attributes). Cookies exist for http(s) only.
        if args.url.starts_with("http://") || args.url.starts_with("https://") {
            page.execute(
                SetCookieParams::builder()
                    .name(COOKIE)
                    .value("1")
                    .url(args.url.clone())
                    .build()
                    .map_err(internal)?,
            )
            .await
            .map_err(internal)?;
        }
        page.goto(&args.url).await.map_err(internal)?;
        Ok(text(format!(
            "Opened {} in the annotate window. Ask the user to annotate (Annotate button or Alt+A; drag an area or click an element, type the change, Ctrl+Enter). Start the ping in the background, {}, then call wait_for_annotation.",
            args.url,
            ping_command(&self.store, self.process, None)
        )))
    }

    #[tool(
        description = "Waits until the user sends an annotation, or replies in a pin's thread, then returns the oldest one for you in full (prompt, conversation, page, selector, HTML, source hints, styles, image of the area, related annotations) and claims it for your session (amber pin). A reply or Undo on a pin you were given before comes back short: the messages added since, without the HTML, styles and image again. Several agents can wait at once: each pin goes to one of them, and replies come back to the agent that has the pin. Returns immediately when one is already waiting. Use reply_annotation to say what you're doing or to ask something; after the change, call resolve_annotation, then call this again for the next one."
    )]
    async fn wait_for_annotation(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(args.timeout_secs.unwrap_or(120).min(600));
        loop {
            // Register for the wake-up before checking, so an arrival in between isn't missed.
            let arrived = self.arrived.notified();
            for a in self.all() {
                // "doing" with a stale claim: its agent's session stopped halfway.
                let abandoned = a.status == "doing"
                    && matches!(
                        store::owner(&self.store, &a.id, self.process),
                        Owner::Stale(_)
                    );
                if (a.status == "open" || abandoned)
                    && let Some(mut found) = self.take(&a.id, args.agent.as_deref()).await?
                {
                    // The ping exits once it reports a pin: say how to start it again.
                    found.content.push(ContentBlock::text(format!(
                        "Ping: if yours isn't running (it exits once it reports a pin), start it again in the background: {}",
                        ping_command(&self.store, self.process, args.agent.as_deref())
                    )));
                    return Ok(found);
                }
            }
            // Other sessions write to the same folder: look again every second.
            let next = (tokio::time::Instant::now() + Duration::from_secs(1)).min(deadline);
            let _ = tokio::time::timeout_at(next, arrived).await;
            if tokio::time::Instant::now() >= deadline {
                return Ok(text(format!(
                    "No new annotation yet. Don't call this in a loop: keep the ping running in the background, {}; it exits when a pin needs you.",
                    ping_command(&self.store, self.process, args.agent.as_deref())
                )));
            }
        }
    }

    #[tool(
        description = "Lists annotations: id, status, page, prompt, CSS selector, the most specific source hint and the number of messages. Defaults to open ones."
    )]
    async fn list_annotations(
        &self,
        Parameters(args): Parameters<ListArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let want = args.status.unwrap_or_else(|| "open".into());
        let rows: Vec<Value> = self
            .all()
            .into_iter()
            .filter(|a| want == "all" || a.status == want)
            .map(|a| {
                json!({ "id": a.id, "status": a.status, "url": a.url, "prompt": a.prompt, "selector": a.selector,
                        "source": where_from(&a.source), "messages": a.messages.len(), "agent": a.agent,
                        "links": a.links.iter().map(|l| format!("{} {}", l.relation, l.id)).collect::<Vec<_>>() })
            })
            .collect();
        Ok(text(serde_json::to_string_pretty(&rows).map_err(internal)?))
    }

    #[tool(
        description = "Reads one annotation in full - prompt, conversation, page URL, rectangle, viewport, CSS selector, HTML and text of the selected element, source hints, computed styles, related annotations - plus a WebP image of the selected area as the user saw it. Read-only: it claims nothing and changes no status; wait_for_annotation hands pins out."
    )]
    async fn get_annotation(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let a = self.load(&args.id)?;
        let mut content = self.content(&a)?;
        if let Owner::Other(c) = store::owner(&self.store, &a.id, self.process) {
            content.insert(0, ContentBlock::text(format!(
                "{} is {}'s, in another session that is still running: read it, but leave the change to that agent.",
                a.id, c.agent
            )));
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        description = "Writes to the user in an annotation's thread (they see it when they open the pin): what you're doing, or a question. With question=true the pin turns purple until the user answers; the answer comes back through wait_for_annotation as a follow-up. A question is refused while a reply from the user is waiting on that pin. Only for annotations your session has (or nobody has)."
    )]
    async fn reply_annotation(
        &self,
        Parameters(args): Parameters<ReplyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_mine(&args.id)?;
        let question = args.question.unwrap_or(false);
        let asked = self
            .update_if(&args.id, move |a| {
                // A question would put the pin on hold over a reply the user
                // sent and no agent has read: that one comes first.
                if question && a.is_follow_up() {
                    return false;
                }
                a.messages
                    .push(Message::new("claude", args.message, now_millis()));
                if question {
                    a.status = "waiting".into();
                }
                true
            })
            .await?;
        let Some(a) = asked else {
            let a = self.load(&args.id)?;
            let reply = a.follow_up().map(|m| m.text.as_str()).unwrap_or_default();
            return Err(ErrorData::invalid_request(
                format!(
                    "{} is not put on hold for your question: the user replied while you worked: \"{reply}\". Call wait_for_annotation to pick it up as a follow-up first; it may be the answer.",
                    a.id
                ),
                None,
            ));
        };
        self.push_current().await;
        Ok(text(if question {
            format!(
                "Asked on {}; call wait_for_annotation for the answer.",
                a.id
            )
        } else {
            format!("Message added to {}.", a.id)
        }))
    }

    #[tool(
        description = "Marks an annotation as done after the change is made; its pin turns green and the note appears in its thread. The user then accepts it (approved) or presses Undo, which comes back through wait_for_annotation with how to revert. Refused while a reply from the user is waiting on that pin. Reports other annotations whose changes touched the same files."
    )]
    async fn resolve_annotation(
        &self,
        Parameters(args): Parameters<ResolveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_mine(&args.id)?;
        // The project after this stretch of work: with its starting point, the
        // exact diff of this stretch, for an undo.
        let before = self.load(&args.id)?.picked_up;
        let after = self.snapshot().await;
        let files = match (before.clone(), after.clone()) {
            (Some(from), Some(to)) => {
                let root = self.root.clone();
                tokio::task::spawn_blocking(move || snapshot::changed_files(&root, &from, &to))
                    .await
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let agent = self.agent.clone();
        let done = self
            .update_if(&args.id, move |a| {
                // A reply that came in while the agent worked must not be
                // buried under "done": the agent sees it first.
                if a.is_follow_up() {
                    return false;
                }
                a.status = "done".into();
                a.after = after.clone();
                if let (Some(before), Some(after)) = (a.picked_up.take(), after) {
                    a.work.push(model::Work { before, after });
                }
                a.files.extend(files);
                a.files.sort();
                a.files.dedup();
                a.done_at = Some(now_millis());
                a.agent.get_or_insert(agent);
                if let Some(note) = &args.note {
                    a.messages
                        .push(Message::new("claude", note.clone(), now_millis()));
                }
                a.resolution = args.note;
                true
            })
            .await?;
        let Some(a) = done else {
            let a = self.load(&args.id)?;
            let reply = a.follow_up().map(|m| m.text.as_str()).unwrap_or_default();
            return Err(ErrorData::invalid_request(
                format!(
                    "{} is not marked done: the user replied while you worked: \"{reply}\". Call wait_for_annotation to pick it up as a follow-up, handle it, then resolve.",
                    a.id
                ),
                None,
            ));
        };
        self.push_current().await;
        let related = related_lines(&a, &self.all());
        const NEXT: &str = "Next: wait_for_annotation (timeout_secs 5) takes a pin that is already waiting; the ping reports later ones.";
        Ok(text(if related.is_empty() {
            format!("{} marked done. {NEXT}", a.id)
        } else {
            format!(
                "{} marked done. {NEXT} These may be affected by your change; check them and link_annotations where they conflict:\n{}",
                a.id,
                related.join("\n")
            )
        }))
    }

    #[tool(
        description = "Links two annotations, on both sides: conflicts (they can't both be done as asked; ask the user which one wins), duplicates, depends_on (do the other one first), related; relation none removes the link. Every agent sees links in wait_for_annotation and get_annotation, and the user sees them in the pin's panel."
    )]
    async fn link_annotations(
        &self,
        Parameters(args): Parameters<LinkArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let back = match args.relation.as_str() {
            "none" => "none",
            relation => model::inverse(relation).ok_or_else(|| {
                ErrorData::invalid_params(
                    "relation must be conflicts, duplicates, depends_on, blocks, related or none",
                    None,
                )
            })?,
        };
        if args.id == args.other {
            return Err(ErrorData::invalid_params(
                "an annotation can't link to itself",
                None,
            ));
        }
        self.load(&args.other)?;
        let (other, relation, note) =
            (args.other.clone(), args.relation.clone(), args.note.clone());
        self.update(&args.id, move |a| a.set_link(&other, &relation, note))
            .await?;
        let id = args.id.clone();
        self.update(&args.other, move |a| a.set_link(&id, back, args.note))
            .await?;
        self.push_current().await;
        Ok(text(if back == "none" {
            format!("Unlinked {} and {}.", args.id, args.other)
        } else {
            format!(
                "{} {} {}; {} shows it too.",
                args.id, args.relation, args.other, args.other
            )
        }))
    }

    #[tool(description = "Deletes an annotation and its image, e.g. a test or a duplicate.")]
    async fn delete_annotation(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let a = self.load(&args.id)?;
        self.remove(&a.id).await?;
        self.push_current().await;
        Ok(text(format!("{} deleted.", a.id)))
    }

    #[tool(
        description = "Deletes annotations in bulk: those on one page (url), those with one status (e.g. done), or both; with neither, all of them. Their pins disappear from the annotate window. Same as the trash button there, which clears the current page."
    )]
    async fn clear_annotations(
        &self,
        Parameters(args): Parameters<ClearArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let n = self
            .remove_where(|a| {
                args.url
                    .as_deref()
                    .is_none_or(|u| page_key(&a.url) == page_key(u))
                    && args.status.as_deref().is_none_or(|s| a.status == s)
            })
            .await;
        self.push_current().await;
        Ok(text(format!("Deleted {n} annotation(s).")))
    }

    #[tool(
        description = "Turns live reload on or off, or reports it: on code changes in the project, CSS is swapped in place and other files reload the page. Same as the ⟳ button in the annotate window."
    )]
    async fn live_reload(
        &self,
        Parameters(args): Parameters<LiveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Some(on) = args.on {
            self.set_live(on).map_err(|why| {
                ErrorData::invalid_request(
                    format!("{why} Call reload_page after a change instead."),
                    None,
                )
            })?;
            self.push_current().await;
        }
        let on = self.live.load(Ordering::Relaxed);
        Ok(text(format!(
            "Live reload is {}.",
            if on { "on" } else { "off" }
        )))
    }

    #[tool(
        description = "Reloads the page in the annotate window, e.g. after changing code, so the user (and a following screenshot) sees the result."
    )]
    async fn reload_page(&self) -> Result<CallToolResult, ErrorData> {
        let page = self.current().await?;
        page.reload().await.map_err(internal)?;
        Ok(text(format!(
            "Reloaded {}.",
            page.url().await.ok().flatten().unwrap_or_default()
        )))
    }

    #[tool(
        description = "Takes a WebP screenshot of the annotate window: one element (CSS selector), the visible page, or the full page. Use it to check a change against the annotation's image. Pins and the overlay are left out."
    )]
    async fn screenshot(
        &self,
        Parameters(args): Parameters<ScreenshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.current().await?;
        let mut params = ScreenshotParams::builder()
            .format(CaptureScreenshotFormat::Webp)
            .quality(80);
        let dpr = page
            .evaluate("devicePixelRatio")
            .await
            .ok()
            .and_then(|r| r.into_value::<f64>().ok())
            .unwrap_or(1.0);
        let mut label = "visible page".to_string();
        if let Some(selector) = &args.selector {
            page.evaluate(format!(
                "document.querySelector({})?.scrollIntoView({{block: 'center'}})",
                serde_json::to_string(selector).map_err(internal)?
            ))
            .await
            .map_err(internal)?;
            let info = self.inspect_on(&page, selector).await?.ok_or_else(|| {
                ErrorData::invalid_params(format!("no element matches {selector}"), None)
            })?;
            let r: Rect = serde_json::from_value(info["rect"].clone()).map_err(internal)?;
            let (width, height) = (r.width.max(1.0), r.height.max(1.0));
            params = params.capture_beyond_viewport(true).clip(Viewport {
                x: r.x,
                y: r.y,
                width,
                height,
                scale: fit_scale(width, height, dpr),
            });
            label = selector.clone();
        } else if args.full_page.unwrap_or(false) {
            // A clip over the whole document, captured beyond the viewport.
            // chromiumoxide's own full_page resizes the viewport and then
            // clears the device metrics, which drops set_viewport.
            let size: (f64, f64) = page
                .evaluate("[Math.max(document.documentElement.scrollWidth, document.body?.scrollWidth || 0), Math.max(document.documentElement.scrollHeight, document.body?.scrollHeight || 0)]")
                .await
                .map_err(internal)?
                .into_value::<(f64, f64)>()
                .map_err(internal)?;
            let (width, height) = (size.0.max(1.0), size.1.max(1.0));
            params = params.capture_beyond_viewport(true).clip(Viewport {
                x: 0.0,
                y: 0.0,
                width,
                height,
                scale: fit_scale(width, height, dpr),
            });
            label = "full page".into();
        }
        let bytes = self.screenshot_clean(&page, params.build()).await?;
        Ok(CallToolResult::success(vec![
            ContentBlock::text(format!(
                "Screenshot of {label} on {}",
                page.url().await.ok().flatten().unwrap_or_default()
            )),
            ContentBlock::image(B64.encode(bytes), "image/webp"),
        ]))
    }

    #[tool(
        description = "Describes one element on the current page: how many elements the selector matches, its box, HTML, text, key computed styles and source hints (which template, part, pattern or post it comes from, when the site provides them)."
    )]
    async fn inspect(
        &self,
        Parameters(args): Parameters<SelectorArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.current().await?;
        let info = self
            .inspect_on(&page, &args.selector)
            .await?
            .ok_or_else(|| {
                ErrorData::invalid_params(format!("no element matches {}", args.selector), None)
            })?;
        Ok(text(serde_json::to_string_pretty(&info).map_err(internal)?))
    }

    #[tool(
        description = "Points out an element to the user in the annotate window: scrolls to it and shows an outline with an optional message for a few seconds. Use it to ask 'this one?' before changing something."
    )]
    async fn highlight(
        &self,
        Parameters(args): Parameters<HighlightArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.current().await?;
        // Scrolled without the page's smooth scrolling: the outline is placed
        // right after, where the element then is.
        let found = page
            .evaluate(format!(
                "(() => {{ const el = document.querySelector({}); el?.scrollIntoView({{block: 'center', behavior: 'instant'}}); return !!el; }})()",
                serde_json::to_string(&args.selector).map_err(internal)?
            ))
            .await
            .map_err(internal)?
            .into_value::<bool>()
            .map_err(internal)?;
        if !found {
            return Err(ErrorData::invalid_params(
                format!("no element matches {}", args.selector),
                None,
            ));
        }
        let value =
            json!({ "selector": args.selector, "message": args.message, "at": now_millis() });
        self.signal(&page, "highlight", value).await?;
        Ok(text(format!("Highlighted {}.", args.selector)))
    }

    #[tool(
        description = "Resizes the annotate window's page to check responsive layouts: preset mobile (390x844), tablet (820x1180) or desktop (back to the window's own size), or a custom width and height."
    )]
    async fn set_viewport(
        &self,
        Parameters(args): Parameters<ViewportArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.current().await?;
        let (w, h, dpr, mobile) = match (args.preset.as_deref(), args.width, args.height) {
            (_, Some(w), Some(h)) => (w, h, 1.0, false),
            (Some("mobile"), _, _) => (390, 844, 3.0, true),
            (Some("tablet"), _, _) => (820, 1180, 2.0, true),
            (Some("desktop"), _, _) | (None, None, None) => {
                page.execute(ClearDeviceMetricsOverrideParams::default())
                    .await
                    .map_err(internal)?;
                return Ok(text("Back to the window's own size."));
            }
            _ => {
                return Err(ErrorData::invalid_params(
                    "use preset mobile, tablet or desktop, or width and height",
                    None,
                ));
            }
        };
        page.execute(SetDeviceMetricsOverrideParams::new(w, h, dpr, mobile))
            .await
            .map_err(internal)?;
        Ok(text(format!("Viewport set to {w}x{h}.")))
    }

    #[tool(
        description = "Shows where annotations are stored, which browser annotate launches, whether the annotate window is open and on which page, whether live reload is on, how many annotations there are per status, which agents hold which pins, and the command that pings you about new ones."
    )]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        let all = self.all();
        let count = |s: &str| all.iter().filter(|a| a.status == s).count();
        let claims: Vec<Value> = all
            .iter()
            .filter_map(|a| {
                let c = store::claim_of(&self.store, &a.id)?;
                let session = if c.process == self.process {
                    "this session"
                } else if store::alive(&self.store, c.process) {
                    "another session"
                } else {
                    "stopped (can be taken over)"
                };
                Some(
                    json!({ "id": a.id, "status": a.status, "agent": c.agent, "session": session }),
                )
            })
            .collect();
        let page = match self.current().await {
            Ok(p) => p.url().await.ok().flatten(),
            Err(_) => None,
        };
        Ok(text(
            serde_json::to_string_pretty(&json!({
                "storage": self.store, "watching": self.root, "browser_profile": self.profile,
                "browser": find_browser().await.ok().map(|(exe, _)| exe),
                "window_open": page.is_some(), "page": page, "live_reload": self.live.load(Ordering::Relaxed),
                "agent": self.agent, "claims": claims,
                "annotations": { "open": count("open"), "doing": count("doing"), "waiting": count("waiting"), "done": count("done"), "approved": count("approved") },
                "ping_command": ping_command(&self.store, self.process, None),
                "version": env!("CARGO_PKG_VERSION"),
            }))
            .map_err(internal)?,
        ))
    }
}

/// Annotations linked to `a`, then ones that may overlap it: one line each.
fn related_lines(a: &Annotation, all: &[Annotation]) -> Vec<String> {
    let line = |o: &Annotation, why: &str| {
        let who = o
            .agent
            .as_deref()
            .map(|g| format!(", {g}"))
            .unwrap_or_default();
        format!("- {} [{}{who}] \"{}\": {why}", o.id, o.status, o.prompt)
    };
    let mut lines: Vec<String> = a
        .links
        .iter()
        .filter_map(|l| {
            let o = all.iter().find(|o| o.id == l.id)?;
            let note = l
                .note
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default();
            Some(line(o, &format!("linked as {}{note}", l.relation)))
        })
        .collect();
    for o in all.iter().filter(|o| !a.links.iter().any(|l| l.id == o.id)) {
        let mut why = a.overlap_with(o);
        // Approved work matters only at the same spot on the page, where a new
        // request may undo what the user accepted.
        if o.status == "approved" {
            why.retain(model::Overlap::on_page);
        }
        if !why.is_empty() {
            let why: Vec<String> = why.iter().map(ToString::to_string).collect();
            lines.push(line(o, &why.join("; ")));
        }
    }
    lines
}

#[tool_handler]
impl ServerHandler for Annotate {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                // Resources and skills: the SKILL.md files compiled into the
                // binary (skills.rs), for hosts that load skills over MCP.
                .enable_resources()
                .enable_skills()
                .build(),
        )
        // Named here: rmcp's from_build_env() reports rmcp's own name and version.
        .with_server_info(Implementation::new("annotate", env!("CARGO_PKG_VERSION")))
        .with_instructions("Call guide first: every other annotate tool refuses until this session has read the guide, through the guide tool or as feedback-loop-skill (the same text).")
    }

    /// Every tool but `guide` waits until the session has read the guide.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.gate(&request.name)?;
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        Self::tool_router().call(call).await
    }

    async fn list_skills(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(ListSkillsResult::with_all_items(skills::list()))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        skills::get(&request.uri)
            .map(GetSkillResult::new)
            .ok_or_else(|| {
                ErrorData::invalid_params(format!("unknown skill {}", request.uri), None)
            })
    }

    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(skills::resources()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        // How a host loads the skill: reading the guide this way counts too.
        if request.uri == GUIDE {
            self.guided.store(true, Ordering::Relaxed);
        }
        let Some(text) = skills::read(&request.uri) else {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource {}", request.uri),
                None,
            ));
        };
        let contents = ResourceContents::text(text, request.uri).with_mime_type("text/markdown");
        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("wait") {
        return wait_cli(&args[2..]).await;
    }
    if args.get(1).map(String::as_str) == Some("pending") {
        pending_cli(&args[2..]);
        return Ok(());
    }
    let annotate = Annotate::new()?;
    let handle = annotate.clone();
    let store_dir = annotate.store.clone();
    // Tells other sessions this one is alive, so its claims stay its own.
    store::prune_leftovers(&store_dir);
    let beat_dir = store_dir.clone();
    let beats = tokio::spawn(async move {
        loop {
            if let Err(e) = store::beat(&beat_dir) {
                eprintln!("annotate: heartbeat failed: {e}");
            }
            tokio::time::sleep(store::BEAT_EVERY).await;
        }
    });
    let service = annotate.serve(stdio()).await?;
    service.waiting().await?;
    // Stopped before its file is removed: a beat in between would put it back.
    beats.abort();
    let _ = beats.await;
    store::stop_beating(&store_dir);
    handle.close_browser().await;
    Ok(())
}

/// The command Claude runs in the background to be pinged when the user sends
/// something for this session: `annotate wait` exits as soon as there is one.
/// With the agent's name when it waits under one.
fn ping_command(store: &std::path::Path, process: u32, agent: Option<&str>) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("annotate"));
    let mut words = vec![
        shell_path(&exe),
        "wait".into(),
        "--dir".into(),
        shell_path(store),
        "--owner".into(),
        process.to_string(),
    ];
    if let Some(agent) = agent {
        words.extend(["--agent".into(), shell_word(agent)]);
    }
    words.join(" ")
}

/// A path as one word of a command line. With forward slashes on Windows: Git
/// Bash reads a backslash as an escape, and Windows takes either.
fn shell_path(path: &std::path::Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        shell_word(&path.replace('\\', "/"))
    } else {
        shell_word(&path)
    }
}

/// One word of a command line, for the shells Claude Code runs commands in.
/// Left bare when every character is plain, so that the line also runs in
/// PowerShell, which reads a quoted program as a string; otherwise in single
/// quotes, where a POSIX shell expands nothing.
fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "_-./:".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// What an open annotation is, and the user's words for it.
fn describe(a: &Annotation) -> (&'static str, &str) {
    match a.follow_up() {
        Some(m) if a.undo_requested() => ("undo requested on", m.text.as_str()),
        Some(m) => ("reply on", m.text.as_str()),
        None => ("new annotation", a.prompt.as_str()),
    }
}

/// What the ping has to report, if anything: a pin that is open for this
/// session (the rules are those of `wait_cli`), or one that a stopped
/// session left unfinished, which nothing else would say.
fn news(dir: &std::path::Path, owner: Option<u32>, agent: Option<&str>) -> Option<[String; 2]> {
    let session_default = owner.map(|pid| format!("agent-{pid}")).unwrap_or_default();
    let all = model::load_all(dir);
    // Process 0 has no claims: without --owner every claim is someone else's.
    let whose = |a: &Annotation| store::owner(dir, &a.id, owner.unwrap_or(0));
    let open = all.iter().find(|a| {
        a.status == "open"
            && (owner.is_none() || !matches!(whose(a), Owner::Other(_)))
            && !a.held_for_other(agent, &session_default, now_millis())
    });
    if let Some(a) = open {
        let (what, said) = describe(a);
        return Some([
            format!("annotate: {what} {}: {said}", a.id),
            "Call the annotate tool wait_for_annotation to pick it up.".into(),
        ]);
    }
    // "doing" with a stale claim: its agent's session stopped halfway.
    let left = all
        .iter()
        .find(|a| a.status == "doing" && matches!(whose(a), Owner::Stale(_)))?;
    Some([
        format!(
            "annotate: {} was left unfinished by a session that stopped: {}",
            left.id, left.prompt
        ),
        "Call the annotate tool wait_for_annotation to take it over.".into(),
    ])
}

/// `annotate wait [--dir <.annotate folder>] [--owner <server pid>] [--agent <name>] [--timeout <seconds>]`:
/// blocks until an annotation is open (new, or the user replied or pressed
/// Undo) or was left unfinished by a session that stopped, prints one line
/// about it and exits 0. With --owner, pins another
/// running session has don't count; with --agent, neither do replies held for
/// another named agent of the session (the rule wait_for_annotation applies),
/// so the ping doesn't fire for a pin its agent would skip.
/// It waits as long as it takes. With --owner it exits 3 once that server has
/// stopped (a reconnect starts a new server, with a ping of its own); with
/// --timeout it exits 2 after that many seconds.
async fn wait_cli(args: &[String]) -> anyhow::Result<()> {
    const USAGE: &str = "usage: annotate wait [--dir <.annotate folder>] [--owner <server pid>] [--agent <name>] [--timeout <seconds>]";
    let (mut dir, mut owner, mut agent, mut timeout) = (None, None, None, None::<u64>);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dir" => dir = it.next().map(PathBuf::from),
            "--owner" => owner = it.next().and_then(|p| p.parse::<u32>().ok()),
            "--agent" => agent = it.next().cloned(),
            "--timeout" => timeout = it.next().and_then(|t| t.parse().ok()),
            other => anyhow::bail!("unknown argument {other}; {USAGE}"),
        }
    }
    let dir = match dir {
        Some(dir) => dir,
        None => match std::env::var_os("ANNOTATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir()?.join(".annotate"),
        },
    };
    let deadline = timeout.map(|t| tokio::time::Instant::now() + Duration::from_secs(t));
    loop {
        if let Some(lines) = news(&dir, owner, agent.as_deref()) {
            lines.iter().for_each(|line| println!("{line}"));
            return Ok(());
        }
        // The server's heartbeat is gone or stood still: its tools are gone
        // too. Right after the machine wakes from sleep the server may not
        // have beaten yet, so look once more before saying so. If it is still
        // wrong, status answers with this same command: starting it costs nothing.
        if let Some(pid) = owner
            && !store::alive(&dir, pid)
            && {
                tokio::time::sleep(Duration::from_secs(10)).await;
                !store::alive(&dir, pid)
            }
        {
            println!(
                "annotate: the annotate server this ping belongs to (process {pid}) has stopped."
            );
            println!(
                "Call the annotate tool status and start its ping_command in the background; if status fails, ask the user to reconnect the server with /mcp."
            );
            std::process::exit(3);
        }
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            println!(
                "annotate: nothing new within {}s",
                timeout.unwrap_or_default()
            );
            std::process::exit(2);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// `annotate pending [--dir <.annotate folder>]`, for Claude Code's
/// UserPromptSubmit hook: one line when pins wait in the annotate window, so
/// they reach Claude with the user's next message even when no ping runs
/// (Claude Code stops background tasks when memory runs low). Silent
/// otherwise, and never fails: a hook that exits 2 would block the prompt.
fn pending_cli(args: &[String]) {
    let mut dir = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--dir" {
            dir = it.next().map(PathBuf::from);
        }
    }
    // Where the server keeps them: $ANNOTATE_DIR, else .annotate in the
    // session's directory (the hook's JSON on stdin says which).
    let Some(dir) = dir
        .or_else(|| std::env::var_os("ANNOTATE_DIR").map(PathBuf::from))
        .or_else(|| hook_cwd().map(|cwd| cwd.join(".annotate")))
    else {
        return;
    };
    if !dir.is_dir() {
        return;
    }
    let open: Vec<Annotation> = model::load_all(&dir)
        .into_iter()
        .filter(|a| a.status == "open")
        .collect();
    if open.is_empty() {
        return;
    }
    let short = |s: &str| {
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        match s.char_indices().nth(80) {
            Some((i, _)) => format!("{}…", &s[..i]),
            None => s,
        }
    };
    let mut shown: Vec<String> = open
        .iter()
        .take(3)
        .map(|a| {
            let (what, said) = describe(a);
            format!("{what} {}: \"{}\"", a.id, short(said))
        })
        .collect();
    if open.len() > 3 {
        shown.push(format!("{} more", open.len() - 3));
    }
    println!(
        "annotate: {} waiting in the annotate window ({}). Call the annotate tool wait_for_annotation (timeout_secs 5) to pick up the ones for this session.",
        if open.len() == 1 {
            "1 pin is".to_string()
        } else {
            format!("{} pins are", open.len())
        },
        shown.join("; ")
    );
}

/// The session's working directory, from the hook's JSON on stdin; else ours.
fn hook_cwd() -> Option<PathBuf> {
    use std::io::{IsTerminal, Read};
    let mut input = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().take(1 << 20).read_to_string(&mut input);
    }
    serde_json::from_str::<Value>(&input)
        .ok()
        .and_then(|v| v.get("cwd")?.as_str().map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tools_wait_until_the_guide_was_read() {
        let server = server_with_pin("gate");
        let refused = server.gate("open_page").unwrap_err();
        assert!(refused.message.contains("guide-gate") && refused.message.contains("open_page"));
        assert!(server.gate("guide").is_ok(), "the way in is never gated");

        let guide = server.guide().await.unwrap();
        assert!(
            texts(&guide).contains("name: feedback-loop-skill"),
            "the guide is the skill's text"
        );
        assert!(server.gate("open_page").is_ok());
    }

    #[test]
    fn a_named_browser_is_used_or_is_an_error() {
        let dir = std::env::temp_dir().join(format!("annotate-browser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (dia, chrome, gone) = (dir.join("Dia"), dir.join("chrome"), dir.join("gone"));
        std::fs::write(&dia, "").unwrap();
        std::fs::write(&chrome, "").unwrap();

        // Named by the user: it wins over what is installed, and is untested.
        let named = pick_browser(Some(dia.clone()), vec![chrome.clone()], || None);
        assert_eq!(named, Ok((dia, Some(Untested::Named))));
        // A wrong path is reported, not passed over for another browser.
        let wrong = pick_browser(Some(gone.clone()), vec![chrome.clone()], || None).unwrap_err();
        assert!(wrong.contains("gone") && wrong.contains("ANNOTATE_BROWSER"));
        // Not named: the first one that is installed.
        let found = pick_browser(None, vec![gone.clone(), chrome.clone()], || None);
        assert_eq!(found, Ok((chrome, None)));
        // Nothing installed: the error says what to do about it.
        let none = pick_browser(None, vec![gone], || None).unwrap_err();
        assert!(none.contains("install") && none.contains("ANNOTATE_BROWSER"));
    }

    #[test]
    fn the_default_browser_is_tried_when_none_is_installed() {
        let dir = std::env::temp_dir().join(format!("annotate-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (vivaldi, chrome, gone) = (dir.join("vivaldi"), dir.join("chrome"), dir.join("gone"));
        // Orion is not Chromium, and no list of the browsers that aren't has it.
        let others = ["firefox", "Safari", "Arc", "Dia", "Orion"].map(|name| dir.join(name));
        for exe in [&vivaldi, &chrome].into_iter().chain(&others) {
            std::fs::write(exe, "").unwrap();
        }

        // An installed browser keeps its place: the default isn't looked up.
        let installed = pick_browser(None, vec![chrome.clone()], || panic!("not asked"));
        assert_eq!(installed, Ok((chrome, None)));
        // None installed: the default browser, as an untested one.
        let default = pick_browser(None, vec![gone.clone()], || Some(vivaldi.clone()));
        assert_eq!(default, Ok((vivaldi, Some(Untested::Default))));
        // Not drivable (Firefox, Safari, Arc, Dia) or gone: the same error as
        // without a default browser.
        for other in others.into_iter().chain([gone.clone()]) {
            let none = pick_browser(None, vec![gone.clone()], || Some(other)).unwrap_err();
            assert!(none.contains("No browser found"));
        }
    }

    /// The lookup runs on the machine that runs the tests. Only macOS is sure
    /// to have a default browser: Safari comes with it.
    #[test]
    fn the_default_browser_is_looked_up() {
        let default = default_browser();
        eprintln!("default browser: {default:?}");
        if cfg!(target_os = "macos") {
            assert!(default.is_some_and(|exe| exe.is_file()));
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_open_command_names_its_executable() {
        let exe = |command| command_executable(command).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            exe(r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --single-argument %1"#),
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".into())
        );
        assert_eq!(
            exe(r#"C:\Program Files\Mozilla Firefox\firefox.exe -osint -url "%1""#),
            Some(r"C:\Program Files\Mozilla Firefox\firefox.exe".into())
        );
        assert_eq!(exe("rundll32 url.dll,FileProtocolHandler %1"), None);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_desktop_entry_names_its_program() {
        let program = |entry| desktop_executable(entry).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            program(
                "[Desktop Entry]\nName=Vivaldi\nExec=/usr/bin/vivaldi-stable %U\n\n[Desktop Action new-window]\nExec=/usr/bin/vivaldi-stable --new-window\n"
            ),
            Some("/usr/bin/vivaldi-stable".into())
        );
        assert_eq!(
            program(
                "Exec=env BAMF_DESKTOP_FILE_HINT=/var/lib/snapd/desktop/applications/chromium_chromium.desktop /snap/bin/chromium %U"
            ),
            Some("/snap/bin/chromium".into())
        );
        assert_eq!(
            program("Exec=\"/opt/My Browser/browser\" %U"),
            Some("/opt/My Browser/browser".into())
        );
        assert_eq!(program("[Desktop Entry]\nName=Nothing to run\n"), None);
    }

    #[test]
    fn chromium_and_brave_are_looked_for_after_chrome_and_edge() {
        let paths: Vec<String> = browser_candidates()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let at = |app: &str| {
            let found = paths.iter().position(|p| p.contains(app));
            found.unwrap_or_else(|| panic!("{app} is looked for"))
        };
        let (chrome, edge) = (at("Google Chrome.app"), at("Microsoft Edge.app"));
        let (chromium, brave) = (at("Chromium.app"), at("Brave Browser.app"));
        assert!(chrome < chromium && edge < chromium && chrome < brave && edge < brave);
    }

    /// Per-user Chrome (LOCALAPPDATA) is still Chrome: Edge comes after it,
    /// wherever Edge is installed.
    #[cfg(windows)]
    #[test]
    fn chrome_is_looked_for_in_every_folder_before_edge() {
        let paths: Vec<String> = browser_candidates()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let last_chrome = paths.iter().rposition(|p| p.contains(r"Google\Chrome"));
        let first_edge = paths.iter().position(|p| p.contains(r"Microsoft\Edge"));
        assert!(last_chrome.is_some() && last_chrome < first_edge);
    }

    /// A server on a throwaway project folder, with one open pin (a-1) that
    /// has HTML, text and an image.
    fn server_with_pin(name: &str) -> Annotate {
        let root =
            std::env::temp_dir().join(format!("annotate-main-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = root.join(".annotate");
        std::fs::create_dir_all(&store).unwrap();
        let server = Annotate::at(root.clone(), store, root.join("profile"));
        let pin: Annotation = serde_json::from_value(json!({
            "id": "a-1", "created": 1, "status": "open", "url": "https://x.test/", "title": "t",
            "prompt": "Make the title blue", "mode": "element",
            "rect": { "x": 0, "y": 0, "width": 1, "height": 1 }, "scroll_x": 0, "scroll_y": 0,
            "viewport_width": 1, "viewport_height": 1, "device_pixel_ratio": 1,
            "selector": "h1.hero", "html": "<h1 class=\"hero\">Welkom</h1>", "text": "Welkom",
            "image": "a-1.webp", "resolution": null
        }))
        .unwrap();
        std::fs::write(server.store.join("a-1.webp"), b"webp").unwrap();
        server.save(&pin).unwrap();
        server
    }

    /// The user's reply in the panel: the pin is open again. Sent long ago, so
    /// it isn't held for the named agent that made the change.
    async fn user_replies(server: &Annotate, reply: &'static str) {
        server
            .update("a-1", move |a| {
                a.messages.push(Message::new("user", reply, 1));
                a.status = "open".into();
            })
            .await
            .unwrap();
    }

    fn texts(result: &CallToolResult) -> String {
        let texts: Vec<&str> = result
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .map(|t| t.text.as_str())
            .collect();
        texts.join("\n")
    }

    fn has_image(result: &CallToolResult) -> bool {
        result.content.iter().any(|c| c.as_image().is_some())
    }

    #[tokio::test]
    async fn a_reply_comes_back_without_what_the_agent_already_has() {
        let server = server_with_pin("reply");
        let first = server.take("a-1", None).await.unwrap().expect("free");
        assert!(
            texts(&first).contains("Welkom") && has_image(&first),
            "the first pickup is the whole pin"
        );

        user_replies(&server, "Navy, not royal blue").await;
        let second = server.take("a-1", None).await.unwrap().expect("ours");
        assert!(texts(&second).contains("Navy, not royal blue"));
        assert!(
            !texts(&second).contains("Welkom") && !has_image(&second),
            "HTML, text and image are not sent twice"
        );

        user_replies(&server, "And bold").await;
        let third = server.take("a-1", None).await.unwrap().expect("ours");
        assert!(texts(&third).contains("And bold"));
        assert!(
            !texts(&third).contains("Navy"),
            "nor is the part of the thread the agent already read"
        );
    }

    #[tokio::test]
    async fn another_agent_of_the_session_gets_the_whole_pin() {
        let server = server_with_pin("other-agent");
        server
            .take("a-1", Some("css"))
            .await
            .unwrap()
            .expect("free");
        user_replies(&server, "Navy, not royal blue").await;
        let other = server.take("a-1", Some("layout")).await.unwrap();
        let other = other.expect("the session's pin");
        assert!(
            texts(&other).contains("Welkom") && has_image(&other),
            "it never had this pin"
        );
    }

    #[tokio::test]
    async fn claude_writing_in_the_thread_does_not_bury_an_unread_reply() {
        let server = server_with_pin("buried");
        server.take("a-1", None).await.unwrap().expect("free");
        user_replies(&server, "Navy, not royal blue").await;
        let say = |message: &str, question| {
            server.reply_annotation(Parameters(ReplyArgs {
                id: "a-1".into(),
                message: message.into(),
                question,
            }))
        };
        let resolve = || {
            server.resolve_annotation(Parameters(ResolveArgs {
                id: "a-1".into(),
                note: None,
            }))
        };
        // Claude says something without having picked the reply up.
        say("Changed to royal blue", None).await.unwrap();
        let refused = resolve().await.unwrap_err();
        assert!(refused.message.contains("Navy, not royal blue"));
        // Nor does a question put the pin on hold over it.
        let refused = say("Which blue?", Some(true)).await.unwrap_err();
        assert!(refused.message.contains("Navy, not royal blue"));
        // Once picked up, it is Claude's to finish.
        server.take("a-1", None).await.unwrap().expect("ours");
        resolve().await.unwrap();
    }

    #[tokio::test]
    async fn a_planted_pin_reaches_no_file_outside_the_store() {
        let server = server_with_pin("planted");
        let secret = server.root.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let mut pin = serde_json::to_value(server.load("a-1").unwrap()).unwrap();
        pin["image"] = "../secret.txt".into();
        std::fs::write(server.store.join("a-1.json"), pin.to_string()).unwrap();
        let id = || Parameters(IdArgs { id: "a-1".into() });
        assert!(!has_image(&server.get_annotation(id()).await.unwrap()));
        server.delete_annotation(id()).await.unwrap();
        assert!(secret.exists() && !server.store.join("a-1.json").exists());
    }

    #[tokio::test]
    async fn an_id_that_names_no_pin_is_refused_and_leaves_no_files() {
        let server = server_with_pin("unknown-id");
        let reply = ReplyArgs {
            id: "a-999".into(),
            message: "x".into(),
            question: None,
        };
        let refused = server
            .reply_annotation(Parameters(reply))
            .await
            .unwrap_err();
        assert!(refused.message.contains("no annotation a-999"));
        let left = std::fs::read_dir(&server.store)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("a-999"));
        assert!(!left);
    }

    #[tokio::test]
    async fn an_undo_says_so_when_git_no_longer_has_the_snapshots() {
        let server = server_with_pin("pruned");
        server
            .update("a-1", |a| {
                a.work.push(model::Work {
                    before: "a".repeat(40),
                    after: "b".repeat(40),
                });
                let undo = Message::new("user", "Undo this change, please.", 1);
                a.messages.push(undo.action("undo"));
            })
            .await
            .unwrap();
        let undo = server.take("a-1", None).await.unwrap().expect("free");
        assert!(texts(&undo).contains("Git no longer has the snapshots"));
        assert!(!texts(&undo).contains("git diff"));
    }

    #[test]
    fn one_session_at_a_time_has_the_window() {
        let profile = std::env::temp_dir().join(format!("annotate-window-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        let first = own_window(&profile).expect("nobody has it");
        let refused = own_window(&profile).unwrap_err();
        assert!(refused.contains("another Claude Code session"));
        // The lock goes with its holder, also when that one is killed.
        drop(first);
        assert!(own_window(&profile).is_ok());
        let _ = std::fs::remove_dir_all(&profile);
    }

    #[tokio::test]
    async fn live_reload_is_not_on_without_a_file_watcher() {
        let server = server_with_pin("unwatched");
        *server.unwatched.lock().unwrap() = Some("no inotify watches left".into());
        server.live.store(false, Ordering::Relaxed);
        let on = |on| server.live_reload(Parameters(LiveArgs { on }));
        let refused = on(Some(true)).await.unwrap_err();
        assert!(refused.message.contains("no inotify watches left"));
        assert!(!server.live.load(Ordering::Relaxed));
        assert!(texts(&on(None).await.unwrap()).contains("Live reload is off"));
    }

    #[test]
    fn the_ping_command_survives_the_shell() {
        let plain = "C:/Users/x/.claude/plugins/annotate.exe";
        assert_eq!(shell_word(plain), plain);
        assert_eq!(shell_word("/home/u/shop$new"), "'/home/u/shop$new'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(r#"x"; rm -rf ~; ""#), r#"'x"; rm -rf ~; "'"#);
        let store = std::path::Path::new("/tmp/my site/.annotate");
        let ping = ping_command(store, 7, Some("front end"));
        assert!(
            ping.ends_with(" wait --dir '/tmp/my site/.annotate' --owner 7 --agent 'front end'")
        );
        // A line that starts with a double quote is a string to PowerShell.
        assert!(!ping.contains('"'));
    }

    #[test]
    fn the_ping_reports_a_pin_that_a_stopped_session_left_unfinished() {
        let server = server_with_pin("abandoned");
        // Process 999999 claimed it, moved it to doing and is gone: no heartbeat.
        let gone = Claim {
            agent: "old".into(),
            process: 999_999,
            at: 1,
        };
        assert!(store::try_claim(&server.store, "a-1", &gone).unwrap());
        store::update(&server.store, "a-1", |a| a.status = "doing".into()).unwrap();
        let lines = news(&server.store, Some(server.process), None).expect("news");
        assert!(lines[0].contains("a-1 was left unfinished"));
        // A pin this session is working on is no news.
        store::release(&server.store, "a-1");
        assert!(store::try_claim(&server.store, "a-1", &server.me(None)).unwrap());
        assert!(news(&server.store, Some(server.process), None).is_none());
    }
}
