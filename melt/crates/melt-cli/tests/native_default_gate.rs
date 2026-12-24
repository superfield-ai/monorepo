//! `melt native-default-gate` through the real binary. Pure computation: no container, no network, never skips.
//! Advisory evidence. The gate refuses today and changes no default.

use std::process::Command;

fn gate(args: &[&str]) -> (i32, String) {
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("native-default-gate")
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

#[test]
fn the_gate_refuses_today_names_the_consumers_and_the_open_owner_decision() {
    let (code, out) = gate(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("REFUSED"), "{out}");
    assert!(out.contains("owner decision"), "{out}");
    for id in ["testpg", "melt-deploy-apps", "platform-task-executor"] {
        assert!(out.contains(&format!("refused: {id}:")), "{id}: {out}");
    }
    assert!(out.contains("legacy launcher"), "{out}");
    assert!(!out.contains("testmail"), "{out}");
}

#[test]
fn defeat_run_a_moved_cutover_base_does_not_make_the_gate_accept() {
    let (code, out) = gate(&["--base", "feedface"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("cutover base feedface"), "{out}");
}

#[test]
fn a_bad_argument_is_a_usage_error() {
    let (code, _) = gate(&["--accept"]);
    assert_eq!(code, 2);
}

// ---- the typical app profile row (feature melt-native-provider-typical-app-profile) -----------------------------

use melt_runtime::native_default_gate::{
    evaluate, inventory_for, today, today_for, DeliveryDeclared, ProofKind, Provider, Refusal,
    Tier, NATIVE_DELIVERY, TYPICAL_REAL_RUN,
};

const TYPICAL: &str = "melt-typical-app-profile";

/// Today's matrix with every other row made to pass, so only the typical row can refuse.
fn only_typical_can_refuse() -> melt_runtime::native_default_gate::GateInput {
    let mut i = today();
    i.owner_decision_recorded = true;
    let base = i.cutover_base.clone();
    for c in i.consumers.iter_mut() {
        if c.not_native.is_some() || c.id == TYPICAL {
            continue;
        }
        c.gaps.clear();
        c.proofs.retain(|p| p.provider == Provider::Legacy);
        for &k in &c.required.clone() {
            c.proofs.push(melt_runtime::native_default_gate::Proof {
                provider: Provider::Native,
                kind: k,
                tier: Tier::RealAdvisory,
                base: base.clone(),
                evidence: "synthetic".into(),
            });
        }
    }
    i
}

fn real_proof(kind: ProofKind, base: &str) -> melt_runtime::native_default_gate::Proof {
    melt_runtime::native_default_gate::Proof {
        provider: Provider::Native,
        kind,
        tier: Tier::RealAdvisory,
        base: base.into(),
        evidence: "native_typical_real.rs".into(),
    }
}

#[test]
fn the_matrix_names_the_typical_profile_with_its_mapping_gaps_closed_and_its_tier() {
    let (code, out) = gate(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains(&format!("refused: {TYPICAL}:")), "{out}");
    let i = today();
    let row = i
        .consumers
        .iter()
        .find(|c| c.id == TYPICAL)
        .expect("the row exists");
    let fields: Vec<&str> = row.gaps.iter().map(|g| g.field.as_str()).collect();
    // Closed in Melt: jobs map, secrets map to files, the worker's incarnation is asked for, user stays refused
    // by the mapping and is not a profile need.
    for closed in ["jobs", "user", "ports", "network"] {
        assert!(!fields.contains(&closed), "{closed} is closed: {fields:?}");
    }
    // The real server declares incarnation_env, and with it env delivery, so both close
    // (melt-native-gaps-after-fastenv-delivery). No capability declares file delivery, so secrets stay named.
    assert_eq!(i.delivery, NATIVE_DELIVERY);
    for closed in ["env", "env.MELT_INCARNATION_ID"] {
        assert!(
            !fields.contains(&closed),
            "{closed} is declared: {fields:?}"
        );
    }
    assert!(fields.contains(&"secrets"), "{fields:?}");
    assert!(
        out.contains("native delivery declared: env true, files false, incarnation_env true"),
        "{out}"
    );
    // The real-server run is recorded with its date and commit. It is the row's only RealAdvisory proof: useful
    // work, on the commit it ran at. Every other native proof is Fixture or Unit.
    let run = TYPICAL_REAL_RUN.expect("the real run is recorded");
    assert_eq!(run.date, "2026-11-06");
    assert!(run
        .evidence
        .starts_with(&format!("RealAdvisory on {}:", run.commit)));
    let (real, rest): (Vec<_>, Vec<_>) = row
        .proofs
        .iter()
        .partition(|p| p.tier == Tier::RealAdvisory);
    assert_eq!(real.len(), 1, "{:?}", row.proofs);
    assert_eq!(real[0].kind, ProofKind::UsefulWork);
    assert_eq!(real[0].base, run.commit);
    assert!(real[0].evidence.contains(run.date), "{}", real[0].evidence);
    assert!(rest
        .iter()
        .all(|p| p.provider == Provider::Native && p.tier <= Tier::Fixture));
}

#[test]
fn defeat_run_a_fixture_proof_of_the_typical_profile_is_refused_as_weaker_tier() {
    let mut i = only_typical_can_refuse();
    i.consumers
        .iter_mut()
        .find(|c| c.id == TYPICAL)
        .unwrap()
        .gaps
        .clear();
    let v = evaluate(&i);
    assert!(!v.accepted());
    // Failure, rollback and assurance have only Fixture or Unit proofs. Useful work has the recorded real run,
    // which is on its own commit and so refused as stale, never accepted.
    let run = TYPICAL_REAL_RUN.expect("the real run is recorded");
    for r in &v.refusals {
        match r {
            Refusal::WeakerTier {
                consumer,
                best,
                kind,
                ..
            } => {
                assert_eq!(consumer, TYPICAL);
                assert!(*best <= Tier::Fixture);
                assert_ne!(*kind, ProofKind::UsefulWork);
            }
            Refusal::StaleBase {
                consumer,
                kind,
                proof_base,
                ..
            } => {
                assert_eq!(consumer, TYPICAL);
                assert_eq!(*kind, ProofKind::UsefulWork);
                assert_eq!(proof_base, run.commit);
            }
            other => panic!("only WeakerTier and the real run's StaleBase are expected: {other:?}"),
        }
    }
    assert_eq!(v.refusals.len(), 4, "{:?}", v.refusals);
}

#[test]
fn defeat_run_removing_the_real_server_proof_of_the_typical_profile_is_refused_as_missing() {
    let mut i = only_typical_can_refuse();
    let base = i.cutover_base.clone();
    let row = i.consumers.iter_mut().find(|c| c.id == TYPICAL).unwrap();
    row.gaps.clear();
    row.proofs.clear();
    for k in [
        ProofKind::UsefulWork,
        ProofKind::Failure,
        ProofKind::Rollback,
        ProofKind::Assurance,
    ] {
        row.proofs.push(real_proof(k, &base));
    }
    assert!(evaluate(&i).accepted(), "{:?}", evaluate(&i).refusals);
    // Remove the real-server useful-work proof: the gate refuses it as missing.
    i.consumers
        .iter_mut()
        .find(|c| c.id == TYPICAL)
        .unwrap()
        .proofs
        .retain(|p| p.kind != ProofKind::UsefulWork);
    assert_eq!(
        evaluate(&i).refusals,
        vec![Refusal::MissingProof {
            consumer: TYPICAL.into(),
            kind: ProofKind::UsefulWork
        }]
    );
    // With the gaps of today the row stays refused even with every real proof.
    let mut j = only_typical_can_refuse();
    let row = j.consumers.iter_mut().find(|c| c.id == TYPICAL).unwrap();
    row.proofs = vec![
        real_proof(ProofKind::UsefulWork, &base),
        real_proof(ProofKind::Failure, &base),
        real_proof(ProofKind::Rollback, &base),
        real_proof(ProofKind::Assurance, &base),
    ];
    assert!(matches!(
        evaluate(&j).refusals.as_slice(),
        [Refusal::ProfileUnsupported { consumer, .. }] if consumer == TYPICAL
    ));
}

// ---- delivery gaps follow the provider's declaration (feature melt-native-gaps-after-fastenv-delivery) -----------

fn typical_capabilities(declared: &DeliveryDeclared) -> Vec<String> {
    inventory_for(declared)
        .into_iter()
        .find(|c| c.id == TYPICAL)
        .unwrap()
        .gaps
        .into_iter()
        .map(|g| g.capability)
        .collect()
}

#[test]
fn a_provider_that_declares_delivery_has_no_delivery_gap_on_the_typical_row() {
    let all = DeliveryDeclared {
        env: true,
        files: true,
        incarnation_env: true,
    };
    let c = typical_capabilities(&all);
    for d in ["env-delivery", "file-delivery", "incarnation-env"] {
        assert!(!c.contains(&d.to_string()), "{d}: {c:?}");
    }
    // The mounts stay, and the row stays refused with Fixture and Unit proofs.
    assert!(c.contains(&"image-tree-mount".to_string()), "{c:?}");
    let v = evaluate(&today_for(&all));
    assert!(v.refusals.iter().any(|r| matches!(
        r,
        Refusal::WeakerTier { consumer, .. } if consumer == TYPICAL
    )));
}

#[test]
fn defeat_run_a_provider_without_the_delivery_capability_still_shows_the_three_gaps() {
    let c = typical_capabilities(&DeliveryDeclared::NONE);
    for d in ["env-delivery", "file-delivery", "incarnation-env"] {
        assert!(c.contains(&d.to_string()), "{d}: {c:?}");
    }
    let v = evaluate(&today_for(&DeliveryDeclared::NONE));
    let Some(Refusal::ProfileUnsupported { gaps, .. }) = v
        .refusals
        .iter()
        .find(|r| matches!(r, Refusal::ProfileUnsupported { consumer, .. } if consumer == TYPICAL))
    else {
        panic!("{:?}", v.refusals)
    };
    for d in ["env-delivery", "file-delivery", "incarnation-env"] {
        assert!(gaps.iter().any(|g| g.capability == d), "{d}: {gaps:?}");
    }
}
