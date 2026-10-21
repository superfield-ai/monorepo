//! Method and path routing. Patterns are `/literal`, `/:param`, and a trailing `/*rest`.

use std::future::Future;
use std::sync::Arc;

use crate::middleware::RouteTemplate;
use crate::{text, BoxFuture, Handler, Method, Request, Response, StatusCode};

enum Seg {
    Lit(String),
    Param(String),
    Rest(String),
}

struct Route {
    method: Method,
    /// The pattern as written, which is the `http.route` of its spans.
    template: String,
    segs: Vec<Seg>,
    handler: Handler,
    permission: Option<String>,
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
            template: format!("/{}", pattern.trim_matches('/')),
            segs: parse(pattern),
            handler,
            permission: None,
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

    /// Tag the most recently added route with a required permission. A request whose
    /// `ctx.roles` lacks it gets 403 before the handler runs. Panics when no route exists yet.
    pub fn require(mut self, permission: &str) -> Router {
        let route = self.routes.last_mut().expect("require follows a route");
        route.permission = Some(permission.to_string());
        self
    }

    pub(crate) fn clone_handler(&self) -> Handler {
        let routes: Vec<Route> = self
            .routes
            .iter()
            .map(|r| Route {
                method: r.method.clone(),
                template: r.template.clone(),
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
                permission: r.permission.clone(),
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
                        if let Some(need) = &route.permission {
                            if !req.ctx.roles.iter().any(|r| r == need) {
                                return Box::pin(async {
                                    text(StatusCode::FORBIDDEN, "forbidden")
                                });
                            }
                        }
                        req.ctx.params = params;
                        let template = RouteTemplate(route.template.clone());
                        let fut = (route.handler)(req);
                        return Box::pin(async move {
                            let mut res = fut.await;
                            res.extensions_mut().insert(template);
                            res
                        });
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
