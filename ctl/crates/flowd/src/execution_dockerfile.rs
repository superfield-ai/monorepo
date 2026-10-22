// The confined builder's recipe parsing and image-tag hashing, split out of
// `execution.rs` (included there with `include!`) to keep that file under
// the repository's 2000-line ceiling. Same module, same visibility.

/// Parse the recipe's `FROM [--platform=<p>] <image> [AS <name>]` and the
/// exec-form `ENTRYPOINT ["a", "b"]` line — the provenance inputs a pinned
/// digest alone cannot prove (§7.1: "A pinned resulting image digest alone
/// does not prove that an approved recipe, context, base image, entrypoint,
/// or test command produced the result").
fn parse_dockerfile(
    recipe: &[u8],
    default_platform: &str,
) -> Option<(String, String, Vec<String>)> {
    let text = std::str::from_utf8(recipe).ok()?;
    let mut base_image = None;
    let mut platform = default_platform.to_string();
    let mut entrypoint = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if base_image.is_none() {
            if let Some(rest) = line
                .strip_prefix("FROM")
                .or_else(|| line.strip_prefix("from"))
                .map(str::trim_start)
            {
                let mut tokens = rest.split_whitespace();
                while let Some(token) = tokens.next() {
                    if let Some(value) = token.strip_prefix("--platform=") {
                        platform = value.to_string();
                    } else if token == "--platform" {
                        if let Some(value) = tokens.next() {
                            platform = value.to_string();
                        }
                    } else if token.eq_ignore_ascii_case("as") {
                        break;
                    } else {
                        base_image = Some(token.to_string());
                        break;
                    }
                }
            }
            continue;
        }
        if entrypoint.is_empty() {
            if let Some(rest) = line
                .strip_prefix("ENTRYPOINT")
                .or_else(|| line.strip_prefix("entrypoint"))
                .map(str::trim_start)
            {
                if let Some(args) = parse_exec_form(rest) {
                    entrypoint = args;
                }
            }
        }
    }
    Some((base_image?, platform, entrypoint))
}

/// Parse `["a", "b"]` — the exec form Dockerfile entrypoint.
fn parse_exec_form(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    if !s.starts_with('[') || !s.ends_with(']') {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut args = Vec::new();
    for part in split_quoted(inner) {
        args.push(part);
    }
    Some(args)
}

fn split_quoted(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_string {
                    in_string = false;
                    out.push(std::mem::take(&mut current));
                } else {
                    in_string = true;
                }
            }
            '\\' if in_string => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ',' if !in_string => {
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    out.push(trimmed);
                }
                current.clear();
            }
            _ if in_string => current.push(c),
            _ => current.push(c),
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        out.push(trimmed);
    }
    out
}

/// FNV-1a, 64-bit — content-addressing the built image tag by the recipe
/// bytes, the same non-cryptographic choice `forge_sandbox::resolve_image`
/// already makes (a tag needs to change when the recipe does, not to resist
/// forgery).
fn fnv1a(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
