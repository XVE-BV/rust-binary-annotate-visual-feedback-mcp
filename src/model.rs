//! What gets stored: one JSON file (plus a WebP) per annotation.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// One entry in an annotation's conversation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    /// "claude" or "user"
    pub from: String,
    pub text: String,
    pub at: u64,
    /// What the user asked for with a button: "approve" or "undo".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// When an agent picked up the pin with this user message (ms): the
    /// panel shows ✓ for a message that is saved, ✓✓ once it is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<u64>,
}

impl Message {
    pub fn new(from: &str, text: impl Into<String>, at: u64) -> Self {
        Self {
            from: from.into(),
            text: text.into(),
            at,
            action: None,
            read_at: None,
        }
    }

    pub fn action(mut self, action: &str) -> Self {
        self.action = Some(action.into());
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Annotation {
    pub id: String,
    pub created: u64,
    /// "open" (new, or the user replied), "doing" (Claude is on it),
    /// "waiting" (Claude asked the user something), "done" (Claude says it's
    /// done; the user checks it) or "approved" (the user accepted it).
    pub status: String,
    pub url: String,
    pub title: String,
    pub prompt: String,
    /// "area" (dragged rectangle) or "element" (clicked).
    pub mode: String,
    /// Rectangle in viewport CSS pixels, as drawn.
    pub rect: Rect,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub device_pixel_ratio: f64,
    pub selector: String,
    pub html: String,
    pub text: String,
    /// Source hints the site put in data-annotate-* attributes, nearest first,
    /// plus the page-level context (template, theme, post).
    #[serde(default)]
    pub source: Value,
    /// Key computed styles of the selected element.
    #[serde(default)]
    pub styles: Value,
    pub image: Option<String>,
    pub resolution: Option<String>,
    /// The conversation after the prompt: Claude's status and questions, the user's replies.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// Git tree of the project when Claude first picked this up, and when it
    /// last marked it done (kept for pins from before `work` existed).
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub after: Option<String>,
    /// Git tree at the start of the current stretch of work (the latest pickup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked_up: Option<String>,
    /// Each stretch of work on this pin, pickup to resolve, as the trees before
    /// and after it. Undo reverses these, newest first; whatever changed in the
    /// project between two stretches (a commit, other edits) is in none of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<Work>,
    /// The agent that has (or had) it; the live claim is in `<id>.claim`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// When the agent first picked it up and last marked it done (ms): with
    /// several agents, the windows show whose work a diff may contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<u64>,
    /// Files the change touched (git diff --name-only baseline after).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Annotations an agent marked as conflicting, duplicate, depending, related.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
}

/// One stretch of work on a pin: the project's git trees at pickup and at resolve.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Work {
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub id: String,
    /// "conflicts", "duplicates", "depends_on", "blocks" or "related"
    pub relation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Relations an agent can set, and what the other side then gets.
pub fn inverse(relation: &str) -> Option<&'static str> {
    match relation {
        "conflicts" => Some("conflicts"),
        "duplicates" => Some("duplicates"),
        "related" => Some("related"),
        "depends_on" => Some("blocks"),
        "blocks" => Some("depends_on"),
        _ => None,
    }
}

/// How long a reply or Undo waits for the named agent that worked on the pin,
/// before any agent of the session may take it (that one may be finished).
pub const REPLY_HELD_MS: u64 = 60_000;

impl Annotation {
    /// The pin as the file `<id>.json` may describe it; None when the file
    /// names another id (a copy, a file someone put there). The store folder
    /// can come with a cloned project, so what a file says about other files
    /// and about git is checked here, once, for every reader: the image is
    /// `<id>.webp` or nothing, and the trees are git object ids. No path and
    /// no git option written in a file is ever used.
    pub fn checked(mut self, id: &str) -> Option<Self> {
        if self.id != id || !crate::store::valid_id(id) {
            return None;
        }
        let own_image = format!("{id}.webp");
        self.image = self.image.filter(|image| *image == own_image);
        let tree = |id: &String| crate::snapshot::is_tree_id(id);
        self.baseline = self.baseline.filter(tree);
        self.after = self.after.filter(tree);
        self.picked_up = self.picked_up.filter(tree);
        self.work.retain(|w| tree(&w.before) && tree(&w.after));
        Some(self)
    }

    /// Whether `caller`, a named agent in the session that has this pin, should
    /// leave this reply or Undo to the named agent that worked on the pin, for
    /// now. Unnamed callers, and pins of the session's default agent, are never held.
    pub fn held_for_other(&self, caller: Option<&str>, session_default: &str, now: u64) -> bool {
        let (Some(caller), Some(owner)) = (caller, self.agent.as_deref()) else {
            return false;
        };
        owner != caller
            && owner != session_default
            && self
                .follow_up()
                .is_some_and(|m| now < m.at.saturating_add(REPLY_HELD_MS))
    }

