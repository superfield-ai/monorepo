//! The pinned browser. Chrome for Testing publishes no checksum, so the
//! sha256 below is the one this repository recorded from its first verified
//! download (20 October 2026). `crates/cdp-runner/scripts/install-chrome.sh` downloads the
//! archive, refuses any other digest, and unpacks it under [`cache_dir`].
//! `find_chrome_bin` uses that install before any other browser.

use std::env;
use std::path::PathBuf;

/// The Chrome for Testing version every browser test runs on.
pub const CHROME_VERSION: &str = "151.0.7922.34";

/// SHA-256 of `chrome-linux64.zip` for [`CHROME_VERSION`], as first downloaded and verified.
pub const CHROME_LINUX64_SHA256: &str =
    "ae8736ac28bc69278551500f219fc749575648263c43ec5990749eff43b9fcf8";

/// The archive the pin names.
pub fn download_url() -> String {
    format!(
        "https://storage.googleapis.com/chrome-for-testing-public/{}/linux64/chrome-linux64.zip",
        CHROME_VERSION
    )
}

/// Where the install script unpacks the pinned build: `$CDP_CACHE_DIR` or
/// `~/.cache/cdp-runner`, then `chrome-for-testing/<version>`.
pub fn cache_dir() -> Option<PathBuf> {
    let root = match env::var("CDP_CACHE_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => PathBuf::from(env::var("HOME").ok()?).join(".cache/cdp-runner"),
    };
    Some(root.join("chrome-for-testing").join(CHROME_VERSION))
}

/// The pinned binary, when the install script has run.
pub fn installed_chrome() -> Option<PathBuf> {
    let bin = cache_dir()?.join("chrome-linux64/chrome");
    bin.is_file().then_some(bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pin_names_one_version_and_one_digest() {
        assert_eq!(CHROME_VERSION.split('.').count(), 4);
        assert_eq!(CHROME_LINUX64_SHA256.len(), 64);
        assert!(CHROME_LINUX64_SHA256.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(download_url().contains(CHROME_VERSION));
    }

    #[test]
    fn the_install_script_carries_the_same_pin() {
        let script = std::fs::read_to_string(
            std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("scripts/install-chrome.sh"),
        )
        .expect("crates/cdp-runner/scripts/install-chrome.sh");
        assert!(
            script.contains(CHROME_VERSION),
            "script pins another version"
        );
        assert!(
            script.contains(CHROME_LINUX64_SHA256),
            "script pins another digest"
        );
    }
}
