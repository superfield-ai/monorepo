//! Typed transaction signing against a local chain fixture (testing-design
//! A3). The fixture builds transactions with its own RLP encoder and accepts a
//! signature only after verifying it with the public key, independent of the
//! signing code.

use super::*;
use ccsd_protocol::PUBLIC_KEY_LEN;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};

const UID: u32 = 1000;
const CHAIN: u64 = 31337;
const TO: [u8; 20] = [0xab; 20];

fn rlp_str(b: &[u8]) -> Vec<u8> {
    if b.len() == 1 && b[0] < 0x80 {
        return b.to_vec();
    }
    let mut out = len_prefix(0x80, b.len());
    out.extend_from_slice(b);
    out
}

fn len_prefix(base: u8, len: usize) -> Vec<u8> {
    if len < 56 {
        vec![base + len as u8]
    } else {
        let be: Vec<u8> = len
            .to_be_bytes()
            .into_iter()
            .skip_while(|&x| x == 0)
            .collect();
        let mut v = vec![base + 55 + be.len() as u8];
        v.extend(be);
        v
    }
}

fn rlp_uint(n: u64) -> Vec<u8> {
    let be: Vec<u8> = n
        .to_be_bytes()
        .into_iter()
        .skip_while(|&x| x == 0)
        .collect();
    rlp_str(&be)
}

struct Tx {
    chain: u64,
    nonce: u64,
    fee: u64,
    to: Vec<u8>,
    value: u64,
    data: Vec<u8>,
}

impl Tx {
    fn new(nonce: u64) -> Self {
        Tx {
            chain: CHAIN,
            nonce,
            fee: 100,
            to: TO.to_vec(),
            value: 5,
            data: vec![],
        }
    }
    fn bytes(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for f in [
            rlp_uint(self.chain),
            rlp_uint(self.nonce),
            rlp_uint(1),
            rlp_uint(self.fee),
            rlp_uint(21000),
            rlp_str(&self.to),
            rlp_uint(self.value),
            rlp_str(&self.data),
            vec![0xc0],
        ] {
            body.extend(f);
        }
        let mut out = vec![0x02];
        out.extend(len_prefix(0xc0, body.len()));
        out.extend(body);
        out
    }
}

/// The fixture node: it verifies independently and tracks the account nonce.
struct Chain {
    public: [u8; PUBLIC_KEY_LEN],
    next_nonce: u64,
}

impl Chain {
    fn submit(&mut self, payload: &[u8], nonce: u64, sig: &[u8; 64]) -> bool {
        let vk = VerifyingKey::from_sec1_bytes(&self.public).unwrap();
        let mut signed = TYPED_SIGN_DOMAIN.to_vec();
        signed.push(FORMAT_EVM_TRANSFER_1559);
        signed.extend_from_slice(payload);
        let ok = vk
            .verify(&signed, &Signature::from_slice(sig).unwrap())
            .is_ok();
        if ok && nonce == self.next_nonce {
            self.next_nonce += 1;
            return true;
        }
        false
    }
}

fn policy(budget: u64) -> TypedPolicy {
    TypedPolicy {
        chain_ids: [CHAIN].into(),
        destinations: [TO].into(),
        max_fee_per_gas: 1000,
        max_value: 1_000_000,
        budget_per_key: budget,
        release_manifest: None,
    }
}

fn p256_bytes(sig: TypedSignature) -> [u8; 64] {
    match sig {
        TypedSignature::P256(b) => b,
        TypedSignature::Recoverable(_) => panic!("a P-256 key answered a recoverable signature"),
    }
}

fn digest(p: &[u8]) -> [u8; 32] {
    Sha256::digest(p).into()
}

struct Fixture {
    dir: tempfile::TempDir,
    keys: KeyStore,
    key: KeyId,
    chain: Chain,
}

impl Fixture {
    fn new() -> Self {
        let keys = KeyStore::default();
        let (key, public) = keys.create(UID).unwrap();
        Fixture {
            dir: tempfile::tempdir().unwrap(),
            keys,
            key,
            chain: Chain {
                public,
                next_nonce: 0,
            },
        }
    }
    fn signer(&self, budget: u64) -> TypedSigner {
        let ledger = Ledger::open(&self.dir.path().join("nonces")).unwrap();
        TypedSigner::new(policy(budget), ledger)
    }
    fn sign(
        &self,
        s: &TypedSigner,
        nonce: u64,
        payload: &[u8],
    ) -> Result<[u8; 64], TypedSignFault> {
        self.sign_as(s, UID, nonce, payload, digest(payload))
            .map(p256_bytes)
    }
    fn sign_as(
        &self,
        s: &TypedSigner,
        uid: u32,
        nonce: u64,
        payload: &[u8],
        approved_digest: [u8; 32],
    ) -> Result<TypedSignature, TypedSignFault> {
        s.sign(
            &self.keys,
            uid,
            &TypedRequest {
                key_id: self.key,
                format: FORMAT_EVM_TRANSFER_1559,
                nonce,
                approved_digest,
                payload,
            },
        )
    }
}

#[test]
fn an_accepted_transfer_is_signed_and_the_chain_accepts_it() {
    let mut f = Fixture::new();
    let s = f.signer(10);
    let p = Tx::new(0).bytes();
    let sig = f.sign(&s, 0, &p).unwrap();
    assert!(f.chain.submit(&p, 0, &sig));
    // The proof-of-possession domain does not verify as a transaction.
    let pop = f.keys.sign(UID, &f.key, &p).unwrap();
    assert!(!f.chain.submit(&p, 1, &pop));
}

#[test]
fn altered_bytes_after_approval_are_refused() {
    let f = Fixture::new();
    let s = f.signer(10);
    let p = Tx::new(0).bytes();
    let approved = digest(&p);
    for i in 0..p.len() {
        let mut q = p.clone();
        q[i] ^= 1;
        assert_eq!(
            f.sign_as(&s, UID, 0, &q, approved),
            Err(TypedSignFault::BytesAltered),
            "byte {i}"
        );
    }
    assert_eq!(f.signer_state(&s), None);
}

#[test]
fn defeat_without_the_digest_check_the_altered_bytes_are_signed() {
    let f = Fixture::new();
    let mut s = f.signer(10);
    s.skip_digest_check = true;
    let p = Tx::new(0).bytes();
    let mut q = Tx::new(0);
    q.value = 6;
    assert!(f.sign_as(&s, UID, 0, &q.bytes(), digest(&p)).is_ok());
}

impl Fixture {
    fn signer_state(&self, s: &TypedSigner) -> Option<(u64, u64)> {
        s.ledger_mut().state(&self.key)
    }
}

#[test]
fn an_unknown_format_is_refused() {
    let f = Fixture::new();
    let s = f.signer(10);
    let p = Tx::new(0).bytes();
    for format in [0u8, 2, 255] {
        let r = s.sign(
            &f.keys,
            UID,
            &TypedRequest {
                key_id: f.key,
                format,
                nonce: 0,
                approved_digest: digest(&p),
                payload: &p,
            },
        );
        assert_eq!(r, Err(TypedSignFault::UnknownFormat));
    }
}

