//! The built web bundle, loaded once at startup and served from memory.
//!
//! The directory is the output of `web/tools/build.ts`: two entry pages, content-hashed scripts and styles,
//! and `csp.json`, which lists the hash of every inline script. This module reads them and refuses to start
//! on a bundle that breaks the rules the Content-Security-Policy depends on.

use std::collections::BTreeMap;
use std::path::Path;

use melt_http::Bytes;

/// The entry page of a signed-in session.
pub const INDEX: &str = "index.html";
/// The entry page of everyone else. It holds the sign-in form and loads no script.
pub const SIGNIN: &str = "signin.html";
const CSP_FILE: &str = "csp.json";
/// The attribute the build puts on the sign-in page's hidden notice. The server turns it on after a failed attempt.
const NOTICE_HIDDEN: &str = "data-notice=\"hidden\"";
const NOTICE_SHOWN: &str = "data-notice=\"shown\" role=\"alert\"";

/// One file of the bundle.
#[derive(Clone)]
pub struct Asset {
    pub content_type: &'static str,
    pub bytes: Bytes,
    /// A name that carries a content hash may be cached for good. Every other name must be revalidated.
    pub immutable: bool,
}

/// The loaded bundle.
pub struct Dist {
    assets: BTreeMap<String, Asset>,
    index: Bytes,
    signin: Bytes,
    signin_failed: Bytes,
    inline_script_hashes: Vec<String>,
}

fn content_type(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1 {
        "js" => Some("text/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "html" => Some("text/html; charset=utf-8"),
        "json" => Some("application/json; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "woff2" => Some("font/woff2"),
        _ => None,
    }
}

/// True for `name-<hash>.ext`, the shape the build gives every script and stylesheet.
fn is_hashed(name: &str) -> bool {
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    stem.rsplit_once('-').is_some_and(|(_, hash)| {
        hash.len() >= 8
            && hash
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

impl Dist {
    /// Read the bundle in `dir`. Errors name the file and the rule it breaks.
    pub fn load(dir: &Path) -> Result<Dist, String> {
        let mut assets = BTreeMap::new();
        let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_file() {
                return Err(format!("{name}: the bundle holds only files"));
            }
            let ct = content_type(&name)
                .ok_or_else(|| format!("{name}: no content type is known for this file"))?;
            let bytes = std::fs::read(entry.path()).map_err(|e| format!("{name}: {e}"))?;
            assets.insert(
                name.clone(),
                Asset {
                    content_type: ct,
                    bytes: Bytes::from(bytes),
                    immutable: is_hashed(&name),
                },
            );
        }
        let take = |assets: &mut BTreeMap<String, Asset>, name: &str| {
            assets
                .remove(name)
                .ok_or_else(|| format!("{name}: the bundle has no such file, run the web build"))
        };
        let index = take(&mut assets, INDEX)?.bytes;
        let signin = take(&mut assets, SIGNIN)?.bytes;
        let csp = take(&mut assets, CSP_FILE)?;
        let csp: serde_json::Value =
            serde_json::from_slice(&csp.bytes).map_err(|e| format!("{CSP_FILE}: {e}"))?;
        let inline_script_hashes: Vec<String> = csp["script-src"]
            .as_array()
            .ok_or_else(|| format!("{CSP_FILE}: no script-src list"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{CSP_FILE}: a hash is not a string"))
            })
            .collect::<Result<_, _>>()?;

        let signin_text =
            std::str::from_utf8(&signin).map_err(|_| format!("{SIGNIN}: not UTF-8"))?;
        if !signin_text.contains(NOTICE_HIDDEN) {
            return Err(format!("{SIGNIN}: no hidden notice ({NOTICE_HIDDEN})"));
        }
        let signin_failed = Bytes::from(signin_text.replacen(NOTICE_HIDDEN, NOTICE_SHOWN, 1));

        // Every script and stylesheet an entry page loads must carry an integrity hash and be in the bundle.
        for page in [&index, &signin] {
            let text = std::str::from_utf8(page).map_err(|_| "an entry page is not UTF-8")?;
            check_references(text, &assets)?;
        }
        Ok(Dist {
            assets,
            index,
            signin,
            signin_failed,
            inline_script_hashes,
        })
    }

    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.get(name)
    }

    pub fn index(&self) -> Bytes {
        self.index.clone()
    }

    pub fn signin(&self, failed: bool) -> Bytes {
        if failed {
            self.signin_failed.clone()
        } else {
            self.signin.clone()
        }
    }

    /// CSP source expressions for inline scripts. Empty unless a page has one.
    pub fn inline_script_hashes(&self) -> &[String] {
        &self.inline_script_hashes
    }
}

/// The value of an attribute in one tag, quoted or not.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let at = tag.find(&format!(" {name}="))? + name.len() + 2;
    let rest = &tag[at..];
    match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next(),
        _ => rest.split([' ', '>']).next(),
    }
}

fn check_references(html: &str, assets: &BTreeMap<String, Asset>) -> Result<(), String> {
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        rest = &rest[open..];
        let end = rest.find('>').map_or(rest.len(), |i| i + 1);
        let tag = &rest[..end];
        rest = &rest[end..];
        let is_script = tag.starts_with("<script");
        let is_sheet = tag.starts_with("<link")
            && (tag.contains("stylesheet") || tag.contains("modulepreload"));
        if !is_script && !is_sheet {
            continue;
        }
        let Some(target) = attr(tag, if is_script { "src" } else { "href" }) else {
            continue;
        };
        if target.contains("://") || target.starts_with("//") {
            return Err(format!(
                "{target}: an entry page loads a file from another origin"
            ));
        }
        let name = target.trim_start_matches("./").trim_start_matches('/');
        if !assets.contains_key(name) {
            return Err(format!(
                "{name}: an entry page loads a file the bundle lacks"
            ));
        }
        if attr(tag, "integrity").is_none_or(|i| !i.starts_with("sha384-")) {
            return Err(format!(
                "{name}: the entry page has no integrity hash for it"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_names_are_recognized() {
        assert!(is_hashed("index-390wstww.js"));
        assert!(is_hashed("melt-telemetry-54d4fe7e.js"));
        assert!(!is_hashed("index.html"));
        assert!(!is_hashed("main.js"));
        assert!(!is_hashed("a-b.js"));
    }

    #[test]
    fn a_script_without_integrity_is_refused() {
        let mut assets = BTreeMap::new();
        assets.insert(
            "index-390wstww.js".to_string(),
            Asset {
                content_type: "text/javascript",
                bytes: Bytes::new(),
                immutable: true,
            },
        );
        let bad = "<head><script type=\"module\" src=\"./index-390wstww.js\"></script></head>";
        assert!(check_references(bad, &assets)
            .unwrap_err()
            .contains("integrity"));
        let good = "<head><script type=\"module\" src=\"./index-390wstww.js\" integrity=\"sha384-x\"></script></head>";
        assert!(check_references(good, &assets).is_ok());
        let foreign = "<script src=\"https://cdn.example/x.js\" integrity=\"sha384-x\"></script>";
        assert!(check_references(foreign, &assets)
            .unwrap_err()
            .contains("another origin"));
    }
}
