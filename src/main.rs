use std::{env, net::SocketAddr, path::PathBuf, process::Stdio, sync::Arc};

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Path as RoutePath, State},
    http::{header, HeaderMap, Method, Request, Response, StatusCode},
    routing::{any, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncWriteExt, process::Command};

const MAX_REQUEST_BYTES: usize = 100 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    root: PathBuf,
    token: String,
    git_backend: PathBuf,
}

#[derive(Deserialize)]
struct CreateRepo {
    owner: String,
    name: String,
}

#[derive(Serialize)]
struct RepoCreated {
    git_path: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::var("PLATFORM_DATA_DIR").unwrap_or_else(|_| "data".into()));
    let token = env::var("PLATFORM_TOKEN").map_err(|_| "PLATFORM_TOKEN is required")?;
    if token.len() < 32 {
        return Err("PLATFORM_TOKEN must be at least 32 characters".into());
    }
    let bind: SocketAddr = env::var("PLATFORM_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8080".into())
        .parse()?;
    if !bind.ip().is_loopback() {
        return Err("this development server only binds to loopback".into());
    }
    let git_exec_path = Command::new("git").arg("--exec-path").output().await?;
    if !git_exec_path.status.success() {
        return Err("git --exec-path failed".into());
    }
    let git_backend =
        PathBuf::from(String::from_utf8(git_exec_path.stdout)?.trim()).join("git-http-backend");
    if !git_backend.is_file() {
        return Err("git-http-backend is unavailable".into());
    }
    tokio::fs::create_dir_all(root.join("repos")).await?;
    let root = root.canonicalize()?;
    let state = Arc::new(AppState {
        root,
        token,
        git_backend,
    });
    let app = Router::new()
        .route("/health", any(health))
        .route("/v1/repos", post(create_repo))
        .route("/git/*path", any(git_transport))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!("platform development server listening on http://{bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health() -> StatusCode {
    StatusCode::OK
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some(candidate) = value.strip_prefix("Bearer ") else {
        return false;
    };
    // Both inputs are secret-sized. Compare every byte before deciding.
    let mut difference = candidate.len() ^ token.len();
    for (a, b) in candidate.bytes().zip(token.bytes()) {
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

async fn create_repo(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(input): Json<CreateRepo>,
) -> Result<(StatusCode, Json<RepoCreated>), StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !valid_component(&input.owner) || !valid_component(&input.name) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let owner_dir = state.root.join("repos").join(&input.owner);
    tokio::fs::create_dir_all(&owner_dir)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let repo = owner_dir.join(format!("{}.git", input.name));
    if repo.exists() {
        return Err(StatusCode::CONFLICT);
    }
    let result = Command::new("git")
        .args(["init", "--bare", "--initial-branch=main", "--"])
        .arg(&repo)
        .output()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !result.status.success() {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    // git-http-backend otherwise disables receive-pack for unauthenticated CGI.
    let result = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "http.receivepack", "true"])
        .output()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !result.status.success() {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok((
        StatusCode::CREATED,
        Json(RepoCreated {
            git_path: format!("/git/{}/{}.git", input.owner, input.name),
        }),
    ))
}

async fn git_transport(
    State(state): State<Arc<AppState>>,
    RoutePath(path): RoutePath<String>,
    request: Request<Body>,
) -> Result<Response<Body>, StatusCode> {
    if !authorized(request.headers(), &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (owner, rest) = path.split_once('/').ok_or(StatusCode::NOT_FOUND)?;
    let (repo_with_suffix, _) = rest.split_once('/').ok_or(StatusCode::NOT_FOUND)?;
    let repo = repo_with_suffix
        .strip_suffix(".git")
        .ok_or(StatusCode::NOT_FOUND)?;
    if !valid_component(owner) || !valid_component(repo) {
        return Err(StatusCode::NOT_FOUND);
    }
    if !state
        .root
        .join("repos")
        .join(owner)
        .join(repo_with_suffix)
        .join("HEAD")
        .is_file()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let (parts, body) = request.into_parts();
    if parts.method != Method::GET && parts.method != Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let query = parts.uri.query().unwrap_or("");
    let bytes = to_bytes(body, MAX_REQUEST_BYTES)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let output = run_git_backend(
        &state,
        &parts.method,
        &format!("/{path}"),
        query,
        content_type,
        bytes,
    )
    .await?;
    parse_cgi_response(&output)
}

async fn run_git_backend(
    state: &AppState,
    method: &Method,
    path: &str,
    query: &str,
    content_type: &str,
    body: Bytes,
) -> Result<Vec<u8>, StatusCode> {
    let mut child = Command::new(&state.git_backend)
        .env_clear()
        .env("GIT_PROJECT_ROOT", state.root.join("repos"))
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("REQUEST_METHOD", method.as_str())
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", content_type)
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("REMOTE_USER", "platform-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut stdin = child.stdin.take().ok_or(StatusCode::BAD_GATEWAY)?;
    let writer = tokio::spawn(async move { stdin.write_all(&body).await });
    let output = child
        .wait_with_output()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    writer
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !output.status.success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(output.stdout)
}

fn parse_cgi_response(output: &[u8]) -> Result<Response<Body>, StatusCode> {
    let boundary = output
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| (pos, 4))
        .or_else(|| {
            output
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|pos| (pos, 2))
        })
        .ok_or(StatusCode::BAD_GATEWAY)?;
    let headers =
        std::str::from_utf8(&output[..boundary.0]).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut builder = Response::builder().status(StatusCode::OK);
    for line in headers.lines() {
        let (name, value) = line.split_once(':').ok_or(StatusCode::BAD_GATEWAY)?;
        if name.eq_ignore_ascii_case("Status") {
            let code = value
                .split_whitespace()
                .next()
                .ok_or(StatusCode::BAD_GATEWAY)?
                .parse::<u16>()
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            builder = builder.status(code);
        } else if matches!(
            name.to_ascii_lowercase().as_str(),
            "content-type" | "cache-control" | "expires" | "pragma"
        ) {
            builder = builder.header(name.trim(), value.trim());
        }
    }
    builder
        .body(Body::from(output[boundary.0 + boundary.1..].to_vec()))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_components_are_one_safe_path_segment() {
        for invalid in ["", ".", "..", ".hidden", "a/b", "a\\b", "a%2fb", "a b"] {
            assert!(!valid_component(invalid), "{invalid}");
        }
        assert!(valid_component("team-1"));
    }

    #[test]
    fn token_requires_exact_bearer_value() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert!(authorized(&headers, "abc"));
        assert!(!authorized(&headers, "abcd"));
        assert!(!authorized(&headers, "abd"));
    }
}
