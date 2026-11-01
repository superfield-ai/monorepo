//! The operator's submission of build provenance statements and production approval proofs (feature
//! `platform-deploy-database-and-volumes`; `platform/docs/architecture.md`, "Customer deployments on the native
//! provider"). It replaces placing files by hand in the operator-owned directories.
//!
//! The API route (`deploy_operator.rs`) authenticates the operator. This module holds the rule: a submission is held
//! to the same checks the deployment makes, so a statement from an untrusted builder, a bad signature, an approval
//! for another digest or one the approver's scope does not cover is refused and never stored. Every submission, and
//! every refusal, is appended to the operator trail (`<data>/deployments/audit/operator.jsonl`) before anything is
//! stored. The stores are the directories `verify_provenance` and `verify_approval` read, so a promotion decides
//! on what was submitted and nothing else. A submission changes no route and starts nothing.

use std::fs;
use std::io::Write as _;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{DeployExecutor, ProvenanceFile};

const MAX_PROOF_BYTES: usize = 16 * 1024;

type Refused = (u16, String);

impl DeployExecutor {
    fn operator_audit(
        &self,
        actor: &str,
        action: &str,
        artifact_hex: &str,
        result: &str,
        detail: Value,
    ) -> Result<(), Refused> {
        let dir = self.base().join("audit");
        let store = |e: std::io::Error| (503, format!("deploy_store: {e}"));
        fs::create_dir_all(&dir).map_err(store)?;
        let line = json!({
            "at": self.now(),
            "actor": actor,
            "action": action,
            "artifact_digest": format!("sha256:{artifact_hex}"),
            "result": result,
            "detail": detail,
        });
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("operator.jsonl"))
            .map_err(store)?;
        f.write_all(format!("{line}\n").as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(store)
    }

    fn put_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), Refused> {
        let store = |e: std::io::Error| (503, format!("deploy_store: {e}"));
        fs::create_dir_all(dir).map_err(store)?;
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut f = fs::File::create(&tmp).map_err(store)?;
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .map_err(store)?;
        fs::rename(&tmp, dir.join(name)).map_err(store)
    }

    fn refused(&self, actor: &str, action: &str, hex: &str, status: u16, code: String) -> Refused {
        // The refusal is audited too. A failed audit write does not change what the caller is told.
        let _ = self.operator_audit(actor, action, hex, "refused", json!({"reason": code}));
        (status, code)
    }

    /// Store a signed build provenance statement for `artifact_hex`. The statement is the file the deployment reads:
    /// `{"payload": {...}, "signature": "<hex>"}`. A statement already stored is immutable.
    pub fn submit_provenance(
        &self,
        artifact_hex: &str,
        statement: &Value,
        actor: &str,
    ) -> Result<Value, Refused> {
        const ACTION: &str = "deploy.provenance.submit";
        if !super::is_hex(artifact_hex, 64) {
            return Err((400, "deploy_artifact_digest_invalid".into()));
        }
        let no = |code: &str| self.refused(actor, ACTION, artifact_hex, 422, code.to_string());
        let file: ProvenanceFile = serde_json::from_value(statement.clone())
            .map_err(|_| no("deploy_provenance_refused: provenance_malformed"))?;
        self.check_statement(&file, artifact_hex)
            .map_err(|e| no(&format!("deploy_provenance_refused: {e}")))?;
        let bytes = serde_json::to_vec_pretty(statement).unwrap_or_default();
        let statement_sha256 = hex::encode(Sha256::digest(&bytes));
        let name = format!("{artifact_hex}.json");
        let path = self.provenance_dir.join(&name);
        let unchanged = match fs::read(&path) {
            Ok(held) if held == bytes => true,
            Ok(_) => {
                return Err(self.refused(
                    actor,
                    ACTION,
                    artifact_hex,
                    409,
                    "deploy_provenance_exists: a stored statement is never replaced".into(),
                ))
            }
            Err(_) => false,
        };
        self.operator_audit(
            actor,
            ACTION,
            artifact_hex,
            "accepted",
            json!({"builder": file.payload.builder, "statement_sha256": statement_sha256, "unchanged": unchanged}),
        )?;
        if !unchanged {
            Self::put_atomic(&self.provenance_dir, &name, &bytes)?;
        }
        Ok(json!({
            "artifact_digest": format!("sha256:{artifact_hex}"),
            "builder": file.payload.builder,
            "statement_sha256": statement_sha256,
            "stored": !unchanged,
        }))
    }

    /// Store an operator approval proof for `artifact_hex`. The proof is checked now, as the deployment checks it,
    /// and again at promotion. An approval that is already spent is refused.
    pub fn submit_approval(
        &self,
        artifact_hex: &str,
        proof: &str,
        actor: &str,
    ) -> Result<Value, Refused> {
        const ACTION: &str = "deploy.approval.submit";
        if !super::is_hex(artifact_hex, 64) {
            return Err((400, "deploy_artifact_digest_invalid".into()));
        }
        let no =
            |status: u16, code: String| self.refused(actor, ACTION, artifact_hex, status, code);
        if proof.is_empty() || proof.len() > MAX_PROOF_BYTES {
            return Err(no(
                422,
                "deploy_approval_refused: approval_malformed".into(),
            ));
        }
        let (approver, approval_id) = self
            .verify_proof(artifact_hex, proof.trim(), self.now())
            .map_err(|e| no(422, format!("deploy_approval_refused: {e}")))?;
        if self.spent_by(&approval_id).is_some() {
            return Err(no(
                409,
                "deploy_approval_refused: approval_already_spent".into(),
            ));
        }
        self.operator_audit(
            actor,
            ACTION,
            artifact_hex,
            "accepted",
            json!({"approver": approver, "approval_id": approval_id}),
        )?;
        Self::put_atomic(
            &self.approvals_dir,
            &format!("{artifact_hex}.proof"),
            proof.trim().as_bytes(),
        )?;
        Ok(json!({
            "artifact_digest": format!("sha256:{artifact_hex}"),
            "approver": approver,
            "approval_id": approval_id,
            "stored": true,
        }))
    }
}
