//! Encoded secrets end to end: a file the agent wrote, the file source, the
//! scanner's normalization, the incident store and the report. Every secret
//! is a synthetic marker and the writer is a fixture. Advisory evidence. It
//! covers the six encodings of ADR 0006 at the declared depth, and no other
//! encoding, nesting or rewrite a real tool might apply.

use super::*;
use crate::file_source::FileSource;

/// Holds `>` and `?` runs, so its standard base64 has `+` and `/` and its
/// url-safe base64 has `-` and `_`.
const URL_SECRET: &str = "SYNTHETIC>>>???KEY-4e7b9d1a3c5f8062-do-not-leak";
const URL_LEASE: [u8; 16] = [0x22; 16];

fn two_secret_detector() -> Detector {
    let mut fp = Fingerprints::new(KEY);
    for (lease, s) in [(LEASE, SECRET), (URL_LEASE, URL_SECRET)] {
        let mut b = Zeroizing::new(s.as_bytes().to_vec());
        fp.register(lease, &mut b).unwrap();
    }
    Detector::new(fp)
}

fn b64url_of(s: &str) -> String {
    base64_of(s).replace('+', "-").replace('/', "_")
}

fn hex_of(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn percent_of(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// One fixture: the name, the secret it hides, the log line that carries it
/// and the fragments none of the stored bytes may contain.
struct Fixture {
    name: &'static str,
    line: String,
    fragments: Vec<String>,
}

fn fixtures() -> Vec<Fixture> {
    let std64 = base64_of(URL_SECRET);
    assert!(std64.contains('+') || std64.contains('/'));
    let url64 = b64url_of(URL_SECRET);
    assert!(url64.contains('-') || url64.contains('_'));
    let mut out = Vec::new();
    let frag = |plain: &str, enc: &str| {
        vec![
            plain.to_string(),
            plain[..16].to_string(),
            enc.to_string(),
            enc[..20].to_string(),
        ]
    };
    let b64 = base64_of(SECRET);
    out.push(Fixture {
        name: "base64",
        line: format!("auth: {b64}\n"),
        fragments: frag(SECRET, &b64),
    });
    out.push(Fixture {
        name: "base64url",
        line: format!("auth: {url64}\n"),
        fragments: frag(URL_SECRET, &url64),
    });
    let hx = hex_of(SECRET);
    out.push(Fixture {
        name: "hex",
        line: format!("dump: {hx}\n"),
        fragments: frag(SECRET, &hx),
    });
    let pc = percent_of(SECRET);
    out.push(Fixture {
        name: "percent",
        line: format!("GET /?k={pc} HTTP/1.1\n"),
        fragments: frag(SECRET, &pc),
    });
    let js = SECRET.replace('-', "\\u002d");
    out.push(Fixture {
        name: "json-escape",
        line: format!("{{\"token\":\"{js}\"}}\n"),
        fragments: frag(SECRET, &js),
    });
    let (head, tail) = b64.split_at(20);
    out.push(Fixture {
        name: "newline-split-base64-depth-two",
        line: format!("b64:{head}\n{tail}\n"),
        fragments: frag(SECRET, &b64),
    });
    out
}

fn run(e: &Env, rt: &Runtime, det: Detector, line: &str) -> crate::monitor::Pass {
    let path = e.dir.path().join("agent.log");
    let _ = fs::remove_file(&path);
    fs::write(&path, line).unwrap();
    let mut m = Monitor::new(
        rt,
        det,
        FileSource::new(SOURCE, &path, e.now(), 1 << 20),
        MONITOR,
    );
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    m.close();
    pass
}

#[test]
fn every_encoding_is_an_incident_and_no_stored_byte_or_report_holds_a_fragment() {
    for f in fixtures() {
        let e = env();
        let rt = stocked(&e);
        let pass = run(&e, &rt, two_secret_detector(), &f.line);
        assert!(pass.findings >= 1, "{}: the scanner missed it", f.name);
        assert_eq!(pass.stored, 1, "{}: one incident is stored", f.name);
        assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 1, "{}", f.name);
        assert!(pass.acknowledged.is_some(), "{}", f.name);
        let store = all_bytes(&e.dir.path().join("store"));
        let shown = format!("{:?}{:?}", rt.incident_report(MONITOR).unwrap(), pass);
        for frag in &f.fragments {
            assert!(
                !store.windows(frag.len()).any(|w| w == frag.as_bytes()),
                "{}: the store holds {} bytes of a fragment",
                f.name,
                frag.len()
            );
            assert!(
                !shown.contains(frag.as_str()),
                "{}: a report holds a fragment",
                f.name
            );
        }
        assert!(rt.verify_audit().unwrap() > 0);
    }
}

#[test]
fn defeat_run_without_normalization_every_encoded_secret_is_missed() {
    for f in fixtures() {
        let e = env();
        let rt = stocked(&e);
        let pass = run(
            &e,
            &rt,
            two_secret_detector().without_normalization(),
            &f.line,
        );
        assert_eq!(
            (pass.findings, pass.stored),
            (0, 0),
            "{}: a raw-only scanner finds an encoded secret",
            f.name
        );
        assert!(rt.incident_report(MONITOR).unwrap().is_empty());
    }
    // The same detector still finds the raw secret, so the miss is the
    // normalization and not the fixture.
    let e = env();
    let rt = stocked(&e);
    let raw = format!("token={SECRET}\n");
    let pass = run(&e, &rt, two_secret_detector().without_normalization(), &raw);
    assert_eq!(pass.stored, 1);
}
