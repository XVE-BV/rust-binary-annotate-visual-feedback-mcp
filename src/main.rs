//! annotate: an MCP server (stdio) that opens a Chrome/Edge window with an
//! overlay. The user drags a rectangle (or clicks an element) and types a
//! prompt; Claude Code reads the annotations, with a WebP crop, over MCP, and
//! can inspect, screenshot, highlight and resize the page to check its work.
//! stdout carries JSON-RPC only, so all diagnostics go to stderr.
//!
//! Storage: annotations in `<project>/.annotate/` (the directory Claude Code
//! starts the server in, or $ANNOTATE_DIR); the browser profile, with its
//! logins, is shared across projects in the user's local data directory.

use std::{path::PathBuf, sync::Arc, time::Duration};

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
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};

const OVERLAY_JS: &str = include_str!("overlay.js");
const INSPECT_JS: &str = include_str!("inspect.js");
/// Isolated script world: the page's own JS can't see or break the overlay.
const WORLD: &str = "annotate";
const BINDING: &str = "__annotate";
/// Sent to the opened site so it can add source hints (see the WordPress mu-plugin).
const COOKIE: &str = "annotate";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Annotation {
    id: String,
    created: u64,
    /// "open" (new), "doing" (Claude picked it up) or "done".
    status: String,
    url: String,
    title: String,
    prompt: String,
    /// "area" (dragged rectangle) or "element" (clicked).
    mode: String,
    /// Rectangle in viewport CSS pixels, as drawn.
    rect: Rect,
    scroll_x: f64,
    scroll_y: f64,
    viewport_width: f64,
    viewport_height: f64,
    device_pixel_ratio: f64,
    selector: String,
    html: String,
    text: String,
    /// Source hints the site put in data-annotate-* attributes, nearest first,
    /// plus the page-level context (template, theme, post).
    #[serde(default)]
    source: Value,
    /// Key computed styles of the selected element.
    #[serde(default)]
    styles: Value,
    image: Option<String>,
    resolution: Option<String>,
}

/// What the overlay sends through the binding.
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "ref")]
    client_ref: String,
    url: String,
    title: String,
    prompt: String,
    mode: String,
    rect: Rect,
    scroll_x: f64,
    scroll_y: f64,
    viewport_width: f64,
    viewport_height: f64,
    device_pixel_ratio: f64,
    selector: String,
    html: String,
    text: String,
    #[serde(default)]
    source: Value,
    #[serde(default)]
    styles: Value,
}

struct Session {
    _browser: Browser,
    page: Page,
}

#[derive(Clone)]
struct Annotate {
    session: Arc<Mutex<Option<Session>>>,
    /// Annotation JSON and WebP files.
    store: PathBuf,
    /// Browser profile (logins), shared by every project.
    profile: PathBuf,
    /// Wakes wait_for_annotation when a new annotation arrives.
    arrived: Arc<Notify>,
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
    /// "open" (default), "doing", "done" or "all"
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
    /// What was changed, shown to the user
    note: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ClearArgs {
    /// Only annotations on this page
    url: Option<String>,
    /// Only annotations with this status: "open", "doing" or "done"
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

/// Pages are matched without their #fragment.
fn page_key(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// The most specific source hint: the nearest data-annotate-source, else the page template.
fn where_from(source: &Value) -> Option<String> {
    source["chain"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|hint| hint["source"].as_str())
        .or_else(|| source["page"]["template_source"].as_str())
        .map(str::to_owned)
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
        let store = match std::env::var_os("ANNOTATE_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => std::env::current_dir()?.join(".annotate"),
        };
        std::fs::create_dir_all(&store)?;
        let profile = dirs::data_local_dir()
            .ok_or_else(|| anyhow::anyhow!("no local data dir"))?
            .join("xve-annotate")
            .join("profile");
        Ok(Self {
            session: Arc::new(Mutex::new(None)),
            store,
            profile,
            arrived: Arc::new(Notify::new()),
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
        let mut list: Vec<Annotation> = std::fs::read_dir(&self.store)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|raw| serde_json::from_str(&raw).ok())
            .collect();
        list.sort_by_key(|a| a.created);
        list
    }

    /// Full annotation as text, plus its image.
    fn content(&self, a: &Annotation) -> Result<Vec<ContentBlock>, ErrorData> {
        let mut content = vec![ContentBlock::text(
            serde_json::to_string_pretty(a).map_err(internal)?,
        )];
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

    /// Hands the overlay the pins for the page it shows (it renders them from this attribute).
    async fn push_pins(&self, page: &Page) {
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
                    "width": a.rect.width, "height": a.rect.height,
                })
            })
            .collect();
        let Ok(attr) = serde_json::to_string(&pins) else {
            return;
        };
        if let Err(e) = Self::signal(page, "pins", Some(&attr)).await {
            eprintln!("annotate: pin update failed: {}", e.message);
        }
    }

    async fn push_current(&self) {
        if let Ok(page) = self.current().await {
            self.push_pins(&page).await;
        }
    }

