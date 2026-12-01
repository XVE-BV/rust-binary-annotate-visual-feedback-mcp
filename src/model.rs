//! What gets stored: one JSON file (plus a WebP) per annotation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
}

impl Message {
    pub fn new(from: &str, text: impl Into<String>, at: u64) -> Self {
        Self {
            from: from.into(),
            text: text.into(),
            at,
            action: None,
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
    /// Git tree of the project when Claude picked this up, and when it marked
    /// it done: the diff between them is Claude's change, for an undo.
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub after: Option<String>,
}

impl Annotation {
    /// True when the user answered and Claude hasn't seen it yet.
    pub fn is_follow_up(&self) -> bool {
        self.status == "open" && self.messages.last().is_some_and(|m| m.from == "user")
    }

    /// The user pressed Undo on Claude's change.
    pub fn undo_requested(&self) -> bool {
        self.is_follow_up()
            && self.messages.last().and_then(|m| m.action.as_deref()) == Some("undo")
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

/// Every annotation in a store folder, oldest first. Unreadable files are skipped.
pub fn load_all(store: &std::path::Path) -> Vec<Annotation> {
    let mut list: Vec<Annotation> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|raw| serde_json::from_str(&raw).ok())
        .collect();
    list.sort_by_key(|a: &Annotation| a.created);
    list
}

/// Pages are matched without their #fragment.
pub fn page_key(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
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
    use serde_json::json;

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
}
