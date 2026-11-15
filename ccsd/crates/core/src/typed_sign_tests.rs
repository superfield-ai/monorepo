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
    assert!(*codes.first().unwrap() > code_map::WATCHER_BASE + 7);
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
