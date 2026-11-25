//! Method and path routing. Patterns are `/literal`, `/:param`, and a trailing `/*rest`.

use std::future::Future;
use std::sync::Arc;

use crate::middleware::RouteTemplate;
use crate::{own, refusal, text, BoxFuture, Handler, Method, Request, Response, StatusCode};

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
}

#[derive(Default)]
pub struct Router {
    routes: Vec<Route>,
}

/// One route as `Router::routes` lists it: read-only, borrowed from the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteListing<'a> {
    /// The method the route answers.
    pub method: &'a Method,
    /// The pattern as written, with one leading `/`, which is also the `http.route` of its spans.
    pub template: &'a str,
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

/// Match `path` against a route's segments. Only a canonical path matches (`crate::is_canonical_path`): the router
/// reads the same string every middleware read, and never trims or drops a segment to find a route.
fn matches(segs: &[Seg], path: &str) -> Option<Vec<(String, String)>> {
    if !crate::is_canonical_path(path) {
        return None;
    }
    let parts: Vec<&str> = match path {
        "/" => Vec::new(),
        _ => path[1..].split('/').collect(),
    };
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

    /// Every route the router serves, in the order it was added, which is also the order the router
    /// tries them. An app test walks this to check its route table against what it expects. The router grants
    /// no permission: a route checks the verified claims `bearer_auth` or `session_auth` put in `ctx.claims`.
    pub fn routes(&self) -> Vec<RouteListing<'_>> {
        self.routes
            .iter()
            .map(|r| RouteListing {
                method: &r.method,
                template: &r.template,
            })
            .collect()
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
                if let Some(params) = matches(&route.segs, req.path()) {
                    if route.method == req.head.method {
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
            if path_known {
                Box::pin(async { own(text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")) })
            } else {
                Box::pin(async { own(refusal(StatusCode::NOT_FOUND, "not found")) })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{text, Method, StatusCode};

    async fn ok(_req: Request) -> Response {
        text(StatusCode::OK, "ok")
    }

    fn listed(router: &Router) -> Vec<(Method, String)> {
        router
            .routes()
            .into_iter()
            .map(|r| (r.method.clone(), r.template.to_string()))
            .collect()
    }

    #[test]
    fn a_router_lists_every_route_in_the_order_added() {
        let router = Router::new()
            .get("/health", ok)
            .get("/admin/users", ok)
            .post("items/:id/", ok)
            .route(Method::DELETE, "/items/:id", ok)
            .get("/files/*rest", ok);
        let want = vec![
            (Method::GET, "/health".to_string()),
            (Method::GET, "/admin/users".to_string()),
            (Method::POST, "/items/:id".to_string()),
            (Method::DELETE, "/items/:id".to_string()),
            (Method::GET, "/files/*rest".to_string()),
        ];
        assert_eq!(listed(&router), want);
        // The listing is stable: a second call gives the same routes in the same order.
        assert_eq!(listed(&router), want);
    }

    #[test]
    fn the_listing_is_complete_against_the_routes_the_router_serves() {
        let router = Router::new().get("/a", ok).post("/a", ok).get("/b/:x", ok);
        assert_eq!(router.routes().len(), router.routes.len());
        for (listing, route) in router.routes().iter().zip(&router.routes) {
            assert_eq!(listing.method, &route.method);
            assert_eq!(listing.template, route.template);
        }
    }

    #[test]
    fn an_empty_router_lists_no_routes() {
        assert!(Router::new().routes().is_empty());
    }

    /// The router matches only the canonical path the server lets through, so it never serves a route under a
    /// spelling a middleware read differently (MELT-N-1). Defeat: trim '/' and drop empty segments in `matches`
    /// again, and the odd spellings here match `/v1/tokens`.
    #[test]
    fn the_router_matches_only_the_canonical_path_a_middleware_reads() {
        let segs = parse("/v1/tokens");
        assert_eq!(matches(&segs, "/v1/tokens"), Some(Vec::new()));
        for odd in [
            "/v1/tokens/",
            "//v1/tokens",
            "/v1//tokens",
            "/v1/./tokens",
            "/v1/x/../tokens",
            "/v1/%2e/tokens",
            "/v1/tokens/.",
            "v1/tokens",
        ] {
            assert!(!crate::is_canonical_path(odd), "{odd} is not canonical");
            assert_eq!(matches(&segs, odd), None, "{odd} must not match /v1/tokens");
        }
        let rest = parse("/files/*rest");
        assert_eq!(
            matches(&rest, "/files/a/b"),
            Some(vec![("rest".to_string(), "a/b".to_string())])
        );
        assert_eq!(matches(&rest, "/files/a//b"), None);
        assert_eq!(matches(&rest, "/files/"), None);
        assert_eq!(matches(&parse("/"), "/"), Some(Vec::new()));
        assert!(crate::is_canonical_path("/"));
        assert!(crate::is_canonical_path("/a.b/..c/.well-known"));
    }
}