#[test]
fn policy_and_shape_refusals() {
    let f = Fixture::new();
    let s = f.signer(100);
    let check = |tx: Tx, want: TypedSignFault| {
        let p = tx.bytes();
        assert_eq!(f.sign(&s, tx.nonce, &p), Err(want));
    };
    let mut t = Tx::new(0);
    t.chain = 1;
    check(t, TypedSignFault::ChainNotAllowed);
    let mut t = Tx::new(0);
    t.to = vec![0xcd; 20];
    check(t, TypedSignFault::DestinationNotAllowed);
    let mut t = Tx::new(0);
    t.fee = 1001;
    check(t, TypedSignFault::FeeTooHigh);
    let mut t = Tx::new(0);
    t.value = 2_000_000;
    check(t, TypedSignFault::ValueTooHigh);
    let mut t = Tx::new(0);
    t.data = vec![1, 2, 3];
    check(t, TypedSignFault::NotATransfer);
    let mut t = Tx::new(0);
    t.to = vec![];
    check(t, TypedSignFault::NotATransfer);
    // Wrong type byte, trailing byte, truncation, non-canonical length.
    let good = Tx::new(0).bytes();
    for bad in [
        [vec![0x01], good[1..].to_vec()].concat(),
        [good.clone(), vec![0]].concat(),
        good[..good.len() - 1].to_vec(),
        vec![],
        vec![0x02, 0xf8, 0x01, 0x00],
    ] {
        assert_eq!(f.sign(&s, 0, &bad), Err(TypedSignFault::Malformed));
    }
    // The request nonce must be the transaction's nonce.
    let p = Tx::new(3).bytes();
    assert_eq!(f.sign(&s, 4, &p), Err(TypedSignFault::NonceMismatch));
    assert_eq!(f.signer_state(&s), None);
}

#[test]
fn another_uid_cannot_sign_or_burn_a_nonce() {
    let f = Fixture::new();
    let s = f.signer(10);
    let p = Tx::new(0).bytes();
    assert_eq!(
        f.sign_as(&s, UID + 1, 0, &p, digest(&p)),
        Err(TypedSignFault::Key(KeyError::NotOwner))
    );
    assert_eq!(f.signer_state(&s), None);
    assert!(f.sign(&s, 0, &p).is_ok());
}

#[test]
fn a_replayed_or_reused_nonce_is_refused_and_so_is_a_lower_one() {
    let f = Fixture::new();
    let s = f.signer(10);
    assert!(f.sign(&s, 0, &Tx::new(0).bytes()).is_ok());
    assert!(f.sign(&s, 5, &Tx::new(5).bytes()).is_ok());
    for n in [0u64, 5, 3] {
        assert_eq!(
            f.sign(&s, n, &Tx::new(n).bytes()),
            Err(TypedSignFault::NonceReused)
        );
    }
}

#[test]
fn concurrent_requests_for_one_nonce_make_one_signature() {
    let f = Fixture::new();
    let s = f.signer(10);
    let p = Tx::new(0).bytes();
    let wins = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..8)
            .map(|_| sc.spawn(|| f.sign(&s, 0, &p).is_ok()))
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap())
            .filter(|&ok| ok)
            .count()
    });
    assert_eq!(wins, 1);
}

#[test]
fn the_nonce_and_the_budget_survive_a_restart() {
    let f = Fixture::new();
    {
        let s = f.signer(2);
        assert!(f.sign(&s, 0, &Tx::new(0).bytes()).is_ok());
        assert!(f.sign(&s, 1, &Tx::new(1).bytes()).is_ok());
    }
    let s = f.signer(2);
    assert_eq!(
        f.sign(&s, 1, &Tx::new(1).bytes()),
        Err(TypedSignFault::NonceReused)
    );
    assert_eq!(
        f.sign(&s, 2, &Tx::new(2).bytes()),
        Err(TypedSignFault::BudgetExhausted)
    );
    // The ledger holds ids, nonces and tags only.
    let raw = std::fs::read(f.dir.path().join("nonces")).unwrap();
    assert_eq!(raw.len(), 2 * RECORD_LEN);
}

#[test]
fn a_budget_of_zero_signs_nothing_and_each_key_has_its_own_budget() {
    let f = Fixture::new();
    assert_eq!(
        f.sign(&f.signer(0), 0, &Tx::new(0).bytes()),
        Err(TypedSignFault::BudgetExhausted)
    );
    let s = f.signer(1);
    let (other, _) = f.keys.create(UID).unwrap();
    let p = Tx::new(0).bytes();
    let req = |key| TypedRequest {
        key_id: key,
        format: 1,
        nonce: 0,
        approved_digest: digest(&p),
        payload: &p,
    };
    assert!(s.sign(&f.keys, UID, &req(f.key)).is_ok());
    assert!(s.sign(&f.keys, UID, &req(other)).is_ok());
    assert_eq!(
        s.sign(&f.keys, UID, &req(f.key)),
        Err(TypedSignFault::NonceReused)
    );
}

#[test]
fn defeat_without_the_journal_write_a_restart_reuses_a_nonce() {
    let f = Fixture::new();
    {
        let s = f.signer(10);
        s.ledger_mut().skip_write = true;
        assert!(f.sign(&s, 0, &Tx::new(0).bytes()).is_ok());
    }
    let s = f.signer(10);
    // The reuse the ledger exists to stop.
    assert!(f.sign(&s, 0, &Tx::new(0).bytes()).is_ok());
}

#[test]
fn a_torn_tail_is_dropped_and_other_damage_refuses_the_ledger() {
    let f = Fixture::new();
    let path = f.dir.path().join("nonces");
    {
        let s = f.signer(10);
        f.sign(&s, 0, &Tx::new(0).bytes()).unwrap();
        f.sign(&s, 1, &Tx::new(1).bytes()).unwrap();
    }
    let mut raw = std::fs::read(&path).unwrap();
    let full = raw.clone();
    raw.truncate(raw.len() - 5);
    std::fs::write(&path, &raw).unwrap();
    let s = f.signer(10);
    assert_eq!(f.signer_state(&s), Some((0, 1)));
    drop(s);
    let mut bad = full;
    bad[KEY_ID_LEN + 7] ^= 1;
    std::fs::write(&path, &bad).unwrap();
    assert!(Ledger::open(&path).is_err());
}

#[test]
fn refusal_codes_are_distinct_and_clear_of_the_other_families() {
    use crate::runtime::code_map;
    let all = [
        TypedSignFault::UnknownFormat,
        TypedSignFault::BytesAltered,
        TypedSignFault::Malformed,
        TypedSignFault::NotATransfer,
        TypedSignFault::ChainNotAllowed,
        TypedSignFault::DestinationNotAllowed,
        TypedSignFault::FeeTooHigh,
        TypedSignFault::ValueTooHigh,
        TypedSignFault::NonceMismatch,
        TypedSignFault::NonceReused,
        TypedSignFault::BudgetExhausted,
        TypedSignFault::Unavailable,
        TypedSignFault::Key(KeyError::Unknown),
    ];
    let codes: BTreeSet<u16> = all.iter().map(|f| f.code()).collect();
    assert_eq!(codes.len(), all.len());
    assert!(*codes.first().unwrap() > code_map::WATCHER_BASE + 9);
}

// ---- secp256k1 keys (ADR 0020) ----

