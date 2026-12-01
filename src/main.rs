//! annotate: an MCP server (stdio) that opens a Chrome/Edge window with an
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
mod snapshot;
mod watch;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
            Viewport,
        },
    },
    cdp::js_protocol::runtime::{AddBindingParams, EventBindingCalled},
    page::ScreenshotParams,
};
use futures::StreamExt;
use model::{Annotation, Message, Payload, Rect, page_key, where_from};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};

const OVERLAY_JS: &str = include_str!("overlay.js");
const INSPECT_JS: &str = include_str!("inspect.js");
/// Isolated script world: the page's own JS can't see or break the overlay.
const WORLD: &str = "annotate";
const BINDING: &str = "__annotate";
/// Sent to the opened site so it can add source hints (see the WordPress mu-plugin).
const COOKIE: &str = "annotate";
/// Re-requests every stylesheet, so CSS changes show without a reload.
const CSS_SWAP_JS: &str = "(() => { const v = Date.now(); for (const l of document.querySelectorAll('link[rel=\"stylesheet\"]')) { const u = new URL(l.href); u.searchParams.set('annotate-v', v); l.href = u.href; } })()";

struct Session {
    _browser: Browser,
    page: Page,
    /// Dropping it stops live reload.
    _watcher: Option<notify::RecommendedWatcher>,
}

#[derive(Clone)]
struct Annotate {
    session: Arc<Mutex<Option<Session>>>,
    /// Project folder: watched for live reload.
    root: PathBuf,
    /// Annotation JSON and WebP files.
    store: PathBuf,
    /// Browser profile (logins), shared by every project.
    profile: PathBuf,
    /// Wakes wait_for_annotation when a new annotation or reply arrives.
    arrived: Arc<Notify>,
    /// Live reload on code changes (the ⟳ button / live_reload tool).
    live: Arc<AtomicBool>,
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

fn internal(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s.into())])
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn browser_executable() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(var) {
            let base = PathBuf::from(base);
            candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        }
    }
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
    candidates.into_iter().find(|p| p.exists())
}

