//! The MCP App: an interactive view of a wish list or the shopping list, for hosts that show
//! MCP Apps (the `io.modelcontextprotocol/ui` extension). Hosts that don't simply use the
//! tools' text and structured content.

use rmcp::model::*;

use crate::AppState;

pub const EXTENSION_ID: &str = "io.modelcontextprotocol/ui";
pub const MIME_TYPE: &str = "text/html;profile=mcp-app";
/// Bump the version when the app changes in a way old hosts' caches mustn't keep.
pub const URI: &str = "ui://wishful-thinking/wishes-v1.html";

const HTML: &str = include_str!("app.html");

/// `_meta` for tools that show the app.
pub fn tool_meta() -> MetaObject {
    let mut m = MetaObject::new();
    m.0.insert("ui".into(), serde_json::json!({ "resourceUri": URI }));
    m
}

/// `_meta` for tools the app must not call by itself (ones that delete or cancel things): only
/// the model may, after asking the person.
pub fn model_only() -> MetaObject {
    let mut m = MetaObject::new();
    m.0.insert("ui".into(), serde_json::json!({ "visibility": ["model"] }));
    m
}

/// `_meta.ui` for the app's resource: pictures may load from our own site only, so viewers'
/// browsers never contact stores (pictures not stored yet show a placeholder).
fn resource_meta(state: &AppState) -> MetaObject {
    let domains: Vec<String> = state.config.base_url.iter().cloned().collect();
    let mut m = MetaObject::new();
    m.0.insert(
        "ui".into(),
        serde_json::json!({
            "csp": { "resourceDomains": domains },
            "prefersBorder": true,
        }),
    );
    m
}

pub fn resource(state: &AppState) -> Resource {
    Resource::new(URI, "wish-list-view")
        .with_title("Wish list")
        .with_description("Interactive wish list and shopping list")
        .with_mime_type(MIME_TYPE)
        .with_meta(resource_meta(state))
}

pub fn contents(state: &AppState) -> ResourceContents {
    ResourceContents::text(HTML, URI)
        .with_mime_type(MIME_TYPE)
        .with_meta(resource_meta(state))
}