    /// The user's latest reply or Undo that no agent has been given yet, on a
    /// pin that waits for one. A pickup is what makes it read: Claude writing
    /// in the thread after it does not, so it stays a follow-up until then.
    pub fn follow_up(&self) -> Option<&Message> {
        let unread = |m: &&Message| m.from == "user" && m.read_at.is_none();
        (self.status == "open")
            .then(|| self.messages.iter().rev().find(unread))
            .flatten()
    }

    /// True when the user answered and Claude hasn't seen it yet.
    pub fn is_follow_up(&self) -> bool {
        self.follow_up().is_some()
    }

    /// The user pressed Undo on Claude's change.
    pub fn undo_requested(&self) -> bool {
        self.follow_up().and_then(|m| m.action.as_deref()) == Some("undo")
    }

    /// The pin for an agent that was given it before: which one it is, and
    /// the messages after the first `given`.
    pub fn since(&self, given: usize) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "url": self.url,
            "prompt": self.prompt,
            "selector": self.selector,
            "source": where_from(&self.source),
            "earlier_messages": given.min(self.messages.len()),
            "messages": self.messages.iter().skip(given).collect::<Vec<_>>(),
        })
    }

    /// Adds or replaces the link to `other`; relation "none" removes it.
    pub fn set_link(&mut self, other: &str, relation: &str, note: Option<String>) {
        self.links.retain(|l| l.id != other);
        if relation != "none" {
            self.links.push(Link {
                id: other.into(),
                relation: relation.into(),
                note,
            });
        }
    }

    /// Whether `other` was being worked on while this one's change was made, by
    /// any agent, this one included: the window runs from the first pickup to
    /// the last resolve, so a follow-up done after other pins spans their edits,
    /// and this one's diff may contain them.
    pub fn worked_alongside(&self, other: &Annotation) -> bool {
        let (Some(start), Some(end)) = (self.claimed_at, self.done_at) else {
            return false;
        };
        other.id != self.id
            && other.claimed_at.is_some_and(|t| t < end)
            && other.done_at.is_none_or(|t| t > start)
    }

    /// Why `other` may overlap or contradict this one. Empty when there's no sign of it.
    pub fn overlap_with(&self, other: &Annotation) -> Vec<Overlap> {
        let mut why = Vec::new();
        if other.id == self.id {
            return why;
        }
        if page_key(&self.url) == page_key(&other.url) {
            // `b` is `a` or an ancestor of it: a prefix that ends where a selector
            // part ends ("div > p" is not a prefix of "div > pre").
            let nested = |a: &str, b: &str| {
                !b.is_empty()
                    && a.strip_prefix(b).is_some_and(|rest| {
                        rest.is_empty() || rest.starts_with([' ', '.', '#', ':', '['])
                    })
            };
            if nested(&self.selector, &other.selector) || nested(&other.selector, &self.selector) {
                why.push(Overlap::Element);
            } else if self.doc_rect_overlaps(other) {
                why.push(Overlap::Area);
            }
        }
        let mine = where_from(&self.source);
        if let Some(source) = &mine
            && where_from(&other.source).as_ref() == Some(source)
        {
            why.push(Overlap::Source(source.clone()));
        }
        let shared: Vec<String> = other
            .files
            .iter()
            .filter(|f| self.files.contains(f) || mine.as_ref() == Some(*f))
            .cloned()
            .collect();
        if !shared.is_empty() {
            why.push(Overlap::Files(shared));
        }
        why
    }

    fn doc_rect_overlaps(&self, other: &Annotation) -> bool {
        let (ax, ay) = (self.rect.x + self.scroll_x, self.rect.y + self.scroll_y);
        let (bx, by) = (other.rect.x + other.scroll_x, other.rect.y + other.scroll_y);
        ax < bx + other.rect.width
            && bx < ax + self.rect.width
            && ay < by + other.rect.height
            && by < ay + self.rect.height
    }
}

/// A sign that two annotations may overlap or contradict each other.
#[derive(Debug, PartialEq)]
pub enum Overlap {
    /// The same element, or one inside the other.
    Element,
    /// Overlapping areas on the same page.
    Area,
    /// The same source hint (template, part, pattern file).
    Source(String),
    /// Files both changes touched.
    Files(Vec<String>),
}

impl Overlap {
    /// At the same spot on the page, as opposed to the same code.
    pub fn on_page(&self) -> bool {
        matches!(self, Self::Element | Self::Area)
    }
}