impl Annotate {
    fn new() -> anyhow::Result<Self> {
        let root = std::env::current_dir()?;
        let store = match std::env::var_os("ANNOTATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => root.join(".annotate"),
        };
        std::fs::create_dir_all(&store)?;
        let profile = dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("no local data dir"))?
            .join("xve-annotate")
            .join("profile");
        Ok(Self {
            session: Arc::new(Mutex::new(None)),
            root,
            store,
            profile,
            arrived: Arc::new(Notify::new()),
            live: Arc::new(AtomicBool::new(true)),
        })
    }

    fn load(&self, id: &str) -> Result<Annotation, ErrorData> {
        let raw = std::fs::read_to_string(self.store.join(format!("{id}.json")))
            .map_err(|_| ErrorData::invalid_params(format!("no annotation {id}"), None))?;
        serde_json::from_str(&raw).map_err(internal)
    }

    fn save(&self, a: &Annotation) -> Result<(), ErrorData> {
        std::fs::write(
            self.store.join(format!("{}.json", a.id)),
            serde_json::to_string_pretty(a).map_err(internal)?,
        )
        .map_err(internal)
    }

    /// All annotations, oldest first.
    fn all(&self) -> Vec<Annotation> {
        model::load_all(&self.store)
    }

    /// Deletes an annotation's JSON and image.
    fn remove(&self, a: &Annotation) {
        let _ = std::fs::remove_file(self.store.join(format!("{}.json", a.id)));
        if let Some(image) = &a.image {
            let _ = std::fs::remove_file(self.store.join(image));
        }
    }

    /// Deletes every annotation matching `pick`; returns how many.
    fn remove_where(&self, pick: impl Fn(&Annotation) -> bool) -> usize {
        let doomed: Vec<Annotation> = self.all().into_iter().filter(|a| pick(a)).collect();
        doomed.iter().for_each(|a| self.remove(a));
        doomed.len()
    }

    /// Full annotation as text, plus its image. A user reply is called out first.
    fn content(&self, a: &Annotation) -> Result<Vec<ContentBlock>, ErrorData> {
        let mut content = Vec::new();
        if a.undo_requested() {
            let how = match (&a.baseline, &a.after) {
                (Some(before), Some(after)) => format!(
                    " Your change is the difference between two git trees of the project: review it with `git diff {before} {after}`. From the project root, `git diff {before} {after} | git apply -R --check` tells whether it reverses cleanly; if so, run it without --check. If not, a later change touched the same files: revert only this change's lines by hand and keep the later work. Undo any database changes you made too. Then call resolve_annotation again."
                ),
                _ => " Revert the files and any database changes you made for it (your note in messages says what). Then call resolve_annotation again.".to_string(),
            };
            content.push(ContentBlock::text(format!(
                "Undo requested on {}: the user wants your change reverted.{how}",
                a.id
            )));
        } else if a.is_follow_up() {
            let reply = a
                .messages
                .last()
                .map(|m| m.text.as_str())
                .unwrap_or_default();
            content.push(ContentBlock::text(format!(
                "Follow-up on {}: the user replied \"{reply}\". The whole thread is in messages.",
                a.id
            )));
        }
        content.push(ContentBlock::text(
            serde_json::to_string_pretty(a).map_err(internal)?,
        ));
        if let Some(image) = &a.image
            && let Ok(bytes) = std::fs::read(self.store.join(image))
        {
            content.push(ContentBlock::image(B64.encode(bytes), "image/webp"));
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

    /// Sets (or with None removes) a data-annotate-* attribute on <html>; the overlay reacts to it.
    async fn signal(page: &Page, name: &str, value: Option<&str>) -> Result<(), ErrorData> {
        let js = match value {
            Some(v) => format!(
                "document.documentElement.setAttribute('data-annotate-{name}', {})",
                serde_json::to_string(v).map_err(internal)?
            ),
            None => format!("document.documentElement.removeAttribute('data-annotate-{name}')"),
        };
        page.evaluate(js).await.map_err(internal)?;
        Ok(())
    }

    /// A short notice above the dock, e.g. "Updated: style.css".
    async fn toast(page: &Page, message: &str) {
        let value = json!({ "text": message, "at": now_millis() }).to_string();
        let _ = Self::signal(page, "toast", Some(&value)).await;
    }

    async fn inspect_on(page: &Page, selector: &str) -> Result<Option<Value>, ErrorData> {
        let js = format!(
            "({INSPECT_JS})({})",
            serde_json::to_string(selector).map_err(internal)?
        );
        page.evaluate(js)
            .await
            .map_err(internal)?
            .into_value::<Option<Value>>()
            .map_err(internal)
    }

    /// Hands the overlay what it shows for this page: pins (with their threads)
    /// and whether live reload is on.
    async fn push_state(&self, page: &Page) {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        let pins: Vec<Value> = self
            .all()
            .into_iter()
            .filter(|a| page_key(&a.url) == page_key(&url))
            .enumerate()
            .map(|(i, a)| {
                json!({
                    "id": a.id, "n": i + 1, "status": a.status, "prompt": a.prompt, "mode": a.mode,
                    "selector": a.selector, "x": a.rect.x + a.scroll_x, "y": a.rect.y + a.scroll_y,
                    "width": a.rect.width, "height": a.rect.height, "messages": a.messages,
                    "where": where_from(&a.source),
                })
            })
            .collect();
        let Ok(attr) = serde_json::to_string(&pins) else {
            return;
        };
        if let Err(e) = Self::signal(page, "pins", Some(&attr)).await {
            eprintln!("annotate: pin update failed: {}", e.message);
        }
        let live = if self.live.load(Ordering::Relaxed) {
            "1"
        } else {
            "0"
        };
        let _ = Self::signal(page, "live", Some(live)).await;
    }

    async fn push_current(&self) {
        if let Ok(page) = self.current().await {
            self.push_state(&page).await;
        }
    }

    /// Marks an open annotation as picked up ("doing") and returns it in full.
    async fn claim(&self, mut a: Annotation) -> Result<CallToolResult, ErrorData> {
        let content = self.content(&a)?;
        if a.status == "open" {
            a.status = "doing".into();
            // The project as it was before Claude's change, for an undo. Kept from
            // the first pickup: follow-ups and undos compare against the original.
            if a.baseline.is_none() {
                let root = self.root.clone();
                a.baseline = tokio::task::spawn_blocking(move || snapshot::tree(&root))
                    .await
                    .ok()
                    .flatten();
            }
            self.save(&a)?;
            self.push_current().await;
        }
        Ok(CallToolResult::success(content))
    }

    /// Screenshot with the overlay hidden, so pins don't end up in the picture.
    async fn screenshot_clean(page: &Page, params: ScreenshotParams) -> Result<Vec<u8>, ErrorData> {
        Self::signal(page, "hidden", Some("1")).await?;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let shot = page.screenshot(params).await.map_err(internal);
        Self::signal(page, "hidden", None).await?;
        shot
    }

    /// Launches the browser on first use, never at server start: Claude Code
    /// starts plugin servers every session and a window each time would annoy.
    async fn page(&self) -> Result<Page, ErrorData> {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            return Ok(s.page.clone());
        }
        let exe = browser_executable().ok_or_else(|| internal("Chrome or Edge not found"))?;
        let config = BrowserConfig::builder()
            .chrome_executable(exe)
            .with_head()
            .respect_https_errors()
            .viewport(None)
            .window_size(1400, 950)
            .user_data_dir(&self.profile)
            .build()
            .map_err(internal)?;
        let (browser, mut handler) = Browser::launch(config).await.map_err(internal)?;
        tokio::spawn(async move { while handler.next().await.is_some() {} });

        let page = browser.new_page("about:blank").await.map_err(internal)?;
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

        // Live reload. A watcher that can't start only costs live reload.
        let watcher = match watch::watch(&self.root) {
            Ok((watcher, mut batches)) => {
                let (this, p) = (self.clone(), page.clone());
                tokio::spawn(async move {
                    while let Some(changed) = batches.recv().await {
                        this.on_files_changed(&p, changed).await;
                    }
                });
                Some(watcher)
            }
            Err(e) => {
                eprintln!("annotate: live reload unavailable: {e}");
                None
            }
        };

        *guard = Some(Session {
            _browser: browser,
            page: page.clone(),
            _watcher: watcher,
        });
        Ok(page)
    }

    /// Code changed: swap stylesheets for CSS-only changes, reload otherwise.
    /// Waits while the user is typing a prompt or reply, so nothing is lost.
    async fn on_files_changed(&self, page: &Page, changed: Vec<PathBuf>) {
        if !self.live.load(Ordering::Relaxed) {
            return;
        }
        for _ in 0..240 {
            let busy = page
                .evaluate("document.documentElement.hasAttribute('data-annotate-busy')")
                .await
                .ok()
                .and_then(|r| r.into_value::<bool>().ok())
                .unwrap_or(false);
            if !busy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let mut names: Vec<String> = changed
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
            .collect();
        names.dedup();
        let more = names.len().saturating_sub(3);
        names.truncate(3);
        let label = if more > 0 {
            format!("{} and {more} more", names.join(", "))
        } else {
            names.join(", ")
        };
        if changed.iter().all(|p| watch::is_css(p)) {
            let _ = page.evaluate(CSS_SWAP_JS).await;
        } else if let Err(e) = page.reload().await {
            eprintln!("annotate: reload failed: {e}");
            return;
        }
        Self::toast(page, &format!("Updated: {label}")).await;
    }

    /// Messages from the overlay: a new annotation, a reply in a pin's thread,
    /// the live-reload switch, or "clear" from the trash button.
    async fn on_binding(&self, page: &Page, raw: &str) -> anyhow::Result<()> {
        let msg: Value = serde_json::from_str(raw)?;
        match msg["type"].as_str() {
            Some("clear") => {
                let url = msg["url"].as_str().unwrap_or_default();
                self.remove_where(|a| page_key(&a.url) == page_key(url));
                self.push_state(page).await;
            }
            Some("image") => {
                // The side panel shows the annotation's screenshot; sent on demand
                // because a few hundred KB per pin would make every pin update heavy.
                let a = self
                    .load(msg["id"].as_str().unwrap_or_default())
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                if let Some(image) = &a.image {
                    let bytes = tokio::fs::read(self.store.join(image)).await?;
                    let value = json!({ "id": a.id, "src": format!("data:image/webp;base64,{}", B64.encode(bytes)) });
                    Self::signal(page, "image", Some(&value.to_string()))
                        .await
                        .map_err(|e| anyhow::anyhow!(e.message))?;
                }
            }
            Some("live") => {
                self.live
                    .store(msg["on"].as_bool().unwrap_or(true), Ordering::Relaxed);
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
                    let mut a = self.load(id).map_err(|e| anyhow::anyhow!(e.message))?;
                    let mut message = Message::new("user", reply, now_millis());
                    if undo {
                        message = message.action("undo");
                    }
                    a.messages.push(message);
                    // Back in Claude's queue as a follow-up.
                    a.status = "open".into();
                    self.save(&a).map_err(|e| anyhow::anyhow!(e.message))?;
                    self.push_state(page).await;
                    self.arrived.notify_waiters();
                }
            }
            Some("approve") => {
                let mut a = self
                    .load(msg["id"].as_str().unwrap_or_default())
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                a.messages
                    .push(Message::new("user", "Looks good.", now_millis()).action("approve"));
                a.status = "approved".into();
                self.save(&a).map_err(|e| anyhow::anyhow!(e.message))?;
                self.push_state(page).await;
            }
            _ => self.capture(page, raw).await?,
        }
        Ok(())
    }

    async fn capture(&self, page: &Page, raw: &str) -> anyhow::Result<()> {
        let p: Payload = serde_json::from_str(raw)?;
        let id = format!("a-{}", now_millis());
        // Clip is in document coordinates: viewport rect plus scroll offset.
        let clip = Viewport {
            x: (p.rect.x + p.scroll_x).max(0.0),
            y: (p.rect.y + p.scroll_y).max(0.0),
            width: p.rect.width.max(1.0),
            height: p.rect.height.max(1.0),
            scale: 1.0,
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

        let a = Annotation {
            id: id.clone(),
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
            image: Some(image),
            resolution: None,
            messages: Vec::new(),
            baseline: None,
            after: None,
        };
        self.save(&a).map_err(|e| anyhow::anyhow!(e.message))?;
        self.push_state(page).await;
        // The overlay hid itself for the screenshot; this tells it to come back.
        Self::signal(page, "ack", Some(&p.client_ref))
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
        self.arrived.notify_waiters();
        Ok(())
    }
}

#[tool_router]
impl Annotate {
    #[tool(
        description = "Opens a page in the annotate browser window (Chrome/Edge with its own profile; launched on first use). There the user clicks Annotate or presses Alt+A, drags a rectangle or clicks an element, and types what to change. Then call wait_for_annotation. Code changes in the project reload the page live."
    )]
    async fn open_page(
        &self,
        Parameters(args): Parameters<OpenPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let page = self.page().await?;
        // Lets the site add source hints for this window only (see data-annotate-* attributes).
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
        page.goto(&args.url).await.map_err(internal)?;
        Ok(text(format!(
            "Opened {} in the annotate window. Ask the user to annotate (Annotate button or Alt+A; drag an area or click an element, type the change, Ctrl+Enter), then call wait_for_annotation.",
            args.url
        )))
    }

    #[tool(
        description = "Waits until the user sends an annotation, or replies in a pin's thread, then returns the oldest open one in full (prompt, conversation, page, selector, HTML, source hints, styles, image of the area) and marks it as being worked on (amber pin). Returns immediately when one is already waiting. Use reply_annotation to say what you're doing or to ask something; after the change, call resolve_annotation, then call this again for the next one."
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
            if let Some(a) = self.all().into_iter().find(|a| a.status == "open") {
                return self.claim(a).await;
            }
            if tokio::time::timeout_at(deadline, arrived).await.is_err() {
                return Ok(text(
                    "No new annotation yet. Call wait_for_annotation again to keep waiting.",
                ));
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
                        "source": where_from(&a.source), "messages": a.messages.len() })
            })
            .collect();
        Ok(text(serde_json::to_string_pretty(&rows).map_err(internal)?))
    }

    #[tool(
        description = "Returns one annotation in full - prompt, conversation, page URL, rectangle, viewport, CSS selector, HTML and text of the selected element, source hints, computed styles - plus a WebP image of the selected area as the user saw it. Marks an open one as being worked on."
    )]
    async fn get_annotation(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let a = self.load(&args.id)?;
        self.claim(a).await
    }

    #[tool(
        description = "Writes to the user in an annotation's thread (they see it when they open the pin): what you're doing, or a question. With question=true the pin turns purple until the user answers; the answer comes back through wait_for_annotation as a follow-up."
    )]
    async fn reply_annotation(
        &self,
        Parameters(args): Parameters<ReplyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut a = self.load(&args.id)?;
        a.messages
            .push(Message::new("claude", args.message, now_millis()));
        let question = args.question.unwrap_or(false);
        if question {
            a.status = "waiting".into();
        }
        self.save(&a)?;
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
        description = "Marks an annotation as done after the change is made; its pin turns green and the note appears in its thread. The user then accepts it (approved) or presses Undo, which comes back through wait_for_annotation with how to revert."
    )]
    async fn resolve_annotation(
        &self,
        Parameters(args): Parameters<ResolveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut a = self.load(&args.id)?;
        a.status = "done".into();
        // The project after Claude's change: with the baseline, the exact diff to undo.
        let root = self.root.clone();
        a.after = tokio::task::spawn_blocking(move || snapshot::tree(&root))
            .await
            .ok()
            .flatten();
        if let Some(note) = &args.note {
            a.messages
                .push(Message::new("claude", note.clone(), now_millis()));
        }
        a.resolution = args.note;
        self.save(&a)?;
        self.push_current().await;
        Ok(text(format!("{} marked done.", a.id)))
    }

    #[tool(description = "Deletes an annotation and its image, e.g. a test or a duplicate.")]
    async fn delete_annotation(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let a = self.load(&args.id)?;
        self.remove(&a);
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
        let n = self.remove_where(|a| {
            args.url
                .as_deref()
                .is_none_or(|u| page_key(&a.url) == page_key(u))
                && args.status.as_deref().is_none_or(|s| a.status == s)
        });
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
            self.live.store(on, Ordering::Relaxed);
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
        let mut label = "visible page".to_string();
        if let Some(selector) = &args.selector {
            page.evaluate(format!(
                "document.querySelector({})?.scrollIntoView({{block: 'center'}})",
                serde_json::to_string(selector).map_err(internal)?
            ))
            .await
            .map_err(internal)?;
            let info = Self::inspect_on(&page, selector).await?.ok_or_else(|| {
                ErrorData::invalid_params(format!("no element matches {selector}"), None)
            })?;
            let r: Rect = serde_json::from_value(info["rect"].clone()).map_err(internal)?;
            params = params.clip(Viewport {
                x: r.x,
                y: r.y,
                width: r.width.max(1.0),
                height: r.height.max(1.0),
                scale: 1.0,
            });
            label = selector.clone();
        } else if args.full_page.unwrap_or(false) {
            params = params.full_page(true);
            label = "full page".into();
        }
        let bytes = Self::screenshot_clean(&page, params.build()).await?;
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
        let info = Self::inspect_on(&page, &args.selector)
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
        page.evaluate(format!(
            "document.querySelector({})?.scrollIntoView({{block: 'center'}})",
            serde_json::to_string(&args.selector).map_err(internal)?
        ))
        .await
        .map_err(internal)?;
        let value =
            json!({ "selector": args.selector, "message": args.message, "at": now_millis() })
                .to_string();
        Self::signal(&page, "highlight", Some(&value)).await?;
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
        description = "Shows where annotations are stored, whether the annotate window is open and on which page, whether live reload is on, and how many annotations are open, in progress, waiting for the user and done."
    )]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        let all = self.all();
        let count = |s: &str| all.iter().filter(|a| a.status == s).count();
        let page = match self.current().await {
            Ok(p) => p.url().await.ok().flatten(),
            Err(_) => None,
        };
        Ok(text(
            serde_json::to_string_pretty(&json!({
                "storage": self.store, "watching": self.root, "browser_profile": self.profile,
                "window_open": page.is_some(), "page": page, "live_reload": self.live.load(Ordering::Relaxed),
                "annotations": { "open": count("open"), "doing": count("doing"), "waiting": count("waiting"), "done": count("done"), "approved": count("approved") },
                "ping_command": ping_command(&self.store),
                "version": env!("CARGO_PKG_VERSION"),
            }))
            .map_err(internal)?,
        ))
    }
}

