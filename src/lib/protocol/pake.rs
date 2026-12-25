//! HiChain v1 DL-SPEKE, as used by the legacy Cast+ PIN flow.
//! Protocol reference: OpenHarmony `security_deviceauth` / `deviceauth_lite`.

use crypto_bigint::modular::{MontyForm, MontyParams};
use crypto_bigint::{Odd, U256, U2048, U3072, Uint};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::io::{self, ErrorKind};
use std::sync::LazyLock;
use zeroize::Zeroizing;

const P2048: U2048 = U2048::from_be_hex(concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AACAA68FFFFFFFFFFFFFFFF",
));
const P3072: U3072 = U3072::from_be_hex(concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33",
    "A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7",
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864",
    "D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2",
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
));

static MOD_2048: LazyLock<MontyParams<{ U2048::LIMBS }>> =
    LazyLock::new(|| MontyParams::new(Odd::new(P2048).unwrap()));
static MOD_3072: LazyLock<MontyParams<{ U3072::LIMBS }>> =
    LazyLock::new(|| MontyParams::new(Odd::new(P3072).unwrap()));

#[derive(Clone, Copy)]
enum Group {
    G2048,
    G3072,
}

impl Group {
    fn len(self) -> usize {
        match self {
            Self::G2048 => 256,
            Self::G3072 => 384,
        }
    }

    fn exponent_len(self) -> usize {
        match self {
            Self::G2048 => 28,
            Self::G3072 => 32,
        }
    }
}

pub struct Pake {
    group: Group,
    exponent: Zeroizing<U256>,
    salt: [u8; 16],
    challenge: [u8; 16],
}

pub struct Keys {
    pub session_key: Zeroizing<[u8; 16]>,
    pub service_key: Zeroizing<[u8; 16]>,
    pub phone_challenge: [u8; 16],
    pub local_challenge: [u8; 16],
}

fn malformed() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid HiChain PAKE message")
}

