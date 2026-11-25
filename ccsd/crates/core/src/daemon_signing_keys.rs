//! The daemon's part of durable code-signing keys (ADR 0040): the dispatch of
//! wire types 214 to 217 and the refusal of a workload key's operation on a
//! code-signing key.

use super::*;

/// A code-signing key asked to do a workload key's operation is refused with
/// its own `RuntimeRefused` code (ADR 0040). Every other key error stays one.
pub(super) fn wrong_class(e: KeyError) -> Result<Message, DaemonOutcomeError> {
    match e {
        KeyError::WrongClass => {
            let fault = TypedSignFault::WrongClass;
            Ok(Message::RuntimeRefused {
                code: fault.code(),
                reason: format!("{fault:?}"),
            })
        }
        other => Err(DaemonOutcomeError::Key(other)),
    }
}

/// One code-signing key call, off the async workers: it waits for the
/// runtime's lock and for a vault commit.
pub(super) async fn signing_key_call(
    rt: &Arc<Runtime>,
    keys: &Arc<KeyStore>,
    uid: u32,
    message: Message,
) -> Result<Message, Refusal> {
    let keys = Arc::clone(keys);
    off_worker(rt, move |rt| {
        let info = |(key_id, public_key)| Message::KeyInfo { key_id, public_key };
        match message {
            Message::SigningKeyCreate {
                name,
                owner_uid,
                tier,
            } => rt
                .signing_key_create(uid, owner_uid, &name, tier, &keys)
                .map(info),
            Message::SigningKeyImport {
                name,
                owner_uid,
                tier,
                key,
            } => rt
                .signing_key_import(uid, owner_uid, &name, tier, key.expose(), &keys)
                .map(info),
            Message::SigningKeyPublic { name } => {
                rt.signing_key_public(uid, &name, &keys).map(info)
            }
            Message::SigningKeyDelete { name } => rt
                .signing_key_delete(uid, &name, &keys)
                .map(|()| Message::ControlOk),
            // The caller passes the four signing key messages only.
            _ => Err(Refusal::Unavailable),
        }
    })
    .await
}
