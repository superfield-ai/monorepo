//! Steps that select elements by accessibility role and name.
//!
//! Every step asks Chromium's accessibility tree for the element, the way a
//! screen reader would, and then acts on the DOM node behind it with CDP:
//! `DOM.getBoxModel` and `Input.dispatchMouseEvent` to click, `DOM.focus` and
//! `Input.insertText` to type, `DOM.setFileInputFiles` to upload, and
//! `Page.captureScreenshot` for a PNG. Nothing here knows about Wham.

use crate::session::BrowserSession;
use crate::transport::CdpClient;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// An element found by role and name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    /// Chromium's computed role, such as `button` or `textbox`.
    pub role: String,
    /// Chromium's computed accessible name.
    pub name: String,
    /// The element's value, when the role has one (a textbox's text).
    pub value: String,
    /// Role-specific properties (`disabled`, `checked`, `selected`, ...) as name and value strings.
    pub properties: Vec<(String, String)>,
    /// CDP backend node id of the DOM node behind the element.
    pub backend_node_id: i64,
}

impl Element {
    /// The value of the property `name`, if Chromium reported it.
    pub fn property(&self, name: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Why a step failed. `Display` gives the message a test should print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepError {
    /// No exposed element has this role and name. `present` lists what the page has instead.
    NotFound {
        role: String,
        name: String,
        present: Vec<(String, String)>,
    },
    /// The element exists but is not an `<input type=file>`.
    NotAFileInput { role: String, name: String },
    /// The element has no box to click. It is hidden or has no layout.
    NoBox { role: String, name: String },
    /// Chromium refused or did not answer a CDP command.
    Cdp(String),
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StepError::NotFound {
                role,
                name,
                present,
            } => {
                write!(f, "no element with role {role:?} and name {name:?}")?;
                if present.is_empty() {
                    write!(f, "; the page exposes no named elements")
                } else {
                    let mut list: Vec<String> =
                        present.iter().map(|(r, n)| format!("{r} {n:?}")).collect();
                    let more = list.len().saturating_sub(40);
                    list.truncate(40);
                    write!(f, "; the page has: {}", list.join(", "))?;
                    if more > 0 {
                        write!(f, " and {more} more")?;
                    }
                    Ok(())
                }
            }
            StepError::NotAFileInput { role, name } => {
                write!(f, "{role} {name:?} is not an <input type=\"file\">")
            }
            StepError::NoBox { role, name } => {
                write!(
                    f,
                    "{role} {name:?} has no box to click; it is hidden or not laid out"
                )
            }
            StepError::Cdp(msg) => write!(f, "cdp: {msg}"),
        }
    }
}

impl std::error::Error for StepError {}

impl From<String> for StepError {
    fn from(msg: String) -> Self {
        StepError::Cdp(msg)
    }
}

/// How long a `wait_for` step keeps asking before it fails.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(10);