impl std::fmt::Display for Overlap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Element => f.write_str("same element, or one inside the other"),
            Self::Area => f.write_str("overlapping area on the page"),
            Self::Source(source) => write!(f, "same source: {source}"),
            Self::Files(files) => write!(f, "changed the same files: {}", files.join(", ")),
        }
    }
}

/// A new annotation as the overlay sends it through the binding.
#[derive(Deserialize)]
pub struct Payload {
    #[serde(rename = "ref")]
    pub client_ref: String,
    pub url: String,
    pub title: String,
    pub prompt: String,
    pub mode: String,
    pub rect: Rect,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    pub device_pixel_ratio: f64,
    pub selector: String,
    pub html: String,
    pub text: String,
    #[serde(default)]
    pub source: Value,
    #[serde(default)]
    pub styles: Value,
}

/// Every annotation in a store folder, oldest first. Files that can't be read,
/// or that don't describe their own pin (see `Annotation::checked`), are skipped.
pub fn load_all(store: &std::path::Path) -> Vec<Annotation> {
    let mut list: Vec<Annotation> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension()? != "json" {
                return None;
            }
            let raw = std::fs::read_to_string(&path).ok()?;
            let a: Annotation = serde_json::from_str(&raw).ok()?;
            a.checked(path.file_stem()?.to_str()?)
        })
        .collect();
    list.sort_by_key(|a: &Annotation| a.created);
    list
}

/// What counts as one page: the URL without its #fragment, which only names
/// a spot on it. Unless the fragment is a route (`#/cart`, `#!/cart`): a
/// single-page app with a hash router shows another page there.
pub fn page_key(url: &str) -> &str {
    match url.split_once('#') {
        Some((_, route)) if route.starts_with('/') || route.starts_with("!/") => url,
        Some((page, _)) => page,
        None => url,
    }
}

