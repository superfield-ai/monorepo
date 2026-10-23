//! `trust-rotation-wiring`: the HTTP-layer half of `trust-rotation`.
//!
//! [`RedirectGuard`] wraps the tonic channel and reads the status and
//! `Location` of every response. A 301, 302, 303, 307 or 308 on a request
//! that carries a bearer credential fails the call with the
//! [`crate::trust::RedirectRefused`] text. Nothing else about the call
//! changes: timeouts, headers, bodies and every other response pass
//! through untouched, and a credential-free request is never refused here.

use crate::trust::check_redirect;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tonic::codegen::{http, Service, StdError};

/// The text every refusal starts with, so the client error mapping can
/// recognise it after tonic has turned the service error into a status.
pub(crate) const REFUSAL_PREFIX: &str = "refusing HTTP ";

/// A thin service wrapper that refuses a redirect for a credentialed request.
#[derive(Clone)]
pub struct RedirectGuard<S> {
    inner: S,
}

impl<S> RedirectGuard<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

impl<S, ReqBody, ResBody> Service<http::Request<ReqBody>> for RedirectGuard<S>
where
    S: Service<http::Request<ReqBody>, Response = http::Response<ResBody>>,
    S::Future: Send + 'static,
    S::Error: Into<StdError>,
{
    type Response = http::Response<ResBody>;
    type Error = StdError;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: http::Request<ReqBody>) -> Self::Future {
        let has_credential = req.headers().contains_key(http::header::AUTHORIZATION);
        let fut = self.inner.call(req);
        Box::pin(async move {
            let resp = fut.await.map_err(Into::into)?;
            let location = resp
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            check_redirect(has_credential, resp.status().as_u16(), location)
                .map_err(|refused| -> StdError { Box::new(refused) })?;
            Ok(resp)
        })
    }
}
