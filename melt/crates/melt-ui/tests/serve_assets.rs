//! HTTP test: the host page and each asset are served by melt-http with the right content type
//! and Cache-Control. Real loopback sockets. The wasm bytes are a minimal valid module header,
//! because the wham build tools (wasm-bindgen) are not part of the test.

use melt_http::{Client, Server};
use melt_ui::Assets;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const WASM: &[u8] = b"\0asm\x01\0\0\0";
const GLUE: &[u8] = b"export default async function init(url) { await WebAssembly.instantiateStreaming(fetch(url)); }";

async fn start() -> (String, oneshot::Sender<()>, Assets) {
    let assets = || Assets::new("Sample app <test>", "wham", GLUE, WASM);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    let server = Server::new(assets().router());
    tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{addr}"), tx, assets())
}

#[tokio::test]
async fn host_page_and_assets_have_correct_types_and_cache_headers() {
    let (base, stop, assets) = start().await;
    let client = Client::builder().build();

    let res = client.get(&format!("{base}/"), None).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(res.header("cache-control"), Some("no-cache"));
    let html = String::from_utf8(res.bytes(1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(html.contains(assets.glue_path()), "{html}");
    assert!(html.contains(assets.wasm_path()), "{html}");
    assert!(html.contains("Sample app &lt;test&gt;"));

    let immutable = "public, max-age=31536000, immutable";
    for (path, ctype, body) in [
        (assets.wasm_path(), "application/wasm", WASM),
        (assets.glue_path(), "text/javascript; charset=utf-8", GLUE),
    ] {
        let res = client.get(&format!("{base}{path}"), None).await.unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.header("content-type"), Some(ctype), "{path}");
        assert_eq!(res.header("cache-control"), Some(immutable), "{path}");
        assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(res.bytes(1 << 20).await.unwrap().as_ref(), body);
    }
    let _ = stop.send(());
}

#[test]
fn paths_are_named_by_content_digest() {
    let a = Assets::new("t", "wham", GLUE, WASM);
    let b = Assets::new("t", "wham", GLUE, b"\0asm\x01\0\0\0\x00".as_slice());
    assert_eq!(a.glue_path(), b.glue_path());
    assert_ne!(a.wasm_path(), b.wasm_path());
    assert!(a.wasm_path().starts_with("/assets/wham_bg."));
    assert!(a.wasm_path().ends_with(".wasm"));
}

#[tokio::test]
async fn unknown_asset_is_404_and_not_cached_as_immutable() {
    let (base, stop, _) = start().await;
    let client = Client::builder().build();
    let res = client
        .get(
            &format!("{base}/assets/wham_bg.0000000000000000.wasm"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
    assert_ne!(
        res.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    let _ = stop.send(());
}
