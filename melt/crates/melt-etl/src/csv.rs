//! A CSV file as an ETL source, read against a declared template schema.
//!
//! The template declares the columns, in order, and what each may hold. The header row must match it exactly,
//! or the file is refused before any row is read. Every data row then becomes one item: a row that fits the
//! template is stored as a canonical record (trimmed values, written back as CSV), and a row that does not is a
//! poison item with a reason, so the runner quarantines it (ETL-D-006). No row is dropped. The counts reconcile:
//! `rows == good + bad`, and the runner's `persisted + duplicates + quarantined` covers the same rows.
//!
//! Identity: the cursor is the data row number (1-based). A row's id is `row-<n>`. The source identity is the
//! template's fingerprint plus the SHA-256 of the file bytes. Loading the same file again sees the same identity,
//! so the journal is already past the last row and nothing changes. If the cursor is rewound, the sink absorbs
//! every row as a duplicate (ETL-P-005). A changed file or template opens a new epoch and keeps the old rows.
//!
//! Buy versus build (docs/engineering-strategy.md section 3, "Buy versus build"): the record parser is bought,
//! not written. Step 5: CSV is a public format (RFC 4180) with quoting, embedded newlines, and BOM and encoding
//! edge cases. The `csv` crate is the mature, ubiquitous parser (BurntSushi). Melt owns only the template, the per-cell checks, and the quarantine reasons above it
//! (step 2). The line is in melt/docs/deps.md.

use crate::source::{Cursor, Fetched, Item, Source, SourceError, VecSource};
use sha2::{Digest, Sha256};
use std::fmt;

/// What a cell may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    /// Any text.
    Text,
    /// A base-10 integer that fits `i64`.
    Integer,
    /// A plain decimal such as `-12.50`. No exponent, no separators.
    Decimal,
    /// A calendar date as `YYYY-MM-DD`.
    Date,
}

impl ColumnKind {
    fn name(self) -> &'static str {
        match self {
            ColumnKind::Text => "text",
            ColumnKind::Integer => "integer",
            ColumnKind::Decimal => "decimal",
            ColumnKind::Date => "date",
        }
    }

    fn accepts(self, v: &str) -> bool {
        match self {
            ColumnKind::Text => true,
            ColumnKind::Integer => v.parse::<i64>().is_ok(),
            ColumnKind::Decimal => is_decimal(v),
            ColumnKind::Date => is_date(v),
        }
    }
}

fn is_decimal(v: &str) -> bool {
    let v = v.strip_prefix('-').unwrap_or(v);
    let (int, frac) = match v.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (v, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(int) && frac.is_none_or(digits)
}

fn is_date(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |s: &str| {
        (s.bytes().all(|c| c.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    let (Some(y), Some(m), Some(d)) = (num(&v[0..4]), num(&v[5..7]), num(&v[8..10])) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&d)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub kind: ColumnKind,
    /// An empty cell is a violation when set.
    pub required: bool,
}

impl Column {
    pub fn new(name: &str, kind: ColumnKind, required: bool) -> Column {
        Column {
            name: name.into(),
            kind,
            required,
        }
    }
}

/// The declared shape of a file: a name, and the columns in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub name: String,
    pub columns: Vec<Column>,
}

impl Template {
    pub fn new(name: &str, columns: Vec<Column>) -> Template {
        Template {
            name: name.into(),
            columns,
        }
    }

    fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.name.as_bytes());
        for c in &self.columns {
            h.update([0, c.required as u8]);
            h.update(c.name.as_bytes());
            h.update([0]);
            h.update(c.kind.name().as_bytes());
        }
        hex(&h.finalize())
    }

    /// Why a record does not fit, or `None` when it does. The first violation is the reason.
    fn violation(&self, rec: &csv::StringRecord) -> Option<String> {
        if rec.len() != self.columns.len() {
            return Some(format!(
                "expected {} columns, found {}",
                self.columns.len(),
                rec.len()
            ));
        }
        for (col, cell) in self.columns.iter().zip(rec.iter()) {
            let v = cell.trim();
            if v.is_empty() {
                if col.required {
                    return Some(format!("column {}: required value is empty", col.name));
                }
            } else if !col.kind.accepts(v) {
                return Some(format!(
                    "column {}: {:?} is not a valid {}",
                    col.name,
                    v,
                    col.kind.name()
                ));
            }
        }
        None
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsvError {
    /// The file has no header row.
    NoHeader,
    /// The header row is not the template's columns, in order.
    HeaderMismatch {
        expected: Vec<String>,
        found: Vec<String>,
    },
}

impl fmt::Display for CsvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CsvError::NoHeader => write!(f, "csv has no header row"),
            CsvError::HeaderMismatch { expected, found } => write!(
                f,
                "csv header {found:?} does not match the template {expected:?}"
            ),
        }
    }
}

impl std::error::Error for CsvError {}

/// How many data rows the file held, and where each went. `rows == good + bad` always.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowCounts {
    pub rows: u64,
    pub good: u64,
    pub bad: u64,
}

/// A parsed CSV file, ready to feed the runner.
#[derive(Debug, Clone)]
pub struct CsvSource {
    inner: VecSource,
    counts: RowCounts,
}

