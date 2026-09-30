//! Checking that nothing went missing (blueprint ETL-D-008, ETL-C-006, ETL-D-006).
//!
//! Level 1: the run ledger's counts add up. Level 2: every id in a run's manifests is in the sink. Level 3: every id the
//! source enumerates is in the sink or in quarantine. Also reading landed payloads back, and the quarantine list.

use crate::runner::{context, EtlError};
use crate::source::{Cursor, Source, SourceError};
use melt_cred::kms::Kms;
use melt_pg::Connection;

#[derive(Debug, PartialEq, Eq)]
pub struct RunCheck {
    /// Level 1: ledger counts add up and match the rows this run actually wrote.
    pub counts_add_up: bool,
    pub manifest_ids: usize,
    /// Level 2: manifest ids that are not in the sink.
    pub missing: Vec<String>,
}

fn validate_page(after: Cursor, page: &[(String, Cursor)]) -> Result<(), EtlError> {
    if page.first().is_some_and(|item| item.1 <= after)
        || page.windows(2).any(|pair| pair[0].1 >= pair[1].1)
    {
        return Err(EtlError::Source(SourceError::Contract(format!(
            "enumeration did not advance after {after}"
        ))));
    }
    Ok(())
}

pub fn check_run(conn: &mut Connection, run_id: &str) -> Result<RunCheck, EtlError> {
    let r = conn.query(
        "select (
        expected = persisted + duplicates + quarantined
        and persisted = (select count(*) from etl_raw where run_id = $1::uuid)
        and quarantined = (select count(*) from etl_quarantine where run_id = $1::uuid)
    )::text, source_key, epoch from etl_runs where run_id = $1::uuid",
        &[Some(run_id)],
    )?;
    let row = r
        .rows
        .first()
        .ok_or_else(|| EtlError::Invariant("no such run".into()))?;
    let counts_add_up = row[0].as_deref() == Some("true");
    let (key, epoch) = (
        row[1].clone().unwrap_or_default(),
        row[2].clone().unwrap_or_default(),
    );
    let total = conn.query(
        "select coalesce(sum(item_count), 0)::text from etl_manifest where run_id = $1::uuid",
        &[Some(run_id)],
    )?;
    let manifest_ids = total.rows[0][0]
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let missing = conn
        .query(
            "select m.id from etl_manifest mf, unnest(mf.item_ids) as m(id)
             where mf.run_id = $1::uuid
               and not exists (select 1 from etl_raw r where r.source_key = $2 and r.epoch = $3 and r.item_id = m.id)
               and not exists (select 1 from etl_quarantine q where q.source_key = $2 and q.epoch = $3 and q.item_id = m.id)
             order by m.id",
            &[Some(run_id), Some(&key), Some(&epoch)],
        )?
        .rows
        .into_iter()
        .filter_map(|r| r[0].clone())
        .collect();
    Ok(RunCheck {
        counts_add_up,
        manifest_ids,
        missing,
    })
}

/// Level 3: ask the source what exists after `from`, and report ids that are neither landed nor quarantined.
pub fn check_against_source(
    conn: &mut Connection,
    source: &mut dyn Source,
    epoch: &str,
    from: Cursor,
) -> Result<Vec<String>, EtlError> {
    let key = source.key();
    let mut missing = Vec::new();
    let mut after = from;
    loop {
        let page = source.enumerate_after(after, 500)?;
        let Some((_, last)) = page.last().cloned() else {
            break;
        };
        validate_page(after, &page)?;
        for (id, _) in &page {
            let r = conn.query(
                "select 1 from etl_raw where source_key = $1 and epoch = $2 and item_id = $3 union all select 1 from etl_quarantine where source_key = $1 and epoch = $2 and item_id = $3",
                &[Some(&key), Some(epoch), Some(id)],
            )?;
            if r.rows.is_empty() {
                missing.push(id.clone());
            }
        }
        after = last;
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_enumeration_must_advance() {
        let after = Cursor::new(2, 0);
        assert!(validate_page(after, &[("stuck".into(), after)]).is_err());
        assert!(validate_page(after, &[("back".into(), Cursor::new(1, 0))]).is_err());
        assert!(validate_page(
            after,
            &[
                ("first".into(), Cursor::new(4, 0)),
                ("second".into(), Cursor::new(3, 0))
            ]
        )
        .is_err());
        assert!(validate_page(after, &[("next".into(), Cursor::new(3, 0))]).is_ok());
    }
}

/// Decrypt a landed payload.
pub fn read_payload(
    conn: &mut Connection,
    kms: &Kms,
    kms_key_id: &str,
    source_key: &str,
    epoch: &str,
    item_id: &str,
) -> Result<Option<Vec<u8>>, EtlError> {
    let r = conn.query(
        "select payload from etl_raw where source_key = $1 and epoch = $2 and item_id = $3",
        &[Some(source_key), Some(epoch), Some(item_id)],
    )?;
    let Some(env) = r.rows.first().and_then(|row| row[0].clone()) else {
        return Ok(None);
    };
    Ok(Some(
        kms.decrypt(kms_key_id, &context(source_key, epoch, item_id), &env)?
            .to_vec(),
    ))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Quarantined {
    pub epoch: String,
    pub item_id: String,
    pub cursor: Cursor,
    pub reason: String,
    pub reprocessed: bool,
}

/// What is sitting in quarantine for a stream, for an operator.
pub fn quarantined(conn: &mut Connection, source_key: &str) -> Result<Vec<Quarantined>, EtlError> {
    let r = conn.query("select epoch, item_id, cursor_pos::text, cursor_tie::text, reason, reprocessed::text from etl_quarantine where source_key = $1 order by epoch, cursor_pos, cursor_tie", &[Some(source_key)])?;
    Ok(r.rows
        .into_iter()
        .filter_map(|row| {
            Some(Quarantined {
                epoch: row[0].clone()?,
                item_id: row[1].clone()?,
                cursor: Cursor::new(
                    row[2].as_deref()?.parse().ok()?,
                    row[3].as_deref()?.parse().ok()?,
                ),
                reason: row[4].clone()?,
                reprocessed: row[5].as_deref() == Some("true"),
            })
        })
        .collect())
}

/// Decrypt the raw bytes of a quarantined item, so an operator can look at what could not be read.
pub fn quarantined_raw(
    conn: &mut Connection,
    kms: &Kms,
    kms_key_id: &str,
    source_key: &str,
    epoch: &str,
    item_id: &str,
) -> Result<Option<Vec<u8>>, EtlError> {
    let r = conn.query(
        "select raw from etl_quarantine where source_key = $1 and epoch = $2 and item_id = $3",
        &[Some(source_key), Some(epoch), Some(item_id)],
    )?;
    let Some(env) = r.rows.first().and_then(|row| row[0].clone()) else {
        return Ok(None);
    };
    Ok(Some(
        kms.decrypt(kms_key_id, &context(source_key, epoch, item_id), &env)?
            .to_vec(),
    ))
}

/// Mark a quarantined item as dealt with. It stays in the table for the record.
pub fn mark_reprocessed(
    conn: &mut Connection,
    source_key: &str,
    epoch: &str,
    item_id: &str,
) -> Result<bool, EtlError> {
    let r = conn.query("update etl_quarantine set reprocessed = true where source_key = $1 and epoch = $2 and item_id = $3 and not reprocessed", &[Some(source_key), Some(epoch), Some(item_id)])?;
    Ok(r.affected() == Some(1))
}