use k256::ecdsa::{RecoveryId, Signature as KSig, VerifyingKey as KVerifying};
use sha3::Keccak256 as K;

/// The independent chain side: it hashes with its own keccak call, recovers the
/// signer from `r || s || v` and compares the 20-byte address. It shares no code
/// with the signing path beyond the curve library's recovery routine.
fn recovered_address(payload: &[u8], sig: &[u8; 65]) -> Option<[u8; 20]> {
    let hash: [u8; 32] = K::digest(payload).into();
    let s = KSig::from_slice(&sig[..64]).ok()?;
    // A chain refuses a high-S signature.
    if s.normalize_s() != s {
        return None;
    }
    let rec = RecoveryId::from_byte(sig[64])?;
    let vk = KVerifying::recover_from_prehash(&hash, &s, rec).ok()?;
    let public: [u8; 65] = vk.to_sec1_point(false).as_bytes().try_into().unwrap();
    Some(address_of(&public))
}

fn address_of(public: &[u8; 65]) -> [u8; 20] {
    let h = K::digest(&public[1..]);
    h[12..].try_into().unwrap()
}

struct KFixture {
    f: Fixture,
    address: [u8; 20],
}

impl KFixture {
    fn new() -> Self {
        let mut f = Fixture::new();
        let (key, public) = f.keys.create_secp256k1(UID).unwrap();
        f.key = key;
        f.chain.public = public;
        KFixture {
            address: address_of(&public),
            f,
        }
    }
    fn sign(&self, s: &TypedSigner, nonce: u64, p: &[u8]) -> Result<[u8; 65], TypedSignFault> {
        self.sign_with(s, nonce, p, digest(p))
    }
    fn sign_with(
        &self,
        s: &TypedSigner,
        nonce: u64,
        p: &[u8],
        approved: [u8; 32],
    ) -> Result<[u8; 65], TypedSignFault> {
        match self.f.sign_as(s, UID, nonce, p, approved)? {
            TypedSignature::Recoverable(b) => Ok(b),
            TypedSignature::P256(_) => panic!("a secp256k1 key answered a P-256 signature"),
        }
    }
}

#[test]
fn the_hash_and_the_address_match_known_vectors() {
    let empty = K::digest(b"");
    assert_eq!(
        hex::encode(empty),
        "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
    );
    // The address of private key 1 (the generator point), a published vector.
    let mut one = [0u8; 32];
    one[31] = 1;
    let one = k256::ecdsa::SigningKey::from_slice(&one).unwrap();
    let public: [u8; 65] = one
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .try_into()
        .unwrap();
    assert_eq!(
        hex::encode(address_of(&public)),
        "7e5f4552091a69125d5dfcb7b8c2659029395bdf"
    );
}

#[test]
fn a_secp256k1_signature_recovers_to_the_keys_address() {
    let k = KFixture::new();
    let s = k.f.signer(10);
    for n in 0..4u64 {
        let p = Tx::new(n).bytes();
        let sig = k.sign(&s, n, &p).unwrap();
        assert!(sig[64] <= 1);
        assert_eq!(recovered_address(&p, &sig), Some(k.address));
    }
}

#[test]
fn defeat_a_signature_over_other_bytes_does_not_recover_to_the_approved_transaction() {
    let k = KFixture::new();
    let mut s = k.f.signer(10);
    s.skip_digest_check = true;
    let approved = Tx::new(0).bytes();
    let mut other = Tx::new(0);
    other.value = 6;
    let other = other.bytes();
    let sig = k.sign_with(&s, 0, &other, digest(&approved)).unwrap();
    // The verifier, given the bytes the approver saw, does not find the key.
    assert_ne!(recovered_address(&approved, &sig), Some(k.address));
    assert_eq!(recovered_address(&other, &sig), Some(k.address));
}

#[test]
fn a_flipped_signature_bit_or_a_different_tx_does_not_recover() {
    let k = KFixture::new();
    let s = k.f.signer(10);
    let p = Tx::new(0).bytes();
    let sig = k.sign(&s, 0, &p).unwrap();
    for i in 0..64 {
        let mut bad = sig;
        bad[i] ^= 1;
        assert_ne!(recovered_address(&p, &bad), Some(k.address), "byte {i}");
    }
    let mut q = p.clone();
    *q.last_mut().unwrap() ^= 1;
    assert_ne!(recovered_address(&q, &sig), Some(k.address));
}

#[test]
fn the_digest_nonce_budget_and_ownership_refusals_hold_for_a_secp256k1_key() {
    let k = KFixture::new();
    let s = k.f.signer(2);
    let p = Tx::new(0).bytes();
    let approved = digest(&p);
    for i in 0..p.len() {
        let mut bad = p.clone();
        bad[i] ^= 1;
        assert_eq!(
            k.sign_with(&s, 0, &bad, approved),
            Err(TypedSignFault::BytesAltered)
        );
    }
    assert_eq!(k.f.signer_state(&s), None);
    assert_eq!(
        k.f.sign_as(&s, UID + 1, 0, &p, approved),
        Err(TypedSignFault::Key(KeyError::NotOwner))
    );
    assert!(k.sign(&s, 0, &p).is_ok());
    assert_eq!(k.sign(&s, 0, &p), Err(TypedSignFault::NonceReused));
    assert!(k.sign(&s, 3, &Tx::new(3).bytes()).is_ok());
    assert_eq!(
        k.sign(&s, 4, &Tx::new(4).bytes()),
        Err(TypedSignFault::BudgetExhausted)
    );
    // Both survive a restart.
    drop(s);
    let s = k.f.signer(2);
    assert_eq!(
        k.sign(&s, 3, &Tx::new(3).bytes()),
        Err(TypedSignFault::NonceReused)
    );
    assert_eq!(
        k.sign(&s, 9, &Tx::new(9).bytes()),
        Err(TypedSignFault::BudgetExhausted)
    );
}

#[test]
fn a_secp256k1_key_never_signs_proof_of_possession_and_a_p256_key_never_signs_recoverably() {
    let k = KFixture::new();
    assert_eq!(
        k.f.keys.sign(UID, &k.f.key, b"challenge"),
        Err(KeyError::WrongKind)
    );
    let (p256_key, _) = k.f.keys.create(UID).unwrap();
    assert_eq!(
        k.f.keys.sign_recoverable(UID, &p256_key, &[0; 32]),
        Err(KeyError::WrongKind)
    );
}

// ---- format 2: the Melt release manifest (ADR 0040) ----

mod release {
    use super::*;
    use crate::audit::{Action, AuditRecord};
    use crate::daemon::{Config as DaemonConfig, Daemon};
    use crate::release_manifest::MAX_MANIFEST_LEN;
    use crate::runtime::{verify_audit_trail, Config, Refusal, Runtime};
    use crate::vault::VaultFault;
    use ccsd_protocol::{read_frame, write_frame, Frame, Message};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    const ADMIN: u32 = 1;
    const GOLDEN: &[u8] = include_bytes!("../tests/data/release_manifest_v1.json");

    /// A real store with a vault, and one code-signing key owned by [`UID`].
    struct Store {
        dir: tempfile::TempDir,
        rt: Arc<Runtime>,
        keys: KeyStore,
        key: KeyId,
        public: [u8; PUBLIC_KEY_LEN],
    }