impl CsvSource {
    /// `name` names the stream, such as `receiving-lines.csv`. The key is `csv:<template>:<name>`.
    pub fn new(name: &str, template: &Template, bytes: &[u8]) -> Result<CsvSource, CsvError> {
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        let mut rdr = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .from_reader(body);
        let mut records = rdr.byte_records();
        let header = match records.next() {
            Some(Ok(h)) => h,
            _ => return Err(CsvError::NoHeader),
        };
        let found: Vec<String> = header
            .iter()
            .map(|c| String::from_utf8_lossy(c).trim().to_string())
            .collect();
        let expected: Vec<String> = template.columns.iter().map(|c| c.name.clone()).collect();
        if found != expected {
            return Err(CsvError::HeaderMismatch { expected, found });
        }

        let mut items = Vec::new();
        let mut counts = RowCounts {
            rows: 0,
            good: 0,
            bad: 0,
        };
        for rec in records {
            counts.rows += 1;
            let n = counts.rows as i64;
            let id = format!("row-{n}");
            let cursor = Cursor::new(n, 0);
            let fetched = match rec {
                Err(e) => Fetched::Bad {
                    id,
                    cursor,
                    reason: format!("unreadable record: {e}"),
                    raw: None,
                },
                Ok(raw) => match csv::StringRecord::from_byte_record(raw.clone()) {
                    Err(_) => Fetched::Bad {
                        id,
                        cursor,
                        reason: "record is not valid UTF-8".into(),
                        raw: Some(encode(raw.iter())),
                    },
                    Ok(rec) => match template.violation(&rec) {
                        Some(reason) => Fetched::Bad {
                            id,
                            cursor,
                            reason,
                            raw: Some(encode(rec.iter())),
                        },
                        None => Fetched::Ok(Item {
                            id,
                            cursor,
                            payload: encode(rec.iter().map(str::trim)),
                        }),
                    },
                },
            };
            match fetched {
                Fetched::Ok(_) => counts.good += 1,
                Fetched::Bad { .. } => counts.bad += 1,
            }
            items.push(fetched);
        }

        let identity = format!("{}:{}", template.fingerprint(), hex(&Sha256::digest(bytes)));
        Ok(CsvSource {
            inner: VecSource::new(&format!("csv:{}:{}", template.name, name), &identity, items),
            counts,
        })
    }

    /// The file-side counts, for reconciling against the run report.
    pub fn counts(&self) -> RowCounts {
        self.counts
    }
}

/// One CSV line, with quoting where needed and no trailing newline.
fn encode<'a, T: AsRef<[u8]> + 'a>(cells: impl Iterator<Item = T>) -> Vec<u8> {
    let mut w = csv::WriterBuilder::new().from_writer(Vec::new());
    w.write_record(cells).expect("writing to a Vec cannot fail");
    let mut out = w.into_inner().expect("writing to a Vec cannot fail");
    while out.last() == Some(&b'\n') || out.last() == Some(&b'\r') {
        out.pop();
    }
    out
}

impl Source for CsvSource {
    fn key(&self) -> String {
        self.inner.key()
    }

    fn identity(&mut self) -> Result<String, SourceError> {
        self.inner.identity()
    }

    fn fetch_after(&mut self, after: Cursor, limit: usize) -> Result<Vec<Fetched>, SourceError> {
        self.inner.fetch_after(after, limit)
    }

    fn enumerate_after(
        &mut self,
        after: Cursor,
        limit: usize,
    ) -> Result<Vec<(String, Cursor)>, SourceError> {
        self.inner.enumerate_after(after, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tpl() -> Template {
        Template::new(
            "receiving-lines",
            vec![
                Column::new("po", ColumnKind::Text, true),
                Column::new("qty", ColumnKind::Integer, true),
                Column::new("price", ColumnKind::Decimal, false),
                Column::new("due", ColumnKind::Date, false),
            ],
        )
    }

    #[test]
    fn cell_kinds() {
        assert!(is_decimal("-12.50") && is_decimal("3") && !is_decimal("1e5") && !is_decimal("."));
        assert!(is_date("2024-02-29") && !is_date("2023-02-29") && !is_date("2024-13-01"));
        assert!(!is_date("2024-1-01") && !is_date("+024-01-01"));
    }

    #[test]
    fn rows_are_split_into_good_and_bad_with_reasons() {
        let f = b"po,qty,price,due\nPO-1,5,1.5,2026-01-02\nPO-2,x,,\n,3,,\nPO-4,1\n\"PO,5\",2,,\n";
        let mut s = CsvSource::new("f.csv", &tpl(), f).unwrap();
        assert_eq!(
            s.counts(),
            RowCounts {
                rows: 5,
                good: 2,
                bad: 3
            }
        );
        let got = s.fetch_after(Cursor::START, 10).unwrap();
        let reasons: Vec<_> = got
            .iter()
            .filter_map(|f| match f {
                Fetched::Bad { reason, .. } => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            [
                "column qty: \"x\" is not a valid integer",
                "column po: required value is empty",
                "expected 4 columns, found 2"
            ]
        );
        match &got[4] {
            Fetched::Ok(i) => assert_eq!(i.payload, b"\"PO,5\",2,,"),
            _ => panic!(),
        }
    }

    #[test]
    fn a_wrong_header_is_refused() {
        let e = CsvSource::new("f.csv", &tpl(), b"po,quantity,price,due\n").unwrap_err();
        assert!(matches!(e, CsvError::HeaderMismatch { .. }));
        assert_eq!(
            CsvSource::new("f.csv", &tpl(), b"").unwrap_err(),
            CsvError::NoHeader
        );
    }

    #[test]
    fn identity_follows_the_file_and_the_template() {
        let a = b"po,qty,price,due\nP,1,,\n";
        let b = b"po,qty,price,due\nP,2,,\n";
        let id = |bytes: &[u8]| {
            CsvSource::new("f", &tpl(), bytes)
                .unwrap()
                .identity()
                .unwrap()
        };
        assert_eq!(id(a), id(a));
        assert_ne!(id(a), id(b));
    }
}
