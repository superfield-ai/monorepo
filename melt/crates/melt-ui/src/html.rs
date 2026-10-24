//! The server-side HTML renderer for the wire model (UX-C-017).
//!
//! It draws a [`WireMessage`] as a page that works with no script and no wasm. Every text value is
//! escaped. The renderer holds no state and sends nothing back: an action, a form, and a file input
//! carry their `id` in `data-` attributes for the page that hosts them. It is the fallback for any
//! shape a wasm renderer cannot express (see `docs/design/ui.md`).

use crate::wire::{FieldKind, Node, SortDir, StatusTone, Tone, WireMessage};

/// Renders the message as an HTML fragment rooted at `<main>`.
pub fn render_html(msg: &WireMessage) -> String {
    let mut out = String::new();
    node(&msg.root, 1, &mut out);
    out
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

fn tone(t: Tone) -> &'static str {
    match t {
        Tone::Info => "info",
        Tone::Warning => "warning",
        Tone::Error => "error",
    }
}

fn status_tone(t: StatusTone) -> &'static str {
    match t {
        StatusTone::Neutral => "neutral",
        StatusTone::Info => "info",
        StatusTone::Success => "success",
        StatusTone::Warning => "warning",
        StatusTone::Error => "error",
    }
}

fn node(n: &Node, depth: u8, o: &mut String) {
    let h = depth.clamp(1, 6);
    match n {
        Node::Screen { title, children } => {
            o.push_str(&format!("<main><h{h}>{}</h{h}>", esc(title)));
            children.iter().for_each(|c| node(c, depth + 1, o));
            o.push_str("</main>");
        }
        Node::Section { title, children } => {
            o.push_str(&format!("<section><h{h}>{}</h{h}>", esc(title)));
            children.iter().for_each(|c| node(c, depth + 1, o));
            o.push_str("</section>");
        }
        Node::Table {
            id,
            columns,
            rows,
            sort,
            filters,
        } => {
            o.push_str(&format!("<table data-id=\"{}\"><thead><tr>", esc(id)));
            for c in columns {
                let aria = match sort {
                    Some(s) if s.column == c.id => match s.dir {
                        SortDir::Asc => " aria-sort=\"ascending\"",
                        SortDir::Desc => " aria-sort=\"descending\"",
                    },
                    _ => "",
                };
                o.push_str(&format!("<th scope=\"col\"{aria}>{}</th>", esc(&c.label)));
            }
            o.push_str("</tr></thead><tbody>");
            for r in rows {
                o.push_str(&format!("<tr data-row-id=\"{}\">", esc(&r.id)));
                r.cells
                    .iter()
                    .for_each(|c| o.push_str(&format!("<td>{}</td>", esc(c))));
                o.push_str("</tr>");
            }
            o.push_str("</tbody>");
            if !filters.is_empty() {
                let f: Vec<String> = filters
                    .iter()
                    .map(|f| format!("{}={}", esc(&f.column), esc(&f.value)))
                    .collect();
                o.push_str(&format!("<caption>Filtered: {}</caption>", f.join(", ")));
            }
            o.push_str("</table>");
        }
        Node::List { items } => {
            o.push_str("<ol>");
            for i in items {
                o.push_str(&format!(
                    "<li data-id=\"{}\">{}</li>",
                    esc(&i.id),
                    esc(&i.text)
                ));
            }
            o.push_str("</ol>");
        }
        Node::TimelineEntry {
            id,
            at,
            actor,
            title,
            detail,
        } => {
            o.push_str(&format!(
                "<article class=\"timeline-entry\" data-id=\"{}\"><time>{}</time> <b>{}</b> {}",
                esc(id),
                esc(at),
                esc(actor),
                esc(title)
            ));
            if !detail.is_empty() {
                o.push_str(&format!("<p>{}</p>", esc(detail)));
            }
            o.push_str("</article>");
        }
        Node::KeyValue { entries } => {
            o.push_str("<dl>");
            for e in entries {
                o.push_str(&format!(
                    "<dt>{}</dt><dd>{}</dd>",
                    esc(&e.label),
                    esc(&e.value)
                ));
            }
            o.push_str("</dl>");
        }
        Node::Banner { tone: t, text } => {
            let role = if *t == Tone::Error { "alert" } else { "status" };
            o.push_str(&format!(
                "<div class=\"banner {}\" role=\"{role}\">{}</div>",
                tone(*t),
                esc(text)
            ));
        }
        Node::Form {
            id,
            fields,
            submit_label,
        } => {
            o.push_str(&format!("<form data-id=\"{}\">", esc(id)));
            for f in fields {
                let req = if f.required { " required" } else { "" };
                let fid = format!("{}.{}", esc(id), esc(&f.id));
                o.push_str(&format!("<label for=\"{fid}\">{}</label>", esc(&f.label)));
                match &f.kind {
                    FieldKind::Text => o.push_str(&format!(
                        "<input id=\"{fid}\" name=\"{}\" type=\"text\" value=\"{}\"{req}>",
                        esc(&f.id),
                        esc(&f.value)
                    )),
                    FieldKind::Date => o.push_str(&format!(
                        "<input id=\"{fid}\" name=\"{}\" type=\"date\" value=\"{}\"{req}>",
                        esc(&f.id),
                        esc(&f.value)
                    )),
                    FieldKind::Select { options } => {
                        o.push_str(&format!(
                            "<select id=\"{fid}\" name=\"{}\"{req}>",
                            esc(&f.id)
                        ));
                        for opt in options {
                            let sel = if *opt == f.value { " selected" } else { "" };
                            o.push_str(&format!("<option{sel}>{}</option>", esc(opt)));
                        }
                        o.push_str("</select>");
                    }
                }
            }
            o.push_str(&format!(
                "<button type=\"submit\">{}</button></form>",
                esc(submit_label)
            ));
        }
        Node::FileInput { id, label, accept } => {
            o.push_str(&format!(
                "<label>{}<input type=\"file\" data-id=\"{}\" accept=\"{}\"></label>",
                esc(label),
                esc(id),
                esc(&accept.join(","))
            ));
        }
        Node::ActionButton { id, label, primary } => {
            let class = if *primary { " class=\"primary\"" } else { "" };
            o.push_str(&format!(
                "<button type=\"button\" data-action-id=\"{}\"{class}>{}</button>",
                esc(id),
                esc(label)
            ));
        }
        Node::Tabs { id, tabs, selected } => {
            o.push_str(&format!("<div role=\"tablist\" data-id=\"{}\">", esc(id)));
            for (i, t) in tabs.iter().enumerate() {
                o.push_str(&format!(
                    "<button role=\"tab\" aria-selected=\"{}\">{}</button>",
                    i == *selected,
                    esc(t)
                ));
            }
            o.push_str("</div>");
        }
        Node::Status { tone: t, text } => {
            o.push_str(&format!(
                "<span class=\"status {}\" role=\"status\">{}</span>",
                status_tone(*t),
                esc(text)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_every_text_value() {
        let msg = WireMessage::new(Node::Screen {
            title: "<script>x</script>".into(),
            children: vec![Node::ActionButton {
                id: "a\"b".into(),
                label: "Go & stop".into(),
                primary: true,
            }],
        });
        let html = render_html(&msg);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("data-action-id=\"a&quot;b\""));
        assert!(html.contains("Go &amp; stop"));
    }
}
