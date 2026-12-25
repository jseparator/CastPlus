use aes_gcm::Aes128Gcm;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind};
use zeroize::Zeroizing;

const REQUEST: &[u8] = b"hichain_exchange_request";
const RESPONSE: &[u8] = b"hichain_exchange_response";

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid HiChain key exchange")
}

fn digest(sender: &[u8], recipient: &[u8], identity: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(sender);
    hash.update(recipient);
    hash.update(identity);
    hash.finalize().into()
}

pub fn respond(
    request: &Value,
    key: &[u8; 16],
    phone_challenge: &[u8],
    local_challenge: &[u8],
    local_id: &[u8],
) -> io::Result<Value> {
    let mut seed = Zeroizing::new([0; 32]);
    getrandom::fill(seed.as_mut()).map_err(io::Error::other)?;
    let signing = SigningKey::from_bytes(&seed);
    respond_signed(request, key, phone_challenge, local_challenge, local_id, &signing)
        .map(|(reply, _)| reply)
}

pub(crate) struct VerifiedPeer {
    pub(crate) id: Vec<u8>,
    pub(crate) key: VerifyingKey,
}

pub(crate) fn respond_signed(
    request: &Value,
    key: &[u8; 16],
    phone_challenge: &[u8],
    local_challenge: &[u8],
    local_id: &[u8],
    signing: &SigningKey,
) -> io::Result<(Value, VerifiedPeer)> {
    if request["message"].as_u64() != Some(3) {
        return Err(invalid());
    }
    let ciphertext = request["payload"]["exAuthInfo"]
        .as_str()
        .ok_or_else(invalid)?;
    let mut data = hex::decode(ciphertext).map_err(|_| invalid())?;
    let (nonce, body) = data.split_first_chunk_mut::<12>().ok_or_else(invalid)?;
    let typ = Aes128Gcm::new(key.into());
    let signed_len = body.len().checked_sub(16 + 64).ok_or_else(invalid)?;
    let (signed, tag) = body.split_at_mut(body.len() - 16);
    let tag: &[u8; 16] = (&*tag).try_into().unwrap();
    typ.decrypt_in_place_detached((&*nonce).into(), REQUEST, signed, tag.into())
        .map_err(|_| invalid())?;

    let (identity, signature) = signed.split_at(signed_len);
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PeerIdentity<'a> {
        auth_id: &'a str,
        auth_pk: &'a str,
    }
    let peer: PeerIdentity<'_> = serde_json::from_slice(identity)?;
    if peer.auth_id.is_empty()
        || peer.auth_id.len() > 128
        || !peer.auth_id.len().is_multiple_of(2)
        || !peer.auth_id.as_bytes().iter().all(u8::is_ascii_hexdigit)
    {
        return Err(invalid());
    }
    let mut pubkey = [0; 32];
    hex::decode_to_slice(peer.auth_pk, &mut pubkey).map_err(|_| invalid())?;
    let signature = Signature::from_slice(signature).map_err(|_| invalid())?;
    let verifying = VerifyingKey::from_bytes(&pubkey).map_err(|_| invalid())?;
    verifying
        .verify_strict(&digest(phone_challenge, local_challenge, identity), &signature)
        .map_err(|_| invalid())?;
    let verified = VerifiedPeer {
        id: hex::decode(peer.auth_id).map_err(|_| invalid())?,
        key: verifying,
    };
    let identity = json!({
        "authId": hex::encode_upper(local_id),
        "authPk": hex::encode_upper(signing.verifying_key().as_bytes()),
    });
    let mut response = Vec::with_capacity(12 + 235 + 64 + 16);
    response.extend([0; 12]);
    serde_json::to_writer(&mut response, &identity)?;
    let signature = signing.sign(&digest(local_challenge, phone_challenge, &response[12..]));
    response.extend(signature.to_bytes());
    let (nonce, body) = response.split_first_chunk_mut::<12>().unwrap();
    getrandom::fill(nonce).map_err(io::Error::other)?;
    let tag = typ
        .encrypt_in_place_detached((&*nonce).into(), RESPONSE, body)
        .map_err(|_| io::Error::other("cannot encrypt HiChain key exchange"))?;
    response.extend_from_slice(&tag);
    let reply = json!({"message": 0x8003, "payload": {"exAuthInfo": hex::encode_upper(response)}});
    Ok((reply, verified))
}