    fn config(dir: &std::path::Path) -> Config {
        let mut cfg = Config::new(dir, [9; 16]);
        cfg.admins = [ADMIN].into();
        cfg.responders = [ADMIN].into();
        cfg
    }

    /// The golden manifest's environment and name, plus `qa` and `other` so a
    /// refusal below is for the reason it names.
    fn release_policy(budget: u64) -> TypedPolicy {
        let m = release_manifest::parse(GOLDEN).unwrap();
        TypedPolicy {
            release_manifest: Some(ReleaseManifestPolicy {
                environments: [m.environment, "qa".into()].into(),
                names: [m.name, "other".into()].into(),
                budget_per_key: budget,
            }),
            ..policy(10)
        }
    }

    fn golden_version() -> u64 {
        release_manifest::parse(GOLDEN).unwrap().version
    }

    /// The golden manifest at another version.
    fn at_version(v: u64) -> Vec<u8> {
        let text = std::str::from_utf8(GOLDEN).unwrap();
        let old = format!("\"version\":{},", golden_version());
        assert!(text.contains(&old));
        text.replace(&old, &format!("\"version\":{v},"))
            .into_bytes()
    }

    impl Store {
        fn new() -> Self {
            Self::with(|_| {})
        }

        fn with(change: impl FnOnce(&mut Config)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config(dir.path());
            change(&mut cfg);
            let rt = Runtime::bootstrap(cfg).unwrap();
            rt.init_vault(ADMIN).unwrap();
            let keys = KeyStore::default();
            let (key, public) = rt
                .signing_key_create(ADMIN, UID, "web-dev", 1, &keys)
                .unwrap();
            Store {
                rt: Arc::new(rt),
                dir,
                keys,
                key,
                public,
            }
        }

        fn signer(&self, policy: TypedPolicy) -> TypedSigner {
            let ledger = Ledger::open(&self.dir.path().join("nonces")).unwrap();
            TypedSigner::new(policy, ledger)
        }

        fn request(
            &self,
            s: &TypedSigner,
            key_id: KeyId,
            nonce: u64,
            payload: &[u8],
            approved: [u8; 32],
        ) -> Result<[u8; 64], TypedSignFault> {
            s.sign_audited(
                &self.keys,
                UID,
                &TypedRequest {
                    key_id,
                    format: FORMAT_MELT_RELEASE_MANIFEST,
                    nonce,
                    approved_digest: approved,
                    payload,
                },
                Some(self.rt.as_ref()),
            )
            .map(p256_bytes)
        }

        fn sign(
            &self,
            s: &TypedSigner,
            nonce: u64,
            payload: &[u8],
        ) -> Result<[u8; 64], TypedSignFault> {
            self.request(s, self.key, nonce, payload, digest(payload))
        }

