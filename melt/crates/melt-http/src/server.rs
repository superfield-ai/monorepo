//! The accept loop. Health endpoints answer before any middleware, so probes need no credentials.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::middleware::{new_ctx, observe};
use crate::{
    empty, text, BoxFuture, Handler, Middleware, Next, Request, Response, Router, SpanObserver,
    StatusCode, TlsConfig,
};

#[derive(Debug)]
pub enum ServerError {
    Io(std::io::Error),
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerError::Io(e) => write!(f, "server io error: {e}"),
        }
    }
}

impl std::error::Error for ServerError {}

type Ready = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct Server {
    router: Router,
    layers: Vec<Middleware>,
    observer: Option<SpanObserver>,
    ready: Ready,
    tls: Option<TlsConfig>,
    drain: Duration,
}

impl Server {
    pub fn new(router: Router) -> Server {
        Server {
            router,
            layers: Vec::new(),
            observer: None,
            ready: Arc::new(|| true),
            tls: None,
            drain: Duration::from_secs(10),
        }
    }

    /// Add a middleware. The first one added is the outermost.
    pub fn layer(mut self, m: Middleware) -> Server {
        self.layers.push(m);
        self
    }

    pub fn on_span(mut self, observer: SpanObserver) -> Server {
        self.observer = Some(observer);
        self
    }

    /// `GET /readyz` answers 503 while this returns false. `GET /healthz` always answers 200.
    pub fn ready_when(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Server {
        self.ready = Arc::new(f);
        self
    }

    pub fn tls(mut self, tls: TlsConfig) -> Server {
        self.tls = Some(tls);
        self
    }

    /// How long in-flight connections get to finish after shutdown starts.
    pub fn drain_timeout(mut self, d: Duration) -> Server {
        self.drain = d;
        self
    }

    fn build(&self) -> Handler {
        let mut handler = self.router.clone_handler();
        for m in self.layers.iter().rev() {
            let (m, inner) = (m.clone(), handler);
            handler = Arc::new(move |req| m(req, Next(inner.clone())));
        }
        observe(handler, self.observer.clone())
    }

    /// Serve until `shutdown` completes, then stop accepting and drain.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        let handler = self.build();
        let ready = self.ready.clone();
        let acceptor = self
            .tls
            .as_ref()
            .map(|t| tokio_rustls::TlsAcceptor::from(t.config.clone()));
        let mut conns = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(a) => a,
                        // A failed accept (for example, out of descriptors) must not end the server.
                        Err(_) => { tokio::time::sleep(Duration::from_millis(50)).await; continue; }
                    };
                    let (handler, ready, acceptor) = (handler.clone(), ready.clone(), acceptor.clone());
                    conns.spawn(async move {
                        match acceptor {
                            Some(a) => {
                                if let Ok(tls) = a.accept(stream).await {
                                    serve_conn(TokioIo::new(tls), peer, handler, ready).await;
                                }
                            }
                            None => serve_conn(TokioIo::new(stream), peer, handler, ready).await,
                        }
                    });
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
        drop(listener);
        let _ = tokio::time::timeout(self.drain, async {
            while conns.join_next().await.is_some() {}
        })
        .await;
        conns.abort_all();
        Ok(())
    }
}

async fn serve_conn<I>(io: TokioIo<I>, peer: SocketAddr, handler: Handler, ready: Ready)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let (handler, ready) = (handler.clone(), ready.clone());
        async move {
            let (head, body) = req.into_parts();
            if head.method == http::Method::GET {
                match head.uri.path() {
                    "/healthz" => return Ok::<_, std::convert::Infallible>(health(true)),
                    "/readyz" => return Ok(health(ready())),
                    _ => {}
                }
            }
            let ctx = new_ctx(&head.headers, Some(peer));
            let fut: BoxFuture<Response> = handler(Request { head, body, ctx });
            Ok(fut.await)
        }
    });
    let _ = Builder::new(TokioExecutor::new())
        .serve_connection(io, svc)
        .await;
}

fn health(ok: bool) -> Response {
    if ok {
        text(StatusCode::OK, "ok")
    } else {
        let mut res = http::Response::new(empty());
        *res.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        res
    }
}