#[tool_handler]
impl ServerHandler for Annotate {}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("wait") {
        return wait_cli(&args[2..]).await;
    }
    let service = Annotate::new()?.serve(stdio()).await?;
    service.waiting().await?;
    // Give the browser handler a moment to close cleanly.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// The command Claude runs in the background to be pinged when the user sends
/// something: `annotate wait` exits as soon as an annotation is open.
fn ping_command(store: &std::path::Path) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("annotate"));
    format!("\"{}\" wait --dir \"{}\"", exe.display(), store.display())
}

/// `annotate wait [--dir <.annotate folder>] [--timeout <seconds>]`: blocks until
/// an annotation is open (new, or the user replied or pressed Undo), prints one
/// line about it and exits 0. Exits 2 after the timeout (default an hour).
async fn wait_cli(args: &[String]) -> anyhow::Result<()> {
    let (mut dir, mut timeout) = (None, 3600u64);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dir" => dir = it.next().map(PathBuf::from),
            "--timeout" => timeout = it.next().and_then(|t| t.parse().ok()).unwrap_or(timeout),
            other => anyhow::bail!(
                "unknown argument {other}; usage: annotate wait [--dir <.annotate folder>] [--timeout <seconds>]"
            ),
        }
    }
    let dir = match dir {
        Some(dir) => dir,
        None => match std::env::var_os("ANNOTATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir()?.join(".annotate"),
        },
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
    loop {
        if let Some(a) = model::load_all(&dir)
            .into_iter()
            .find(|a| a.status == "open")
        {
            let what = if a.undo_requested() {
                "undo requested on".to_string()
            } else if a.is_follow_up() {
                "reply on".to_string()
            } else {
                "new annotation".to_string()
            };
            let said = match a.messages.last() {
                Some(m) if a.is_follow_up() => m.text.as_str(),
                _ => a.prompt.as_str(),
            };
            println!("annotate: {what} {}: {said}", a.id);
            println!("Call the annotate tool wait_for_annotation to pick it up.");
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            println!("annotate: nothing new within {timeout}s");
            std::process::exit(2);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
