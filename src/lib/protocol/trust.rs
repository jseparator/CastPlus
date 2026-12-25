use super::exchange::VerifiedPeer;
use super::pake::{derive, supports_v1};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use x25519_dalek::{EphemeralSecret, PublicKey};
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
const SERVICE: &str = "local.wuwei.MatePadCast.HiChain.v1";

static RETRY: Mutex<VecDeque<(String, Instant)>> = Mutex::new(VecDeque::new());

pub(crate) struct Binding {
    pub signing: SigningKey,
    pub peer: VerifiedPeer,
}

pub(crate) struct Slot(String);

impl Slot {
    pub(crate) fn for_device(local_id: &[u8], name: &str, kind: &Value) -> Option<Self> {
        if !cfg!(target_os = "macos")
            || std::env::var("CASTPLUS_TRUST").as_deref() != Ok("1")
            || name.trim().is_empty()
            || name.len() > 512
        {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(local_id);
        hash.update(kind.as_u64().unwrap_or_default().to_be_bytes());
        hash.update(name.trim().as_bytes());
        Some(Self(hex::encode(hash.finalize())))
    }

    pub(crate) fn require_pin(&self) {
        let mut entries = RETRY.lock().unwrap();
        entries.retain(|(account, _)| account != &self.0);
        if entries.len() >= 32 {
            entries.pop_front();
        }
        entries.push_back((self.0.clone(), Instant::now()));
    }

    pub(crate) fn pin_required(&self) -> bool {
        let mut entries = RETRY.lock().unwrap();
        entries.retain(|(_, at)| at.elapsed() < Duration::from_secs(300));
        entries.iter().any(|(account, _)| account == &self.0)
    }

    pub(crate) fn saved(&self) {
        RETRY.lock().unwrap().retain(|(account, _)| account != &self.0);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn load(&self) -> io::Result<Option<Binding>> {
        use security_framework::passwords::get_generic_password;
        let raw = match get_generic_password(SERVICE, &self.0) {
            Ok(data) => Zeroizing::new(data),
            Err(e) if e.code() == -25300 => return Ok(None),
            Err(_) => return Err(io::Error::other("keychain unavailable")),
        };
        if !(65..=128).contains(&raw.len()) {
            return Err(invalid());
        }
        let signing = SigningKey::from_bytes(raw[..32].try_into().unwrap());
        let key = VerifyingKey::from_bytes(raw[32..64].try_into().unwrap()).map_err(|_| invalid())?;
        if key.is_weak() || key == signing.verifying_key() {
            return Err(invalid());
        }
        let peer = VerifiedPeer { id: raw[64..].to_vec(), key };
        Ok(Some(Binding { signing, peer }))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn save(&self, binding: &Binding) -> io::Result<()> {
        use security_framework::passwords::set_generic_password;
        let mut raw = Zeroizing::new(Vec::with_capacity(128));
        raw.extend_from_slice(binding.signing.as_bytes());
        raw.extend_from_slice(binding.peer.key.as_bytes());
        raw.extend_from_slice(&binding.peer.id);
        set_generic_password(SERVICE, &self.0, &raw)
            .map_err(|_| io::Error::other("keychain write failed"))?;
        self.saved();
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn load(&self) -> io::Result<Option<Binding>> {
        Ok(None)
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn save(&self, _: &Binding) -> io::Result<()> {
        Err(io::Error::from(ErrorKind::Unsupported))
    }
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "unsupported HiChain authentication")
}

fn denied() -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, "device proof rejected")
}

pub(crate) fn new_signing_key() -> io::Result<SigningKey> {
    let mut bytes = Zeroizing::new([0; 32]);
    getrandom::fill(bytes.as_mut()).map_err(io::Error::other)?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn field<const N: usize>(value: &Value) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    hex::decode_to_slice(value.as_str().ok_or_else(invalid)?, &mut bytes)
        .map_err(|_| invalid())?;
    Ok(bytes)
}

fn transcript(first: &PublicKey, first_id: &[u8], second: &PublicKey, second_id: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(first.as_bytes())
        .chain_update(first_id)
        .chain_update(second.as_bytes())
        .chain_update(second_id)
        .finalize()
        .into()
}

fn seal(key: &[u8; 16], aad: &[u8], msg: &[u8]) -> io::Result<String> {
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let encrypted = Aes128Gcm::new(key.into())
        .encrypt(Nonce::from_slice(&nonce), Payload { aad, msg })
        .map_err(|_| denied())?;
    Ok(hex::encode_upper([nonce.as_slice(), &encrypted].concat()))
}

pub(crate) struct Authentication {
    key: Zeroizing<[u8; 16]>,
    salt: [u8; 16],
    challenge: [u8; 16],
    peer_challenge: [u8; 16],
    expected: [u8; 32],
    peer_key: VerifyingKey,
}

impl Authentication {
    pub(crate) fn start(
        request: &Value,
        local_id: &[u8],
        binding: &Binding,
    ) -> io::Result<(Self, Value)> {
        let payload = &request["payload"];
        if request["message"].as_u64() != Some(0x11)
            || !matches!(payload["operationCode"].as_u64(), Some(2 | 6))
            || !supports_v1(&payload["version"])
        {
            return Err(invalid());
        }
        if let Some(length) = payload.get("keyLength")
            && length.as_u64() != Some(16)
            && length.as_str() != Some("16")
        {
            return Err(invalid());
        }
        if let Some(id) = payload.get("peerAuthId") {
            let id = id.as_str().ok_or_else(invalid)?;
            if !id.is_empty() && !id.eq_ignore_ascii_case(&hex::encode(&binding.peer.id)) {
                return Err(denied());
            }
        }
        if binding.peer.id == local_id {
            return Err(denied());
        }
        let peer_challenge = field::<16>(&payload["challenge"])?;
        let remote = PublicKey::from(field::<32>(&payload["epk"])?);
        let secret = EphemeralSecret::random();
        let local = PublicKey::from(&secret);
        let shared = secret.diffie_hellman(&remote);
        if !shared.was_contributory() {
            return Err(denied());
        }
        let mut salt = [0; 16];
        let mut challenge = [0; 16];
        getrandom::fill(&mut salt).map_err(io::Error::other)?;
        getrandom::fill(&mut challenge).map_err(io::Error::other)?;
        let mut key = Zeroizing::new([0; 16]);
        derive(shared.as_bytes(), &salt, b"hichain_auth_info", key.as_mut());
        let signature = binding.signing.sign(&transcript(&local, local_id, &remote, &binding.peer.id));
        let auth_data = seal(&key, &peer_challenge, &signature.to_bytes())?;
        let response = json!({
            "authForm": 0,
            "message": 0x8011,
            "payload": {
                "authData": auth_data,
                "challenge": hex::encode_upper(challenge),
                "epk": hex::encode_upper(local.as_bytes()),
                "salt": hex::encode_upper(salt),
                "version": {"currentVersion": "1.0.0", "minVersion": "1.0.0"},
                "peerAuthId": hex::encode_upper(local_id),
                "peerUserType": "0",
            }
        });
        Ok((Self {
            key,
            salt,
            challenge,
            peer_challenge,
            expected: transcript(&remote, &binding.peer.id, &local, local_id),
            peer_key: binding.peer.key,
        }, response))
    }

    pub(crate) fn finish(self, request: &Value) -> io::Result<(Value, Zeroizing<[u8; 16]>)> {
        if request["message"].as_u64() != Some(0x12) {
            return Err(invalid());
        }
        let data = field::<92>(&request["payload"]["authData"])?;
        let (nonce, msg) = data.split_at(12);
        let signature = Aes128Gcm::new((&*self.key).into())
            .decrypt(Nonce::from_slice(nonce), Payload { msg, aad: &self.challenge })
            .map_err(|_| denied())?;
        let signature = Signature::from_slice(&signature).map_err(|_| denied())?;
        self.peer_key.verify_strict(&self.expected, &signature).map_err(|_| denied())?;
        let ack = seal(&self.key, &self.peer_challenge, &[0])?;
        let mut service = Zeroizing::new([0; 16]);
        derive(self.key.as_ref(), &self.salt, b"hichain_return_key", service.as_mut());
        Ok((json!({"authForm": 0, "message": 0x8012, "payload": {"authReturn": ack}}), service))
    }
}