    /// Marks an open annotation as picked up ("doing") and returns it in full.
    async fn claim(&self, mut a: Annotation) -> Result<CallToolResult, ErrorData> {
        if a.status == "open" {
            a.status = "doing".into();
            self.save(&a)?;
            self.push_current().await;
        }
        Ok(CallToolResult::success(self.content(&a)?))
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

        // Every page load: show that page's pins again.
        let mut loads = page
            .event_listener::<EventLoadEventFired>()
            .await
            .map_err(internal)?;
        let (this, p) = (self.clone(), page.clone());
        tokio::spawn(async move {
            while loads.next().await.is_some() {
                this.push_pins(&p).await;
            }
        });

        *guard = Some(Session {
            _browser: browser,
            page: page.clone(),
        });
        Ok(page)
    }

    /// Messages from the overlay: a new annotation, or "clear" from the trash button.
    async fn on_binding(&self, page: &Page, raw: &str) -> anyhow::Result<()> {
        let msg: Value = serde_json::from_str(raw)?;
        if msg["type"] == "clear" {
            let url = msg["url"].as_str().unwrap_or_default();
            self.remove_where(|a| page_key(&a.url) == page_key(url));
            self.push_pins(page).await;
            return Ok(());
        }
        self.capture(page, raw).await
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
        };
        self.save(&a).map_err(|e| anyhow::anyhow!(e.message))?;
        self.push_pins(page).await;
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
        description = "Opens a page in the annotate browser window (Chrome/Edge with its own profile; launched on first use). There the user clicks Annotate or presses Alt+A, drags a rectangle or clicks an element, and types what to change. Then call wait_for_annotation."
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
        description = "Waits until the user sends an annotation from the annotate window, then returns the oldest open one in full (prompt, page, selector, HTML, source hints, styles, image of the area) and marks it as being worked on (its pin turns amber). Returns immediately when one is already waiting. After making the change, call resolve_annotation, then call this again for the next one."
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
        description = "Lists annotations: id, status, page, prompt, CSS selector and the most specific source hint. Defaults to open ones."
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
            .map(|a| json!({ "id": a.id, "status": a.status, "url": a.url, "prompt": a.prompt, "selector": a.selector, "source": where_from(&a.source) }))
            .collect();
        Ok(text(serde_json::to_string_pretty(&rows).map_err(internal)?))
    }

    #[tool(
        description = "Returns one annotation in full - prompt, page URL, rectangle, viewport, CSS selector, HTML and text of the selected element, source hints, computed styles - plus a WebP image of the selected area as the user saw it. Marks an open one as being worked on."
    )]
    async fn get_annotation(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let a = self.load(&args.id)?;
        self.claim(a).await
    }

    #[tool(
        description = "Marks an annotation as done after the change is made; its pin turns green in the annotate window."
    )]
    async fn resolve_annotation(
        &self,
        Parameters(args): Parameters<ResolveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut a = self.load(&args.id)?;
        a.status = "done".into();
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
        description = "Shows where annotations are stored, whether the annotate window is open and on which page, and how many annotations are open, in progress and done."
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
                "storage": self.store, "browser_profile": self.profile, "window_open": page.is_some(), "page": page,
                "annotations": { "open": count("open"), "doing": count("doing"), "done": count("done") },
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
    let service = Annotate::new()?.serve(stdio()).await?;
    service.waiting().await?;
    // Give the browser handler a moment to close cleanly.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_key_ignores_the_fragment() {
        assert_eq!(
            page_key("https://site.test/about/#team"),
            "https://site.test/about/"
        );
        assert_eq!(page_key("https://site.test/"), "https://site.test/");
    }

    #[test]
    fn where_from_prefers_the_nearest_source_hint() {
        let source = json!({
            "chain": [
                { "block": "core/paragraph" },
                { "block": "core/post-content", "source": "database: post 1 content" },
                { "block": "core/template-part", "source": "parts/footer.html" }
            ],
            "page": { "template_source": "templates/home.html" }
        });
        assert_eq!(
            where_from(&source).as_deref(),
            Some("database: post 1 content")
        );
    }

    #[test]
    fn where_from_falls_back_to_the_page_template() {
        let source = json!({ "chain": [{ "block": "core/group" }], "page": { "template_source": "templates/home.html" } });
        assert_eq!(where_from(&source).as_deref(), Some("templates/home.html"));
        assert_eq!(where_from(&Value::Null), None);
    }

    #[test]
    fn annotations_from_older_versions_still_load() {
        // Saved before source hints and styles existed: those fields default.
        let raw = r#"{"id":"a-1","created":1,"status":"open","url":"https://x.test/","title":"t","prompt":"p",
            "mode":"area","rect":{"x":0,"y":0,"width":10,"height":10},"scroll_x":0,"scroll_y":0,
            "viewport_width":800,"viewport_height":600,"device_pixel_ratio":1,"selector":"body",
            "html":"","text":"","image":null,"resolution":null}"#;
        let a: Annotation = serde_json::from_str(raw).expect("old annotation parses");
        assert!(a.source.is_null() && a.styles.is_null());
    }
}