/// The most specific source hint: the nearest data-annotate-source, else the page template.
pub fn where_from(source: &Value) -> Option<String> {
    source["chain"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|hint| hint["source"].as_str())
        .or_else(|| source["page"]["template_source"].as_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_key_ignores_the_fragment_unless_it_is_a_route() {
        assert_eq!(
            page_key("https://site.test/about/#team"),
            "https://site.test/about/"
        );
        assert_eq!(page_key("https://site.test/"), "https://site.test/");
        // A hash router: each route is a page of its own.
        assert_eq!(
            page_key("https://app.test/#/cart"),
            "https://app.test/#/cart"
        );
        assert_eq!(
            page_key("https://app.test/#!/cart"),
            "https://app.test/#!/cart"
        );
        assert_ne!(
            page_key("https://app.test/#/cart"),
            page_key("https://app.test/#/checkout")
        );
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
        // Saved before source hints, styles and messages existed: those fields default.
        let raw = r#"{"id":"a-1","created":1,"status":"open","url":"https://x.test/","title":"t","prompt":"p",
            "mode":"area","rect":{"x":0,"y":0,"width":10,"height":10},"scroll_x":0,"scroll_y":0,
            "viewport_width":800,"viewport_height":600,"device_pixel_ratio":1,"selector":"body",
            "html":"","text":"","image":null,"resolution":null}"#;
        let a: Annotation = serde_json::from_str(raw).expect("old annotation parses");
        assert!(a.source.is_null() && a.styles.is_null() && a.messages.is_empty());
        assert!(!a.is_follow_up());
    }

    #[test]
    fn a_user_reply_makes_an_open_follow_up() {
        let raw = r#"{"id":"a-1","created":1,"status":"open","url":"u","title":"t","prompt":"p","mode":"area",
            "rect":{"x":0,"y":0,"width":1,"height":1},"scroll_x":0,"scroll_y":0,"viewport_width":1,
            "viewport_height":1,"device_pixel_ratio":1,"selector":"b","html":"","text":"","image":null,
            "resolution":null,"messages":[{"from":"claude","text":"Which one?","at":1},{"from":"user","text":"The left one","at":2}]}"#;
        let a: Annotation = serde_json::from_str(raw).unwrap();
        assert!(a.is_follow_up());
    }

    fn pin(id: &str, selector: &str, x: f64, source: &str) -> Annotation {
        serde_json::from_value(json!({
            "id": id, "created": 1, "status": "open", "url": "https://x.test/#top", "title": "t",
            "prompt": "p", "mode": "element", "rect": { "x": x, "y": 10.0, "width": 100.0, "height": 40.0 },
            "scroll_x": 0.0, "scroll_y": 0.0, "viewport_width": 800.0, "viewport_height": 600.0,
            "device_pixel_ratio": 1.0, "selector": selector, "html": "", "text": "",
            "source": { "chain": [{ "source": source }] }, "image": null, "resolution": null
        }))
        .unwrap()
    }

    #[test]
    fn overlap_by_element_area_source_and_changed_files() {
        let title = pin("a-1", "main > h2 > a", 0.0, "patterns/query-loop.php");
        let heading = pin("a-2", "main > h2", 500.0, "patterns/other.php");
        let why = |a: &Annotation, b: &Annotation| -> Vec<String> {
            a.overlap_with(b).iter().map(ToString::to_string).collect()
        };
        assert_eq!(
            why(&title, &heading),
            ["same element, or one inside the other"]
        );
        // A selector that merely starts with the same text is a different element.
        let pre = pin("a-9", "main > h2x", 2000.0, "");
        assert!(why(&pre, &heading).is_empty());

        let beside = pin("a-3", "main > p", 50.0, "patterns/query-loop.php");
        assert_eq!(
            why(&title, &beside),
            [
                "overlapping area on the page",
                "same source: patterns/query-loop.php"
            ]
        );

        // The case from testing: different pins, different source hints, but both
        // changes went into the same stylesheet. Only the touched files show it.
        let (mut menu, mut post) = (
            pin("a-4", "header a", 900.0, "parts/header.html"),
            pin("a-5", "footer a", 0.0, "parts/footer.html"),
        );
        menu.files = vec!["mu-plugins/test.css".into()];
        post.files = vec!["mu-plugins/test.css".into(), "mu-plugins/test.php".into()];
        assert_eq!(
            why(&post, &menu),
            ["changed the same files: mu-plugins/test.css"]
        );
        assert!(post.overlap_with(&post).is_empty());
    }

    #[test]
    fn overlapping_work_windows_count_whoever_did_them() {
        let (mut mine, mut theirs) = (pin("a-1", "a", 0.0, ""), pin("a-2", "b", 0.0, ""));
        (mine.agent, mine.claimed_at, mine.done_at) = (Some("one".into()), Some(100), Some(200));
        (theirs.agent, theirs.claimed_at) = (Some("two".into()), Some(150));
        assert!(
            mine.worked_alongside(&theirs),
            "still busy while mine finished"
        );
        // The bug this replaces: the same agent did a-2 between a-1's first
        // pickup and a later resolve of a follow-up, so a-1's diff holds a-2.
        theirs.agent = Some("one".into());
        theirs.done_at = Some(160);
        assert!(
            mine.worked_alongside(&theirs),
            "same agent, inside the window"
        );
        theirs.done_at = Some(90);
        theirs.claimed_at = Some(50);
        assert!(!mine.worked_alongside(&theirs), "done before mine started");
        theirs.claimed_at = Some(250);
        theirs.done_at = None;
        assert!(
            !mine.worked_alongside(&theirs),
            "started after mine was done"
        );
    }

    #[test]
    fn a_reply_waits_a_minute_for_the_named_agent_that_made_the_change() {
        let mut a = pin("a-1", "a", 0.0, "");
        a.agent = Some("frontend".into());
        a.messages.push(Message::new("user", "bolder", 1_000));
        let soon = 1_000 + REPLY_HELD_MS - 1;
        assert!(
            a.held_for_other(Some("backend"), "agent-7", soon),
            "another named agent waits"
        );
        assert!(
            !a.held_for_other(Some("frontend"), "agent-7", soon),
            "its own agent takes it"
        );
        assert!(
            !a.held_for_other(None, "agent-7", soon),
            "an unnamed caller is never held"
        );
        assert!(
            !a.held_for_other(Some("backend"), "agent-7", 1_000 + REPLY_HELD_MS),
            "after a minute anyone may"
        );
        a.agent = Some("agent-7".into());
        assert!(
            !a.held_for_other(Some("backend"), "agent-7", soon),
            "the session's default agent holds nothing"
        );
        a.agent = Some("frontend".into());
        a.status = "done".into();
        assert!(
            !a.held_for_other(Some("backend"), "agent-7", soon),
            "only replies are held"
        );
    }

    #[test]
    fn set_link_replaces_and_removes() {
        let mut a = pin("a-1", "a", 0.0, "");
        a.set_link("a-2", "related", None);
        a.set_link("a-2", "conflicts", Some("blue vs red".into()));
        assert_eq!(a.links.len(), 1);
        assert_eq!(a.links[0].relation, "conflicts");
        a.set_link("a-2", "none", None);
        assert!(a.links.is_empty());
        assert_eq!(inverse("depends_on"), Some("blocks"));
        assert_eq!(inverse("nonsense"), None);
    }
}