/// The exposed role and name of every node in Chromium's accessibility tree.
///
/// The name is Chromium's computed accessible name. When Chromium computes
/// none, as for a `status`, `listitem`, or `cell` whose role does not take its
/// name from its contents, the name is the node's visible text instead, so a
/// step can still say `("status", "Submitted")`.
fn ax_nodes(cdp: &mut CdpClient) -> Result<Vec<Element>, StepError> {
    cdp.call("Accessibility.enable", "{}")?;
    let resp = cdp.call("Accessibility.getFullAXTree", "{}")?;
    let nodes = resp
        .pointer("/result/nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| StepError::Cdp(format!("no nodes in AX tree: {resp}")))?;
    Ok(elements_from_tree(nodes))
}

fn ax_text(v: Option<&Value>) -> String {
    match v.and_then(|v| v.pointer("/value")) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// The visible text under `id`: its own name if it is text, else its children's, in order.
fn text_content(by_id: &HashMap<&str, &Value>, id: &str, out: &mut Vec<String>) {
    let Some(n) = by_id.get(id) else { return };
    let role = ax_text(n.get("role"));
    if role == "ListMarker" {
        return;
    }
    if role == "StaticText" || role == "InlineTextBox" {
        let t = ax_text(n.get("name"));
        if !t.trim().is_empty() {
            out.push(t.trim().to_string());
        }
        return;
    }
    for child in n["childIds"].as_array().into_iter().flatten() {
        if let Some(child) = child.as_str() {
            text_content(by_id, child, out);
        }
    }
}

fn elements_from_tree(nodes: &[Value]) -> Vec<Element> {
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| n["nodeId"].as_str().map(|id| (id, n)))
        .collect();
    nodes
        .iter()
        .filter_map(|n| {
            let mut e = element_from_ax(n)?;
            if e.name.is_empty() {
                if let Some(id) = n["nodeId"].as_str() {
                    let mut parts = Vec::new();
                    text_content(&by_id, id, &mut parts);
                    e.name = parts.join(" ");
                }
            }
            Some(e)
        })
        .collect()
}

fn element_from_ax(n: &Value) -> Option<Element> {
    if n["ignored"].as_bool().unwrap_or(false) {
        return None;
    }
    let backend_node_id = n["backendDOMNodeId"].as_i64()?;
    let properties: Vec<(String, String)> = n["properties"]
        .as_array()
        .map(|props| {
            props
                .iter()
                .map(|p| {
                    (
                        p["name"].as_str().unwrap_or_default().to_string(),
                        ax_text(p.get("value")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Element {
        role: ax_text(n.get("role")),
        name: ax_text(n.get("name")),
        value: ax_text(n.get("value")),
        properties,
        backend_node_id,
    })
}

fn find(cdp: &mut CdpClient, role: &str, name: &str) -> Result<Element, StepError> {
    let nodes = ax_nodes(cdp)?;
    if let Some(e) = nodes.iter().find(|e| e.role == role && e.name == name) {
        return Ok(e.clone());
    }
    Err(StepError::NotFound {
        role: role.to_string(),
        name: name.to_string(),
        present: nodes
            .into_iter()
            .filter(|e| !e.name.is_empty())
            .map(|e| (e.role, e.name))
            .collect(),
    })
}

/// Center of the element's content box in CSS pixels, after scrolling it into view.
fn center(cdp: &mut CdpClient, element: &Element) -> Result<(f64, f64), StepError> {
    let id = json!({ "backendNodeId": element.backend_node_id }).to_string();
    // Ignore a scroll failure: a node that cannot scroll may still have a box.
    let _ = cdp.call("DOM.scrollIntoViewIfNeeded", &id);
    let resp = cdp
        .call("DOM.getBoxModel", &id)
        .map_err(|_| StepError::NoBox {
            role: element.role.clone(),
            name: element.name.clone(),
        })?;
    let quad = resp
        .pointer("/result/model/content")
        .and_then(|v| v.as_array())
        .filter(|q| q.len() == 8)
        .ok_or_else(|| StepError::NoBox {
            role: element.role.clone(),
            name: element.name.clone(),
        })?;
    let xs: Vec<f64> = quad.iter().step_by(2).filter_map(|v| v.as_f64()).collect();
    let ys: Vec<f64> = quad
        .iter()
        .skip(1)
        .step_by(2)
        .filter_map(|v| v.as_f64())
        .collect();
    Ok((
        xs.iter().sum::<f64>() / xs.len() as f64,
        ys.iter().sum::<f64>() / ys.len() as f64,
    ))
}

fn mouse(cdp: &mut CdpClient, kind: &str, x: f64, y: f64) -> Result<(), StepError> {
    let params = json!({
        "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1,
    })
    .to_string();
    cdp.call("Input.dispatchMouseEvent", &params)?;
    Ok(())
}

impl BrowserSession {
    /// Load `url` and wait until the document is complete.
    pub fn navigate(&mut self, url: &str) -> Result<(), StepError> {
        // A slow browser gets as long to finish loading as to answer a call.
        let load_limit = DEFAULT_WAIT.max(self.ws.call_timeout);
        let mut cdp = CdpClient::new(&mut self.ws);
        cdp.call("Page.navigate", &json!({ "url": url }).to_string())?;
        let start = Instant::now();
        while start.elapsed() < load_limit {
            if cdp.eval_str("document.readyState")? == "complete" {
                // The DOM is loaded once. Every step reads the tree again, so
                // one `DOM.getDocument` is enough to let backend ids resolve.
                cdp.call("DOM.getDocument", "{\"depth\":0}")?;
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(StepError::Cdp(format!("{url} did not finish loading")))
    }

    /// Every element the page exposes to assistive technology, in tree order.
    pub fn elements(&mut self) -> Result<Vec<Element>, StepError> {
        ax_nodes(&mut CdpClient::new(&mut self.ws))
    }

    /// The exposed element with exactly this role and accessible name.
    pub fn query(&mut self, role: &str, name: &str) -> Result<Element, StepError> {
        find(&mut CdpClient::new(&mut self.ws), role, name)
    }

    /// `query`, retried until it succeeds or `timeout` passes. The error is the last `query` error.
    pub fn wait_for(
        &mut self,
        role: &str,
        name: &str,
        timeout: Duration,
    ) -> Result<Element, StepError> {
        let start = Instant::now();
        loop {
            match self.query(role, name) {
                Ok(e) => return Ok(e),
                Err(e) if start.elapsed() >= timeout => return Err(e),
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// Click the center of the element with this role and name.
    pub fn click_element(&mut self, role: &str, name: &str) -> Result<(), StepError> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let element = find(&mut cdp, role, name)?;
        let (x, y) = center(&mut cdp, &element)?;
        mouse(&mut cdp, "mouseMoved", x, y)?;
        mouse(&mut cdp, "mousePressed", x, y)?;
        mouse(&mut cdp, "mouseReleased", x, y)
    }

    /// Focus the element with this role and name, then type `text` as keyboard input.
    pub fn type_into(&mut self, role: &str, name: &str, text: &str) -> Result<(), StepError> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let element = find(&mut cdp, role, name)?;
        cdp.call(
            "DOM.focus",
            &json!({ "backendNodeId": element.backend_node_id }).to_string(),
        )?;
        cdp.call("Input.insertText", &json!({ "text": text }).to_string())?;
        Ok(())
    }

    /// Select `files` in the `<input type="file">` with this role and name, the
    /// way the native picker would (CDP `DOM.setFileInputFiles`). The input's
    /// `change` event fires.
    pub fn upload_files(
        &mut self,
        role: &str,
        name: &str,
        files: &[&Path],
    ) -> Result<(), StepError> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let element = find(&mut cdp, role, name)?;
        let desc = cdp.call(
            "DOM.describeNode",
            &json!({ "backendNodeId": element.backend_node_id }).to_string(),
        )?;
        let is_file_input = desc
            .pointer("/result/node/localName")
            .and_then(|v| v.as_str())
            == Some("input")
            && desc
                .pointer("/result/node/attributes")
                .and_then(|v| v.as_array())
                .map(|attrs| {
                    attrs.chunks(2).any(|kv| {
                        kv[0] == "type" && kv.get(1).and_then(|v| v.as_str()) == Some("file")
                    })
                })
                .unwrap_or(false);
        if !is_file_input {
            return Err(StepError::NotAFileInput {
                role: role.to_string(),
                name: name.to_string(),
            });
        }
        let files: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        cdp.call(
            "DOM.setFileInputFiles",
            &json!({ "backendNodeId": element.backend_node_id, "files": files }).to_string(),
        )?;
        Ok(())
    }

    /// A PNG of the viewport.
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, StepError> {
        let mut cdp = CdpClient::new(&mut self.ws);
        let resp = cdp.call(
            "Page.captureScreenshot",
            "{\"format\":\"png\",\"fromSurface\":true}",
        )?;
        let b64 = resp
            .pointer("/result/data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| StepError::Cdp("screenshot data missing".to_string()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| StepError::Cdp(format!("screenshot decode: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_element_names_role_name_and_what_is_there() {
        let err = StepError::NotFound {
            role: "button".into(),
            name: "Approve".into(),
            present: vec![
                ("button".into(), "Submit".into()),
                ("textbox".into(), "Name".into()),
            ],
        };
        assert_eq!(
            err.to_string(),
            "no element with role \"button\" and name \"Approve\"; the page has: button \"Submit\", textbox \"Name\""
        );
    }

    #[test]
    fn an_unnamed_node_takes_its_visible_text_as_its_name() {
        let tree = vec![
            json!({"nodeId": "1", "backendDOMNodeId": 1, "role": {"value": "listitem"},
                   "name": {"value": ""}, "childIds": ["2", "3"]}),
            json!({"nodeId": "2", "backendDOMNodeId": 2, "role": {"value": "ListMarker"},
                   "name": {"value": "• "}}),
            json!({"nodeId": "3", "backendDOMNodeId": 3, "role": {"value": "StaticText"},
                   "name": {"value": "receiving.csv (20 bytes)"}}),
            json!({"nodeId": "4", "backendDOMNodeId": 4, "role": {"value": "button"},
                   "name": {"value": "Submit"}, "childIds": ["5"]}),
            json!({"nodeId": "5", "backendDOMNodeId": 5, "role": {"value": "StaticText"},
                   "name": {"value": "Go"}}),
        ];
        let names: Vec<(String, String)> = elements_from_tree(&tree)
            .into_iter()
            .map(|e| (e.role, e.name))
            .collect();
        assert_eq!(
            names[0],
            (
                "listitem".to_string(),
                "receiving.csv (20 bytes)".to_string()
            )
        );
        // A computed name wins over the text.
        assert_eq!(names[3], ("button".to_string(), "Submit".to_string()));
    }

    #[test]
    fn an_ignored_node_or_one_without_a_dom_node_is_not_an_element() {
        assert!(element_from_ax(&json!({"ignored": true, "backendDOMNodeId": 1})).is_none());
        assert!(element_from_ax(&json!({"role": {"value": "none"}})).is_none());
        let e = element_from_ax(&json!({
            "backendDOMNodeId": 7,
            "role": {"type": "role", "value": "textbox"},
            "name": {"type": "computedString", "value": "Owner"},
            "value": {"type": "string", "value": "ops"},
            "properties": [{"name": "focusable", "value": {"type": "boolean", "value": true}}]
        }))
        .unwrap();
        assert_eq!(
            (e.role.as_str(), e.name.as_str(), e.value.as_str()),
            ("textbox", "Owner", "ops")
        );
        assert_eq!(e.property("focusable"), Some("true"));
        assert_eq!(e.backend_node_id, 7);
    }
}