fn version(version: &Value) -> Option<[u32; 3]> {
    let mut fields = version.as_str()?.split('.');
    let value = [
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    fields.next().is_none().then_some(value)
}

pub(super) fn supports_v1(versions: &Value) -> bool {
    version(&versions["minVersion"]).is_some_and(|v| v <= [1, 0, 0])
        && version(&versions["currentVersion"]).is_some_and(|v| v >= [1, 0, 0])
}

fn field(value: &Value, destination: &mut [u8]) -> io::Result<()> {
    hex::decode_to_slice(value.as_str().ok_or_else(malformed)?, destination)
        .map_err(|_| malformed())
}

impl Pake {
    pub fn start(request: &Value, pin: &[u8; 6]) -> io::Result<(Self, Value)> {
        let payload = &request["payload"];
        let versions = &payload["version"];
        let compatible = supports_v1(versions);
        if request["message"].as_u64() != Some(1)
            || payload["operationCode"].as_u64() != Some(1)
            || !compatible
        {
            return Err(malformed());
        }
        let group = if payload["support256mod"].as_bool() == Some(true) {
            Group::G2048
        } else {
            Group::G3072
        };
        let mut bytes = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut bytes[32 - group.exponent_len()..]).map_err(io::Error::other)?;
        let mut state = Self {
            group,
            exponent: Zeroizing::new(U256::from_be_slice(bytes.as_ref())),
            salt: [0; 16],
            challenge: [0; 16],
        };
        getrandom::fill(&mut state.salt).map_err(io::Error::other)?;
        getrandom::fill(&mut state.challenge).map_err(io::Error::other)?;
        let response = state.start_response(pin)?;
        Ok((state, response))
    }

    fn start_response(&self, pin: &[u8; 6]) -> io::Result<Value> {
        let mut secret = Zeroizing::new([0u8; 32]);
        derive(pin, &self.salt, b"hichain_speke_base_info", secret.as_mut());
        let mut public = [0; 384];
        let public = &mut public[..self.group.len()];
        self.calculate(secret.as_ref(), true, public)?;
        Ok(json!({
            "message": 0x8001,
            "payload": {
                "version": {"currentVersion": "1.0.0", "minVersion": "1.0.0"},
                "challenge": hex::encode_upper(self.challenge),
                "salt": hex::encode_upper(self.salt),
                "epk": hex::encode_upper(public),
            }
        }))
    }

    pub fn finish(self, request: &Value) -> io::Result<(Value, Keys)> {
        if request["message"].as_u64() != Some(2) {
            return Err(malformed());
        }
        let mut public = [0u8; 384];
        let mut shared = Zeroizing::new([0u8; 384]);
        let public = &mut public[..self.group.len()];
        let shared = &mut shared[..self.group.len()];
        let mut phone_challenge = [0u8; 16];
        let mut proof = [0u8; 32];
        let payload = &request["payload"];
        field(&payload["epk"], public)?;
        field(&payload["challenge"], &mut phone_challenge)?;
        field(&payload["kcfData"], &mut proof)?;
        self.calculate(public, false, shared)?;
        let mut derived = Zeroizing::new([0u8; 32]);
        derive(
            shared,
            &self.salt,
            b"hichain_speke_sessionkey_info",
            derived.as_mut(),
        );
        let (session, mac) = derived.split_at(16);
        confirmation(mac, &phone_challenge, &self.challenge)
            .verify_slice(&proof)
            .map_err(|_| {
                io::Error::new(ErrorKind::PermissionDenied, "Cast+ PIN proof did not match")
            })?;
        let proof = confirmation(mac, &self.challenge, &phone_challenge)
            .finalize()
            .into_bytes();
        let mut service_key = Zeroizing::new([0; 16]);
        derive(
            session,
            &self.salt,
            b"hichain_return_key",
            service_key.as_mut(),
        );
        Ok((
            json!({"message": 0x8002, "payload": {"kcfData": hex::encode_upper(proof)}}),
            Keys {
                session_key: Zeroizing::new(session.try_into().unwrap()),
                service_key,
                phone_challenge,
                local_challenge: self.challenge,
            },
        ))
    }

    fn calculate(&self, value: &[u8], square: bool, out: &mut [u8]) -> io::Result<()> {
        let bits = (self.group.exponent_len() * 8) as u32;
        match self.group {
            Group::G2048 => calculate(P2048, *MOD_2048, value, square, &self.exponent, bits, out),
            Group::G3072 => calculate(P3072, *MOD_3072, value, square, &self.exponent, bits, out),
        }
    }
}

fn calculate<const L: usize>(
    prime: Uint<L>,
    modulus: MontyParams<L>,
    value: &[u8],
    square: bool,
    exponent: &U256,
    bits: u32,
    out: &mut [u8],
) -> io::Result<()> {
    let value = if square {
        Zeroizing::new(U256::from_be_slice(value).resize::<L>())
    } else {
        let public = Uint::<L>::from_be_slice(value);
        if public <= Uint::<L>::ONE || public >= prime.wrapping_sub(&Uint::<L>::ONE) {
            return Err(malformed());
        }
        Zeroizing::new(public)
    };
    let mut base = Zeroizing::new(MontyForm::new(&value, modulus));
    if square {
        *base = base.square();
    }
    let powered = Zeroizing::new(base.pow_bounded_exp(exponent, bits));
    let number = Zeroizing::new(powered.retrieve());
    for (chunk, word) in out
        .chunks_exact_mut(std::mem::size_of::<crypto_bigint::Word>())
        .zip(number.as_words().iter().rev())
    {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    Ok(())
}

pub(super) fn derive(ikm: &[u8], salt: &[u8; 16], info: &[u8], output: &mut [u8]) {
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, output)
        .expect("fixed valid HKDF output length");
}

fn confirmation(key: &[u8], first: &[u8; 16], second: &[u8; 16]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("valid HMAC key");
    mac.update(first);
    mac.update(second);
    mac
}