        /// `(outcome, detail)` of every audit record of `action`.
        fn records(&self, action: Action) -> Vec<(u16, [u8; 32])> {
            let mut out = Vec::new();
            crate::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
                if let Some(a) = a {
                    let r = AuditRecord::decode(&a.bytes).unwrap();
                    if r.action == action as u8 {
                        out.push((r.outcome, r.detail));
                    }
                }
                Ok(())
            })
            .unwrap();
            out
        }

        fn releases(&self) -> Vec<(u16, [u8; 32])> {
            self.records(Action::ReleaseManifestSign)
        }

        fn verify_audit(&self) {
            verify_audit_trail(&self.dir.path().join("journal.log")).unwrap();
        }
    }

    /// The independent verifier: its own domain concatenation and `p256`.
    fn verifies(public: &[u8; PUBLIC_KEY_LEN], manifest: &[u8], sig: &[u8; 64]) -> bool {
        let mut signed = b"ccsd-typed-sign-v1\0".to_vec();
        assert_eq!(signed, TYPED_SIGN_DOMAIN);
        signed.push(0x02);
        signed.extend_from_slice(manifest);
        let sig = Signature::from_slice(sig).unwrap();
        assert_eq!(sig.normalize_s(), sig, "high S");
        VerifyingKey::from_sec1_bytes(public)
            .unwrap()
            .verify(&signed, &sig)
            .is_ok()
    }

    #[test]
    fn the_golden_manifest_signs_and_every_single_byte_change_is_refused_before_the_key() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let approved = digest(GOLDEN);
        for i in 0..GOLDEN.len() {
            let mut q = GOLDEN.to_vec();
            q[i] ^= 1;
            let got = st.request(&s, st.key, v, &q, approved);
            assert_eq!(got, Err(TypedSignFault::BytesAltered), "byte {i}");
            assert_eq!(got.unwrap_err().code(), 111);
        }
        // No version was spent and no signature was recorded.
        assert_eq!(s.ledger_mut().state(&st.key), None);
        assert!(st.releases().iter().all(|r| r.0 == 211));

        let sig = st.sign(&s, v, GOLDEN).unwrap();
        assert!(verifies(&st.public, GOLDEN, &sig));
        assert!(!verifies(&st.public, &at_version(v + 1), &sig));
        assert_eq!(s.ledger_mut().state(&st.key), Some((v, 1)));
    }

    #[test]
    fn each_format_2_refusal_has_its_code_and_its_audit_record() {
        let st = Store::new();
        let s = st.signer(release_policy(2));
        let v = golden_version();
        let text = std::str::from_utf8(GOLDEN).unwrap().to_string();
        let m: serde_json::Value = serde_json::from_slice(GOLDEN).unwrap();
        let sha = m["files"][0]["sha256"].as_str().unwrap().to_string();
        let environment = m["environment"].as_str().unwrap().to_string();
        let name = m["name"].as_str().unwrap().to_string();
        let hex = "0".repeat(64);
        let file = |p: &str| format!(r#"{{"path":"{p}","sha256":"{hex}","size":1}}"#);
        let with_files = |files: Vec<String>| {
            let at = text.find("\"files\":[").unwrap();
            format!("{}\"files\":[{}]}}", &text[..at], files.join(",")).into_bytes()
        };
        let swap = |from: &str, to: &str| {
            assert!(text.contains(from), "{from}");
            text.replacen(from, to, 1).into_bytes()
        };
        // The rebuilt forms are canonical, so only the named change refuses.
        assert!(release_manifest::parse(&with_files(vec![file("a"), file("b")])).is_ok());
        // Valid in every field, and longer than the format's limit.
        let long = with_files(
            (0..320)
                .map(|i| file(&format!("{i:04}{}", "a".repeat(96))))
                .collect(),
        );
        assert!(long.len() > MAX_MANIFEST_LEN && long.len() <= 65_536);
        let env_field = format!("\"environment\":\"{environment}\"");
        let name_field = format!("\"name\":\"{name}\"");
        let escaped = format!("\\u{:04x}{}", name.as_bytes()[0], &name[1..]);
        let malformed: Vec<(&str, Vec<u8>)> = vec![
            ("added whitespace", swap("{", "{ ")),
            (
                "a key out of order",
                swap(
                    &format!("{env_field},{name_field}"),
                    &format!("{name_field},{env_field}"),
                ),
            ),
            ("unsorted files", with_files(vec![file("b"), file("a")])),
            ("a repeated path", with_files(vec![file("a"), file("a")])),
            ("upper-case hex", swap(&sha, &sha.to_uppercase())),
            (
                "an escaped string",
                swap(&name_field, &format!("\"name\":\"{escaped}\"")),
            ),
            ("version 0", at_version(0)),
            (
                "a path named manifest.json",
                with_files(vec![file("manifest.json")]),
            ),
            ("over 61440 bytes", long),
        ];
        let mut want = Vec::new();
        let mut refuse = |s: &TypedSigner, why: &str, nonce: u64, p: &[u8], code: u16| {
            let got = st.sign(s, nonce, p).map_err(|f| f.code());
            assert_eq!(got, Err(code), "{why}");
            want.push((100 + code, digest(p)));
        };
        for (why, p) in &malformed {
            let nonce = if *why == "version 0" { 0 } else { v };
            refuse(&s, why, nonce, p, 112);
        }
        refuse(
            &s,
            "environment not in policy",
            v,
            &swap(&env_field, "\"environment\":\"prod\""),
            123,
        );
        refuse(
            &s,
            "name not in policy",
            v,
            &swap(&name_field, "\"name\":\"stranger\""),
            124,
        );
        refuse(&s, "nonce is not the version", v + 1, GOLDEN, 118);
        assert_eq!(s.ledger_mut().state(&st.key), None);

        st.sign(&s, v, GOLDEN).unwrap();
        want.push((0, digest(GOLDEN)));
        let mut refuse = |s: &TypedSigner, why: &str, nonce: u64, p: &[u8], code: u16| {
            let got = st.sign(s, nonce, p).map_err(|f| f.code());
            assert_eq!(got, Err(code), "{why}");
            want.push((100 + code, digest(p)));
        };
        refuse(&s, "a replayed version", v, GOLDEN, 119);
        refuse(&s, "a rollback", v - 1, &at_version(v - 1), 119);
        st.sign(&s, v + 1, &at_version(v + 1)).unwrap();
        want.push((0, digest(&at_version(v + 1))));
        let mut refuse = |s: &TypedSigner, why: &str, nonce: u64, p: &[u8], code: u16| {
            let got = st.sign(s, nonce, p).map_err(|f| f.code());
            assert_eq!(got, Err(code), "{why}");
            want.push((100 + code, digest(p)));
        };
        refuse(&s, "the budget spent", v + 2, &at_version(v + 2), 120);
        drop(s);
        let none = st.signer(policy(10));
        refuse(
            &none,
            "no release_manifest policy",
            v + 3,
            &at_version(v + 3),
            110,
        );

        // One record for each request, in order, and the trail verifies.
        assert_eq!(st.releases(), want);
        st.verify_audit();
    }

    #[test]
    fn an_empty_policy_list_allows_nothing() {
        let st = Store::new();
        let mut p = release_policy(10);
        p.release_manifest.as_mut().unwrap().environments.clear();
        let s = st.signer(p);
        let got = st.sign(&s, golden_version(), GOLDEN);
        assert_eq!(got, Err(TypedSignFault::EnvironmentNotAllowed));
    }

    #[test]
    fn the_audit_write_failing_refuses_with_121_and_returns_no_signature() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let v = golden_version();
        st.sign(&s, v, GOLDEN).unwrap();
        st.rt
            .journal_fail_syncs()
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let got = st.sign(&s, v + 1, &at_version(v + 1));
        assert_eq!(got, Err(TypedSignFault::Unavailable));
        assert_eq!(got.unwrap_err().code(), 121);
        // The version is spent: the record is written after the ledger.
        assert_eq!(s.ledger_mut().state(&st.key), Some((v + 1, 2)));
    }

    /// ADR 0010: a refusal that cannot be recorded is not answered with its
    /// own code.
    #[test]
    fn a_refusal_the_journal_cannot_record_answers_journal_fault() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        st.rt
            .journal_fail_appends()
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let got = st.sign(&s, golden_version() + 1, GOLDEN).unwrap_err();
        assert_eq!(
            got,
            TypedSignFault::Runtime(crate::runtime::Refusal::JournalFault.code())
        );
    }

    #[test]
    fn without_an_audit_side_nothing_is_signed() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let r = s.sign(
            &st.keys,
            UID,
            &TypedRequest {
                key_id: st.key,
                format: FORMAT_MELT_RELEASE_MANIFEST,
                nonce: v,
                approved_digest: digest(GOLDEN),
                payload: GOLDEN,
            },
        );
        assert_eq!(r, Err(TypedSignFault::Unavailable));
        assert_eq!(s.ledger_mut().state(&st.key), None);
    }

    #[test]
    fn a_denial_refuses_before_the_version_is_spent_and_is_recorded() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let v = golden_version();
        st.rt
            .deny(ADMIN, crate::latch::Scope::Principal(UID))
            .unwrap();
        let got = st.sign(&s, v, GOLDEN).unwrap_err();
        assert_eq!(got.code(), Refusal::Denied.code());
        assert_eq!(s.ledger_mut().state(&st.key), None);
        assert_eq!(st.releases(), vec![(100 + got.code(), digest(GOLDEN))]);
        st.verify_audit();
    }

    /// ADR 0032: sixty seconds without a retention receipt, and nothing is
    /// signed. The refusal is a release manifest record.
    #[test]
    fn the_audit_deadline_refuses_before_the_version_is_spent_and_is_recorded() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let time = Arc::new(AtomicU64::new(1_000));
        let clock = Arc::clone(&time);
        let st = Store::with(|c| {
            c.clock = Arc::new(move || clock.load(Ordering::SeqCst));
            c.receipts = Some(crate::runtime::ReceiptSetup {
                pinned: Vec::new(),
                trust: crate::receipt::Trust::Receipts,
                profile: crate::platform::Profile::Development,
                shippers: Default::default(),
                verifiers: Default::default(),
                defeat_trust_unsigned_ack: false,
                defeat_skip_hash_match: false,
                defeat_keep_pins: Vec::new(),
            });
        });
        let s = st.signer(release_policy(10));
        let v = golden_version();
        st.sign(&s, v, GOLDEN).unwrap();
        time.fetch_add(61, Ordering::SeqCst);
        let next = at_version(v + 1);
        assert_eq!(st.sign(&s, v + 1, &next), Err(TypedSignFault::Runtime(22)));
        assert_eq!(s.ledger_mut().state(&st.key), Some((v, 1)));
        assert_eq!(
            st.releases(),
            vec![(0, digest(GOLDEN)), (122, digest(&next))]
        );
        assert!(st.records(Action::TypedSign).is_empty());
        st.verify_audit();
    }

    /// The runtime's audit side, with a responder's denial sent while the
    /// signature is being made.
    struct DenyWhileSigning {
        rt: Arc<Runtime>,
        returned_first: std::sync::atomic::AtomicBool,
        denial: std::sync::Mutex<Option<std::thread::JoinHandle<bool>>>,
    }

    impl ReleaseAudit for DenyWhileSigning {
        fn admit(&self, uid: u32) -> Result<(), AuditRefused> {
            self.rt.admit(uid)
        }

        fn accepted(
            &self,
            uid: u32,
            key: KeyId,
            manifest: [u8; 32],
            sign: &mut dyn FnMut(),
        ) -> Result<(), AuditRefused> {
            self.rt.accepted(uid, key, manifest, &mut || {
                let rt = Arc::clone(&self.rt);
                let deny = std::thread::spawn(move || {
                    rt.deny(ADMIN, crate::latch::Scope::Principal(UID)).is_ok()
                });
                std::thread::sleep(std::time::Duration::from_millis(500));
                self.returned_first
                    .store(deny.is_finished(), std::sync::atomic::Ordering::SeqCst);
                *self.denial.lock().unwrap() = Some(deny);
                sign();
            })
        }

        fn refused(
            &self,
            uid: u32,
            key: Option<KeyId>,
            code: u16,
            manifest: [u8; 32],
        ) -> Result<(), AuditRefused> {
            self.rt.refused(uid, key, code, manifest)
        }
    }

    #[test]
    fn no_denial_returns_between_the_accepted_record_and_the_signature() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let probe = DenyWhileSigning {
            rt: Arc::clone(&st.rt),
            returned_first: Default::default(),
            denial: Default::default(),
        };
        let request = TypedRequest {
            key_id: st.key,
            format: FORMAT_MELT_RELEASE_MANIFEST,
            nonce: v,
            approved_digest: digest(GOLDEN),
            payload: GOLDEN,
        };
        assert!(s
            .sign_audited(&st.keys, UID, &request, Some(&probe))
            .is_ok());
        let deny = probe.denial.lock().unwrap().take().unwrap();
        assert!(deny.join().unwrap(), "the denial itself works");
        assert!(
            !probe
                .returned_first
                .load(std::sync::atomic::Ordering::SeqCst),
            "a denial returned before the signature was made"
        );
        let after = st.sign(&s, v + 1, &at_version(v + 1)).unwrap_err();
        assert_eq!(after.code(), Refusal::Denied.code());
    }

    fn pkcs8() -> p256::pkcs8::SecretDocument {
        use p256::pkcs8::EncodePrivateKey;
        crate::keys::random_signing_key()
            .unwrap()
            .to_pkcs8_der()
            .unwrap()
    }

    /// The store opens and every signing key loads, as at a `ccsd` start.
    fn reloads(st: Store) -> usize {
        let Store { dir, rt, .. } = st;
        drop(rt);
        let (rt, _) = Runtime::open(config(dir.path())).unwrap();
        rt.load_signing_keys(&KeyStore::default()).unwrap()
    }

    fn already_held() -> Refusal {
        Refusal::SigningKey(crate::signing_keys::SigningKeyFault::KeyAlreadyHeld)
    }

    /// A key the vault holds and this process has not loaded, as one a shard
    /// migration brought to a running daemon.
    #[test]
    fn a_key_in_the_vault_that_is_not_loaded_is_still_held_once() {
        let st = Store::new();
        let der = pkcs8();
        st.rt
            .signing_key_import(ADMIN, UID, "first", 1, der.as_bytes(), &st.keys)
            .unwrap();
        let unloaded = KeyStore::default();
        assert_eq!(
            st.rt
                .signing_key_import(ADMIN, UID, "second", 1, der.as_bytes(), &unloaded),
            Err(already_held())
        );
        assert_eq!(reloads(st), 2);
    }

    #[test]
    fn a_delete_whose_commit_fails_keeps_the_key_loaded_and_held_once() {
        let st = Store::new();
        let der = pkcs8();
        let (id, public) = st
            .rt
            .signing_key_import(ADMIN, UID, "first", 1, der.as_bytes(), &st.keys)
            .unwrap();
        // The new vault file cannot be written: nothing is journaled.
        let blocked = st.dir.path().join(crate::vault::VAULT_NEW_FILE);
        std::fs::create_dir(&blocked).unwrap();
        assert!(st.rt.signing_key_delete(ADMIN, "first", &st.keys).is_err());
        std::fs::remove_dir(&blocked).unwrap();

        // The vault still holds it, so it is still loaded and still signs.
        assert_eq!(
            st.rt.signing_key_public(UID, "first", &st.keys),
            Ok((id, public))
        );
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let sig = st.request(&s, id, v, GOLDEN, digest(GOLDEN)).unwrap();
        assert!(verifies(&public, GOLDEN, &sig));
        assert_eq!(
            st.rt
                .signing_key_import(ADMIN, UID, "second", 1, der.as_bytes(), &st.keys),
            Err(already_held())
        );
        st.verify_audit();
        assert_eq!(reloads(st), 2);
    }

    #[test]
    fn another_uid_cannot_sign_or_spend_a_version() {
        let st = Store::new();
        let s = st.signer(release_policy(10));
        let r = s.sign_audited(
            &st.keys,
            UID + 1,
            &TypedRequest {
                key_id: st.key,
                format: FORMAT_MELT_RELEASE_MANIFEST,
                nonce: golden_version(),
                approved_digest: digest(GOLDEN),
                payload: GOLDEN,
            },
            Some(st.rt.as_ref()),
        );
        assert_eq!(r, Err(TypedSignFault::Key(KeyError::NotOwner)));
        assert_eq!(s.ledger_mut().state(&st.key), None);
    }

    #[test]
    fn a_delete_erases_the_key_and_the_same_key_imported_again_keeps_its_versions() {
        use p256::pkcs8::EncodePrivateKey;
        let st = Store::new();
        let der = crate::keys::random_signing_key()
            .unwrap()
            .to_pkcs8_der()
            .unwrap();
        let import = |name: &str| {
            st.rt
                .signing_key_import(ADMIN, UID, name, 1, der.as_bytes(), &st.keys)
        };
        let (id, public) = import("imported").unwrap();
        assert_eq!(
            import("twice").unwrap_err(),
            Refusal::SigningKey(crate::signing_keys::SigningKeyFault::KeyAlreadyHeld)
        );
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let sig = st.request(&s, id, v, GOLDEN, digest(GOLDEN)).unwrap();
        assert!(verifies(&public, GOLDEN, &sig));

        assert_eq!(
            st.rt.signing_key_delete(UID, "imported", &st.keys),
            Err(Refusal::Unauthorized)
        );
        st.rt
            .signing_key_delete(ADMIN, "imported", &st.keys)
            .unwrap();
        assert_eq!(
            st.request(
                &s,
                id,
                v + 1,
                &at_version(v + 1),
                digest(&at_version(v + 1))
            ),
            Err(TypedSignFault::Key(KeyError::Unknown))
        );
        assert_eq!(import("imported").unwrap().0, id);
        assert_eq!(
            st.request(&s, id, v, GOLDEN, digest(GOLDEN)),
            Err(TypedSignFault::NonceReused)
        );
        // Create, import, delete and import are recorded with the public
        // key's digest, and each refusal without it.
        let changes = st.records(Action::SigningKeyChange);
        let hash: [u8; 32] = Sha256::digest(public).into();
        assert_eq!(changes[0], (0, Sha256::digest(st.public).into()));
        assert_eq!(changes[1], (0, hash));
        assert_eq!(changes[2], (250, [0; 32]));
        assert_eq!(changes[3], (141, [0; 32]));
        assert_eq!(&changes[4..], [(0, hash), (0, hash)]);
        st.verify_audit();
    }

    #[test]
    fn no_other_vault_call_reaches_a_code_signing_key() {
        let st = Store::new();
        let path = "/ccsd/signing-keys/web-dev";
        let refused = Refusal::Vault(VaultFault::BadName);
        assert_eq!(
            st.rt.import_secret(
                ADMIN,
                UID,
                path,
                1,
                "ccsd-signing-key",
                zeroize::Zeroizing::new(vec![1; 32]),
            ),
            Err(refused.clone())
        );
        assert_eq!(st.rt.retire_secret(ADMIN, path, 1), Err(refused));
        // The entry is untouched and still signs.
        let s = st.signer(release_policy(10));
        assert!(st.sign(&s, golden_version(), GOLDEN).is_ok());
    }

    #[test]
    fn a_loaded_key_has_the_same_id_after_a_reopen() {
        let st = Store::new();
        let Store {
            dir,
            rt,
            key,
            public,
            ..
        } = st;
        drop(rt);
        let (rt, _) = Runtime::open(config(dir.path())).unwrap();
        let keys = KeyStore::default();
        assert_eq!(rt.load_signing_keys(&keys).unwrap(), 1);
        assert_eq!(
            rt.signing_key_public(UID, "web-dev", &keys).unwrap(),
            (key, public)
        );
        assert_eq!(
            rt.signing_key_public(UID + 1, "web-dev", &keys),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            rt.signing_key_public(UID + 1, "absent", &keys),
            Err(Refusal::Unauthorized)
        );
    }

    fn call(socket: &std::path::Path, message: Message) -> Message {
        let mut s = UnixStream::connect(socket).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [3; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// The refusals as the daemon answers them.
    #[test]
    fn a_code_signing_key_and_a_workload_key_never_cross_operations() {
        let me = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.admins = [me].into();
        let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
        rt.init_vault(me).unwrap();
        rt.signing_key_create(me, me, "web-dev", 1, &KeyStore::default())
            .unwrap();
        let ledger = Ledger::open(&dir.path().join("nonces")).unwrap();
        let signer = Arc::new(TypedSigner::new(release_policy(10), ledger));
        let socket = dir.path().join("s");
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let daemon = {
            let _g = tokio_rt.enter();
            Daemon::bind(DaemonConfig {
                socket_path: socket.clone(),
                allowed_uids: [me].into(),
                frame_deadline: std::time::Duration::from_secs(5),
            })
            .unwrap()
        }
        .with_typed_signer(signer)
        .with_runtime(Arc::clone(&rt));
        assert_eq!(daemon.load_signing_keys().unwrap(), 1);
        tokio_rt.spawn(daemon.run());

        let Message::KeyInfo { key_id: code, .. } = call(
            &socket,
            Message::SigningKeyPublic {
                name: "web-dev".into(),
            },
        ) else {
            panic!("no code-signing key");
        };
        let Message::KeyInfo {
            key_id: workload, ..
        } = call(&socket, Message::KeyCreate)
        else {
            panic!("no workload key");
        };
        let typed = |key_id, format, nonce, payload: &[u8]| Message::KeySignTyped {
            key_id,
            format,
            nonce,
            approved_digest: digest(payload),
            payload: payload.to_vec(),
        };
        let wrong_class = Message::RuntimeRefused {
            code: 125,
            reason: "WrongClass".into(),
        };
        let tx = Tx::new(0).bytes();
        let v = golden_version();
        for request in [
            Message::KeySign {
                key_id: code,
                message: b"challenge".to_vec(),
            },
            typed(code, 1, 0, &tx),
            typed(workload, 2, v, GOLDEN),
            Message::KeyDelete(code),
        ] {
            assert_eq!(call(&socket, request), wrong_class);
        }
        // Each operation still works for its own class.
        assert!(matches!(
            call(&socket, typed(workload, 1, 0, &tx)),
            Message::Signature(_)
        ));
        assert!(matches!(
            call(&socket, typed(code, 2, v, GOLDEN)),
            Message::Signature(_)
        ));
        verify_audit_trail(&dir.path().join("journal.log")).unwrap();
    }

    // --- ccsd-signing-key-audit-bound-key-id-and-isolation (ADR 0040) ---

    use std::sync::atomic::{AtomicU64, Ordering};

    const T0: u64 = 1_700_000_000;

    /// A store whose clock the test moves. The handle sets the time.
    fn timed(change: impl FnOnce(&mut Config)) -> (Store, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(T0));
        let c = Arc::clone(&now);
        let st = Store::with(|cfg| {
            cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
            change(cfg);
        });
        (st, now)
    }

    /// A format 2 request `uid` makes that fails to parse (code 112).
    fn malformed_as(st: &Store, s: &TypedSigner, uid: u32) -> TypedSignFault {
        s.sign_audited(
            &st.keys,
            uid,
            &TypedRequest {
                key_id: st.key,
                format: FORMAT_MELT_RELEASE_MANIFEST,
                nonce: 1,
                approved_digest: digest(b"x"),
                payload: b"x",
            },
            Some(st.rt.as_ref()),
        )
        .unwrap_err()
    }

    /// Every audit record of `action`, decoded.
    fn rows(st: &Store, action: Action) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&st.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                if r.action == action as u8 {
                    out.push(r);
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn refusals(st: &Store) -> usize {
        rows(st, Action::ReleaseManifestSign)
            .iter()
            .filter(|r| r.outcome == 212)
            .count()
    }

    fn summaries(st: &Store) -> Vec<(u32, u64, u64)> {
        rows(st, Action::ReleaseManifestSign)
            .iter()
            .filter(|r| r.outcome == 227)
            .map(|r| {
                (
                    r.principal_uid,
                    u64::from_be_bytes(r.detail[..8].try_into().unwrap()),
                    u64::from_be_bytes(r.detail[8..16].try_into().unwrap()),
                )
            })
            .collect()
    }

    #[test]
    fn refusal_records_are_bounded_per_uid_and_summarized() {
        let (st, now) = timed(|_| {});
        let s = st.signer(release_policy(10));
        for _ in 0..100 {
            // Each reply carries its own code, written or not.
            assert_eq!(malformed_as(&st, &s, UID).code(), 112);
        }
        assert_eq!(refusals(&st), 32);
        assert!(summaries(&st).is_empty());
        // A second UID in the same window has its own 32.
        for _ in 0..40 {
            assert_eq!(malformed_as(&st, &s, 2000).code(), 112);
        }
        assert_eq!(refusals(&st), 64);
        // The first request after the window writes the summary, then its own.
        now.store(T0 + 61, Ordering::SeqCst);
        assert_eq!(malformed_as(&st, &s, UID).code(), 112);
        assert_eq!(summaries(&st), vec![(UID, 68, T0)]);
        assert_eq!(refusals(&st), 65);
        // The other UID's count waits for its own next request.
        assert_eq!(malformed_as(&st, &s, 2000).code(), 112);
        assert_eq!(summaries(&st), vec![(UID, 68, T0), (2000, 8, T0)]);
        st.verify_audit();
    }

    #[test]
    fn refusal_records_are_bounded_across_uids() {
        let (st, now) = timed(|_| {});
        let s = st.signer(release_policy(10));
        for uid in 3000..3010 {
            for _ in 0..30 {
                malformed_as(&st, &s, uid);
            }
        }
        assert_eq!(refusals(&st), 256);
        now.store(T0 + 61, Ordering::SeqCst);
        for uid in 3000..3010 {
            malformed_as(&st, &s, uid);
        }
        let counted: u64 = summaries(&st).iter().map(|s| s.1).sum();
        assert_eq!(counted, 300 - 256);
        st.verify_audit();
    }

    #[test]
    fn defeat_without_the_limit_the_journal_grows_with_each_refusal() {
        let (st, _) = timed(|cfg| cfg.defeat_no_refusal_limit = true);
        let s = st.signer(release_policy(10));
        for _ in 0..100 {
            malformed_as(&st, &s, UID);
        }
        assert_eq!(refusals(&st), 100);
    }

    #[test]
    fn an_accepted_signature_is_never_rate_limited() {
        let (st, _) = timed(|_| {});
        let s = st.signer(release_policy(10));
        for _ in 0..40 {
            malformed_as(&st, &s, UID);
        }
        assert_eq!(refusals(&st), 32);
        let sig = st.sign(&s, golden_version(), GOLDEN).unwrap();
        assert!(verifies(&st.public, GOLDEN, &sig));
        assert_eq!(
            st.releases().iter().filter(|r| r.0 == 0).count(),
            1,
            "the accepted record is written"
        );
    }

    #[test]
    fn a_clean_stop_writes_the_pending_summary() {
        let (st, _) = timed(|_| {});
        let s = st.signer(release_policy(10));
        for _ in 0..50 {
            malformed_as(&st, &s, UID);
        }
        assert!(summaries(&st).is_empty());
        let Store { dir, rt, .. } = st;
        let Ok(rt) = Arc::try_unwrap(rt) else {
            panic!("one handle")
        };
        rt.shutdown_clean().map_err(|e| e.why).unwrap();
        // After a reopen the summary is in the journal.
        let (rt, _) = Runtime::open(config(dir.path())).unwrap();
        let mut found = Vec::new();
        crate::journal::replay_readonly(&dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                if r.action == Action::ReleaseManifestSign as u8 && r.outcome == 227 {
                    found.push(u64::from_be_bytes(r.detail[..8].try_into().unwrap()));
                }
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(found, vec![18]);
        drop(rt);
        verify_audit_trail(&dir.path().join("journal.log")).unwrap();
    }

    #[test]
    fn every_114_and_115_record_names_its_key() {
        let (st, _) = timed(|_| {});
        let s = st.signer(release_policy(10));
        // A format refusal from a UID that owns no code-signing key: zeros.
        malformed_as(&st, &s, 2000);
        // A refusal after the key resolved, for the owner.
        malformed_as(&st, &s, UID);
        // An accepted signature.
        st.sign(&s, golden_version(), GOLDEN).unwrap();
        let rows114 = rows(&st, Action::ReleaseManifestSign);
        assert_eq!(rows114.len(), 3);
        assert_eq!(rows114[0].session_id, [0; 16]);
        assert_eq!(rows114[1].session_id, st.key);
        assert_eq!((rows114[2].outcome, rows114[2].session_id), (0, st.key));
        // Create (in `Store::new`), import and delete.
        let (imported, _) = st
            .rt
            .signing_key_import(ADMIN, UID, "second", 1, pkcs8().as_bytes(), &st.keys)
            .unwrap();
        st.rt.signing_key_delete(ADMIN, "second", &st.keys).unwrap();
        let ids: Vec<[u8; 16]> = rows(&st, Action::SigningKeyChange)
            .iter()
            .map(|r| r.session_id)
            .collect();
        assert_eq!(ids, vec![st.key, imported, imported]);
        st.verify_audit();
    }

    /// A runtime reopened over `st`'s store, as after a restart: no key store
    /// holds any key yet. Its one vault entry cannot be opened.
    fn reopened_with_an_unreadable_key(st: Store) -> Store {
        let Store { dir, rt, .. } = st;
        let Ok(rt) = Arc::try_unwrap(rt) else {
            panic!("one handle")
        };
        rt.shutdown_clean().map_err(|e| e.why).unwrap();
        let (rt, _) = Runtime::open(config(dir.path())).unwrap();
        rt.corrupt_first_vault_entry();
        let keys = KeyStore::default();
        let (key, public) = rt
            .signing_key_create(ADMIN, UID, "fresh", 1, &keys)
            .unwrap_or_else(|r| panic!("{r:?}"));
        Store {
            dir,
            rt: Arc::new(rt),
            keys,
            key,
            public,
        }
    }

    #[test]
    fn an_unreadable_key_is_skipped_named_and_blocks_nothing() {
        let st = reopened_with_an_unreadable_key(Store::new());
        let bad = Sha256::digest(b"/ccsd/signing-keys/web-dev");
        let named = |st: &Store| -> usize {
            rows(st, Action::SigningKeyChange)
                .iter()
                .filter(|r| r.outcome == 228 && r.detail.as_slice() == bad.as_slice())
                .count()
        };
        // The create in `reopened_with_an_unreadable_key` succeeded.
        assert_eq!(named(&st), 1);
        // An import of another key succeeds, and both sign.
        let (second, public) = st
            .rt
            .signing_key_import(ADMIN, UID, "second", 1, pkcs8().as_bytes(), &st.keys)
            .unwrap();
        // A second create writes no second 228 record.
        st.rt
            .signing_key_create(ADMIN, UID, "third", 1, &st.keys)
            .unwrap();
        assert_eq!(named(&st), 1);
        let s = st.signer(release_policy(10));
        let v = golden_version();
        let sig = st.sign(&s, v, GOLDEN).unwrap();
        assert!(verifies(&st.public, GOLDEN, &sig));
        let sig = st.request(
            &s,
            second,
            v + 1,
            &at_version(v + 1),
            digest(&at_version(v + 1)),
        );
        assert!(verifies(&public, &at_version(v + 1), &sig.unwrap()));
        st.verify_audit();
    }

    #[test]
    fn defeat_the_first_unreadable_entry_stops_the_create() {
        let (st, _) = timed(|cfg| cfg.defeat_first_unreadable_stops = true);
        let Store { dir, rt, .. } = st;
        let Ok(rt) = Arc::try_unwrap(rt) else {
            panic!("one handle")
        };
        rt.shutdown_clean().map_err(|e| e.why).unwrap();
        let mut cfg = config(dir.path());
        cfg.defeat_first_unreadable_stops = true;
        let (rt, _) = Runtime::open(cfg).unwrap();
        rt.corrupt_first_vault_entry();
        let got = rt.signing_key_create(ADMIN, UID, "fresh", 1, &KeyStore::default());
        assert!(matches!(got, Err(Refusal::Vault(_))), "{got:?}");
    }

    #[test]
    fn a_loaded_duplicate_is_refused_without_unsealing() {
        let st = Store::new();
        let der = pkcs8();
        st.rt
            .signing_key_import(ADMIN, UID, "first", 1, der.as_bytes(), &st.keys)
            .unwrap();
        let before = st.rt.unseal_count();
        assert_eq!(
            st.rt
                .signing_key_import(ADMIN, UID, "again", 1, der.as_bytes(), &st.keys),
            Err(already_held())
        );
        assert_eq!(st.rt.unseal_count(), before);
        assert_eq!(before, 0, "a loaded key is never unsealed");
    }
}
