//! Method and path routing. Patterns are `/literal`, `/:param`, and a trailing `/*rest`.

use std::future::Future;
use std::sync::Arc;

use crate::middleware::RouteTemplate;
use crate::{refusal, text, BoxFuture, Handler, Method, Request, Response, StatusCode};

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
    // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: the stored permission goes with `Router::require` (EDIT
    // instead if `require` is kept and reads verified `ctx.claims` scopes).
    permission: Option<String>,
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
    // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: `RouteListing::permission` goes with `Router::require`
    // (EDIT instead if `require` reads verified scopes); update app tests that walk it for a `require` tag.
    /// The permission `Router::require` tagged the route with, or `None` for an open route.
    pub permission: Option<&'a str>,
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

// SCOUT(melt-http-one-path-normalization) EDIT: this trims '/' and drops empty segments, so `/v1/tokens/` and
// `//v1/tokens` match `/v1/tokens` while every middleware reads the raw path (MELT-N-1). Match only a canonical
// path: no trailing slash, no empty segment, no `.` or `..` segment, by the one documented rule the server applies.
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
            // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: drop this initialiser with the `permission` field.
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

    // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: `require` trusts `ctx.roles`, which only the unsigned
    // `cookie_roles` cookie fills (MELT-N-7). Delete it, or make it check the verified `ctx.claims` scopes only.
    /// Tag the most recently added route with a required permission. A request whose
    /// `ctx.roles` lacks it gets 403 before the handler runs. Panics when no route exists yet.
    pub fn require(mut self, permission: &str) -> Router {
        let route = self.routes.last_mut().expect("require follows a route");
        route.permission = Some(permission.to_string());
        self
    }

    // SCOUT(melt-http-bearer-auth-checks-revocation) DOC: drop "carries a `require` tag" from this doc if `require`
    // and `RouteListing::permission` are deleted.
    /// Every route the router serves, in the order it was added, which is also the order the router
    /// tries them. An app test walks this to check that each route outside its exemptions carries a
    /// `require` tag.
    pub fn routes(&self) -> Vec<RouteListing<'_>> {
        self.routes
            .iter()
            .map(|r| RouteListing {
                method: &r.method,
                template: &r.template,
                // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: drop with `RouteListing::permission`.
                permission: r.permission.as_deref(),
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
                // SCOUT(melt-http-bearer-auth-checks-revocation) REMOVE: drop with the `Route::permission` field.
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
                // SCOUT(melt-http-one-path-normalization) EDIT: match the same canonical path the server fixed before
                // any middleware ran (`Request::path`), not a second reading of `uri.path()`.
                if let Some(params) = matches(&route.segs, req.head.uri.path()) {
                    if route.method == req.head.method {
                        // SCOUT(melt-http-bearer-auth-checks-revocation) EDIT: this gate reads `ctx.roles` from an
                        // unsigned cookie. Remove it with `require`, or read the permission from `ctx.claims` scopes.
                        if let Some(need) = &route.permission {
                            if !req.ctx.roles.iter().any(|r| r == need) {
                                return Box::pin(async {
                                    refusal(StatusCode::FORBIDDEN, "forbidden")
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
            if path_known {
                Box::pin(async { text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed") })
            } else {
                Box::pin(async { refusal(StatusCode::NOT_FOUND, "not found") })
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

    fn listed(router: &Router) -> Vec<(Method, String, Option<String>)> {
        router
            .routes()
            .into_iter()
            .map(|r| {
                (
                    r.method.clone(),
                    r.template.to_string(),
                    // SCOUT(melt-http-bearer-auth-checks-revocation) TEST: drop this tuple element with
                    // `RouteListing::permission`.
                    r.permission.map(str::to_string),
                )
            })
            .collect()
    }

    // SCOUT(melt-http-bearer-auth-checks-revocation) TEST: this test and the next tag routes with `require`. Update
    // or delete them with `require` and the `RouteListing::permission` field.
    #[test]
    fn a_router_lists_every_route_with_its_tag_in_the_order_added() {
        let router = Router::new()
            .get("/health", ok)
            .get("/admin/users", ok)
            .require("admin")
            .post("items/:id/", ok)
            .require("editor")
            .route(Method::DELETE, "/items/:id", ok)
            .get("/files/*rest", ok);
        let want = vec![
            (Method::GET, "/health".to_string(), None),
            (
                Method::GET,
                "/admin/users".to_string(),
                Some("admin".to_string()),
            ),
            (
                Method::POST,
                "/items/:id".to_string(),
                Some("editor".to_string()),
            ),
            (Method::DELETE, "/items/:id".to_string(), None),
            (Method::GET, "/files/*rest".to_string(), None),
        ];
        assert_eq!(listed(&router), want);
        // The listing is stable: a second call gives the same routes in the same order.
        assert_eq!(listed(&router), want);
    }

    #[test]
    fn the_listing_is_complete_against_the_routes_the_router_serves() {
        let router = Router::new()
            .get("/a", ok)
            .post("/a", ok)
            // SCOUT(melt-http-bearer-auth-checks-revocation) TEST: drop .require("writer") with Router::require
            .require("writer")
            .get("/b/:x", ok);
        assert_eq!(router.routes().len(), router.routes.len());
        for (listing, route) in router.routes().iter().zip(&router.routes) {
            assert_eq!(listing.method, &route.method);
            assert_eq!(listing.template, route.template);
            // SCOUT(melt-http-bearer-auth-checks-revocation) TEST: drop this assertion with `RouteListing::permission`.
            assert_eq!(listing.permission, route.permission.as_deref());
        }
    }

    #[test]
    fn an_empty_router_lists_no_routes() {
        assert!(Router::new().routes().is_empty());
    }

    // SCOUT(melt-http-one-path-normalization) TEST: add `middleware_and_router_see_the_same_path_for_odd_paths`: a
    // table of `/v1/tokens/`, `//v1/tokens`, `/v1/./tokens`, `/v1/x/../tokens` shows the path a middleware reads and
    // the path the router matches are one string, and each odd form is refused (404) or redirected by the one rule.
}
