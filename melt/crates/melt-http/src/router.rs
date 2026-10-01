//! Method and path routing. Patterns are `/literal`, `/:param`, and a trailing `/*rest`.

use std::future::Future;
use std::sync::Arc;

use crate::{text, BoxFuture, Handler, Method, Request, Response, StatusCode};

enum Seg {
    Lit(String),
    Param(String),
    Rest(String),
}

struct Route {
    method: Method,
    segs: Vec<Seg>,
    handler: Handler,
}

#[derive(Default)]
pub struct Router {
    routes: Vec<Route>,
}

fn parse(pattern: &str) -> Vec<Seg> {
    let parts: Vec<&str> = pattern
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let last = parts.len().saturating_sub(1);
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if let Some(name) = p.strip_prefix('*') {
                assert!(i == last, "a *rest segment must be last in {pattern}");
                Seg::Rest(name.to_string())
            } else if let Some(name) = p.strip_prefix(':') {
                Seg::Param(name.to_string())
            } else {
                Seg::Lit((*p).to_string())
            }
        })
        .collect()
}

fn matches(segs: &[Seg], path: &str) -> Option<Vec<(String, String)>> {
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut params = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        match seg {
            Seg::Rest(name) => {
                params.push((name.clone(), parts.get(i..).unwrap_or(&[]).join("/")));
                return Some(params);
            }
            Seg::Lit(l) => {
                if parts.get(i) != Some(&l.as_str()) {
                    return None;
                }
            }
            Seg::Param(name) => params.push((name.clone(), (*parts.get(i)?).to_string())),
        }
    }
    (parts.len() == segs.len()).then_some(params)
}

impl Router {
    pub fn new() -> Router {
        Router::default()
    }

    pub fn route<F, Fut>(mut self, method: Method, pattern: &str, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |req| Box::pin(f(req)));
        self.routes.push(Route {
            method,
            segs: parse(pattern),
            handler,
        });
        self
    }

    pub fn get<F, Fut>(self, pattern: &str, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::GET, pattern, f)
    }

    pub fn post<F, Fut>(self, pattern: &str, f: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::POST, pattern, f)
    }

    pub(crate) fn clone_handler(&self) -> Handler {
        let routes: Vec<Route> = self
            .routes
            .iter()
            .map(|r| Route {
                method: r.method.clone(),
                segs: r
                    .segs
                    .iter()
                    .map(|s| match s {
                        Seg::Lit(x) => Seg::Lit(x.clone()),
                        Seg::Param(x) => Seg::Param(x.clone()),
                        Seg::Rest(x) => Seg::Rest(x.clone()),
                    })
                    .collect(),
                handler: r.handler.clone(),
            })
            .collect();
        Router { routes }.into_handler()
    }

    /// The router as one handler: 404 for an unknown path, 405 for a known path with another method.
    pub fn into_handler(self) -> Handler {
        let router = Arc::new(self);
        Arc::new(move |mut req: Request| -> BoxFuture<Response> {
            let router = router.clone();
            let mut path_known = false;
            for route in &router.routes {
                if let Some(params) = matches(&route.segs, req.head.uri.path()) {
                    if route.method == req.head.method {
                        req.ctx.params = params;
                        return (route.handler)(req);
                    }
                    path_known = true;
                }
            }
            let (status, msg) = if path_known {
                (StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
            } else {
                (StatusCode::NOT_FOUND, "not found")
            };
            Box::pin(async move { text(status, msg) })
        })
    }
}
