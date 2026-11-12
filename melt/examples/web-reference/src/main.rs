//! `web-reference`: runs the reference web app. Every setting comes from the environment, and every secret from a
//! file. See the crate docs for what the app serves.
//!
//! | Key | Meaning |
//! | --- | --- |
//! | `WEB_REFERENCE_LISTEN` | `host:port`, default `127.0.0.1:8080` |
//! | `WEB_REFERENCE_DIST` | the built bundle, the output of `web/tools/build.ts` |
//! | `WEB_REFERENCE_CHORD_WS` | the Chord server's address, such as `ws://127.0.0.1:7000/ws` |
//! | `WEB_REFERENCE_CHORD_TICKET_KEY_FILE` | the key Chord join tickets are signed with, at least 32 bytes. The Chord server reads the same key from `CHORD_JOIN_TICKET_KEY_FILE` |
//! | `WEB_REFERENCE_CHORD_SESSION` | the Chord session name, default `web-reference` |
//! | `WEB_REFERENCE_USERS_FILE` | one `name:password:chord-role` per line |
//! | `WEB_REFERENCE_OUTSIDE_URL` | the outside service's base URL |
//! | `WEB_REFERENCE_OUTSIDE_ENVELOPE_FILE` | the `melt-cred` envelope that holds its credential |
//! | `WEB_REFERENCE_OUTSIDE_KEY_ID` | the envelope's key id, default `web-reference/outside` |
//! | `WEB_REFERENCE_KEY_FILE` | the `melt-cred` master key file (mode 0600) |
//! | `WEB_REFERENCE_TELEMETRY_ENDPOINT` | the anomaly receiver, such as `http://127.0.0.1:4318` |
//! | `WEB_REFERENCE_TELEMETRY_TENANT` | the tenant of every session |
//! | `WEB_REFERENCE_TELEMETRY_TOKEN_FILE` | that tenant's receiver token |
//! | `MELT_DB_*` | the app role's database, as `melt migrate` reads it (revocation store) |

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use melt_auth::authenticator::RevocationStore;
use melt_auth::session::Sessions;
use melt_auth::token::{generate_signing_key, Issuer, Verifier};
use melt_core::{Config, Redacted};
use melt_example_web_reference::chord_ticket::ChordTicketKey;
use melt_example_web_reference::dist::Dist;
use melt_example_web_reference::{App, AppConfig, OutsideService, User};
use melt_http::Server;
use melt_pg::Pool;
use melt_telemetry::client::{ClientTelemetry, ClientTelemetryConfig};
use melt_telemetry::exporter::{to_otlp, ExporterConfig};

const KID: &str = "web-reference-1";
const SESSION_TTL_SECS: u64 = 3600;

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{path}: {e}"))
}

fn users(text: &str) -> Result<Vec<User>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut p = l.splitn(3, ':');
            match (p.next(), p.next(), p.next()) {
                (Some(n), Some(pw), Some(role)) => Ok(User {
                    name: n.into(),
                    password: Redacted::new(pw.into()),
                    chord_role: role.into(),
                }),
                _ => Err("a users line is name:password:chord-role".to_string()),
            }
        })
        .collect()
}

fn build(
    config: &Config,
) -> Result<
    (
        Arc<App>,
        Option<Arc<melt_telemetry::exporter::OtlpExporter>>,
    ),
    String,
> {
    let get = |k: &str| config.require(k).map_err(|e| e.to_string());
    let dist = Dist::load(Path::new(get("WEB_REFERENCE_DIST")?))?;
    let kms = melt_cred::keyfile::load(Path::new(get("WEB_REFERENCE_KEY_FILE")?))
        .map_err(|e| e.to_string())?;
    let outside_url = get("WEB_REFERENCE_OUTSIDE_URL")?.to_string();
    let outside = OutsideService {
        envelope: read(get("WEB_REFERENCE_OUTSIDE_ENVELOPE_FILE")?)?,
        key_id: config
            .require("WEB_REFERENCE_OUTSIDE_KEY_ID")
            .unwrap_or("web-reference/outside")
            .to_string(),
        context: outside_url.clone(),
        base_url: outside_url,
    };
    let tenant = get("WEB_REFERENCE_TELEMETRY_TENANT")?.to_string();
    let token = read(get("WEB_REFERENCE_TELEMETRY_TOKEN_FILE")?)?;
    let endpoint = get("WEB_REFERENCE_TELEMETRY_ENDPOINT")?;
    let telemetry = Arc::new(ClientTelemetry::new(ClientTelemetryConfig::new(
        endpoint,
        vec![(tenant.clone(), token.clone())],
    ))?);
    let exporter = Arc::new(to_otlp(endpoint, &token, ExporterConfig::default())?);

    let key = generate_signing_key().map_err(|e| e.to_string())?;
    let issuer = Issuer::new(key, KID);
    let keys = vec![(KID.to_string(), issuer.verifying_key())];
    let pool = Pool::new(melt_telemetry::collector::db_options(config)?, 8);
    let sessions = Sessions::new(
        issuer,
        Verifier::new(keys),
        RevocationStore::new(pool),
        SESSION_TTL_SECS,
    )
    .and_then(|s| s.with_cookie_name(melt_example_web_reference::SESSION_COOKIE))
    .map_err(|e| e.to_string())?;

    let cfg = AppConfig {
        dist,
        chord_ticket_key: ChordTicketKey::new(
            read(get("WEB_REFERENCE_CHORD_TICKET_KEY_FILE")?)?.as_bytes(),
        )?,
        chord_ws: get("WEB_REFERENCE_CHORD_WS")?.to_string(),
        chord_session: config
            .require("WEB_REFERENCE_CHORD_SESSION")
            .unwrap_or("web-reference")
            .to_string(),
        users: users(&read(get("WEB_REFERENCE_USERS_FILE")?)?)?,
        kms: Arc::new(kms),
        outside,
        tenant,
        telemetry,
        sessions,
    };
    Ok((App::new(cfg)?, Some(exporter)))
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
    let config = Config::from_env();
    let (app, exporter) = match build(&config) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("web-reference: {e}");
            return ExitCode::from(2);
        }
    };
    let listen = config
        .require("WEB_REFERENCE_LISTEN")
        .unwrap_or("127.0.0.1:8080")
        .to_string();
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("web-reference: {listen}: {e}");
            return ExitCode::from(2);
        }
    };
    let resource = melt_telemetry::conventions::Resource::new(
        "web-reference",
        env!("CARGO_PKG_VERSION"),
        config
            .require("WEB_REFERENCE_TELEMETRY_TENANT")
            .unwrap_or("app"),
        "melt",
    );
    let mut server = Server::new(app.router());
    if let Some(exporter) = exporter.clone() {
        server = server.on_span(Arc::new(move |s| {
            exporter.submit(melt_telemetry::model::Row::Span(s.to_row(&resource)));
        }));
    }
    println!("web-reference: listening on {listen}");
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let result = server.serve(listener, stop).await;
    if let Some(exporter) = exporter {
        exporter.flush(Duration::from_secs(5));
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("web-reference: {e}");
            ExitCode::from(1)
        }
    }
}
