//! Hyperliquid L1 action signing (the scheme used for orders and cancels).
//!
//! ```text
//! connectionId = keccak256( msgpack(action) || nonce_be8 || vault_flag[+addr20] || [0x00 || expiresAfter_be8] )
//! digest       = EIP-712( domain{name:"Exchange",version:"1",chainId:1337,verifyingContract:0x0},
//!                         Agent{ source: "a"(mainnet)|"b"(testnet), connectionId } )
//! signature    = secp256k1(digest) -> { r, s, v: 27|28 }
//! ```
//!
//! Everything constant (domain separator, type hash, source hash) is
//! precomputed once, so the hot path is one msgpack encode, two keccaks,
//! and one ECDSA sign: tens of microseconds.

use anyhow::{anyhow, bail, Context, Result};
use k256::ecdsa::SigningKey;
use serde::Serialize;
use sha3::{Digest, Keccak256};

pub fn keccak(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

pub struct Signer {
    key: SigningKey,
    address_hex: String,
    /// keccak(domain) precomputed.
    domain_separator: [u8; 32],
    /// keccak("Agent(string source,bytes32 connectionId)")
    agent_typehash: [u8; 32],
    /// keccak("a") on mainnet, keccak("b") on testnet.
    source_hash: [u8; 32],
}

impl Signer {
    /// `private_key`: 32-byte hex, with or without `0x`.
    pub fn from_hex(private_key: &str, mainnet: bool) -> Result<Self> {
        let raw = hex::decode(private_key.trim().trim_start_matches("0x")).context("private key is not valid hex")?;
        if raw.len() != 32 {
            bail!("private key must be 32 bytes, got {}", raw.len());
        }
        let key = SigningKey::from_slice(&raw).map_err(|e| anyhow!("invalid secp256k1 key: {e}"))?;

        let point = key.verifying_key().to_encoded_point(false);
        let hash = keccak(&point.as_bytes()[1..]);

        Ok(Self {
            key,
            address_hex: format!("0x{}", hex::encode(&hash[12..])),
            domain_separator: domain_separator(),
            agent_typehash: keccak(b"Agent(string source,bytes32 connectionId)"),
            source_hash: keccak(if mainnet { b"a" } else { b"b" }),
        })
    }

    /// Lower-case `0x` address of the signing key (the API/agent wallet if you use one).
    pub fn address(&self) -> &str {
        &self.address_hex
    }

    pub fn sign_l1_action<A: Serialize>(
        &self,
        action: &A,
        nonce: u64,
        vault: Option<&[u8; 20]>,
        expires_after: Option<u64>,
    ) -> Result<Signature> {
        let connection_id = action_hash(action, nonce, vault, expires_after)?;
        self.sign_connection_id(&connection_id)
    }

    fn sign_connection_id(&self, connection_id: &[u8; 32]) -> Result<Signature> {
        let mut struct_buf = [0u8; 96];
        struct_buf[..32].copy_from_slice(&self.agent_typehash);
        struct_buf[32..64].copy_from_slice(&self.source_hash);
        struct_buf[64..].copy_from_slice(connection_id);
        let struct_hash = keccak(&struct_buf);

        let mut digest_buf = [0u8; 66];
        digest_buf[0] = 0x19;
        digest_buf[1] = 0x01;
        digest_buf[2..34].copy_from_slice(&self.domain_separator);
        digest_buf[34..].copy_from_slice(&struct_hash);
        let digest = keccak(&digest_buf);

        let (sig, recid) = self.key.sign_prehash_recoverable(&digest).map_err(|e| anyhow!("ecdsa sign failed: {e}"))?;
        let bytes = sig.to_bytes();
        Ok(Signature {
            r: format!("0x{}", hex::encode(&bytes[..32])),
            s: format!("0x{}", hex::encode(&bytes[32..])),
            v: 27 + recid.to_byte(),
        })
    }
}

/// msgpack (named-field maps, smallest int widths, same as Python `msgpack.packb`) + suffixes, keccak'd.
pub fn action_hash<A: Serialize>(action: &A, nonce: u64, vault: Option<&[u8; 20]>, expires_after: Option<u64>) -> Result<[u8; 32]> {
    let mut data = rmp_serde::to_vec_named(action).context("msgpack encode")?;
    data.reserve(8 + 21 + 9);
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault {
        None => data.push(0),
        Some(addr) => {
            data.push(1);
            data.extend_from_slice(addr);
        }
    }
    if let Some(ts) = expires_after {
        data.push(0);
        data.extend_from_slice(&ts.to_be_bytes());
    }
    Ok(keccak(&data))
}

fn domain_separator() -> [u8; 32] {
    let typehash = keccak(b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    let mut buf = [0u8; 160];
    buf[..32].copy_from_slice(&typehash);
    buf[32..64].copy_from_slice(&keccak(b"Exchange"));
    buf[64..96].copy_from_slice(&keccak(b"1"));
    buf[96 + 30..128].copy_from_slice(&1337u16.to_be_bytes()); // uint256 chainId = 1337
    // verifyingContract = address(0): last 32 bytes stay zero.
    keccak(&buf)
}

/// Parse a `0x` 20-byte hex address.
pub fn parse_address(s: &str) -> Result<[u8; 20]> {
    let raw = hex::decode(s.trim().trim_start_matches("0x")).with_context(|| format!("invalid address hex '{s}'"))?;
    raw.try_into().map_err(|_| anyhow!("address '{s}' must be 20 bytes"))
}

#[cfg(test)]
mod tests {
    //! Vectors from hyperliquid-python-sdk `tests/signing_test.py`.
    use super::*;
    use crate::venue::wire::{LimitWire, OrderAction, OrderTypeWire, OrderWire};

    const KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

    /// eth_utils `to_hex(int)` strips leading zeros; normalise both sides.
    fn norm(h: &str) -> String {
        let t = h.trim_start_matches("0x").trim_start_matches('0');
        format!("0x{t}")
    }

    fn check(sig: &Signature, r: &str, s: &str, v: u8) {
        assert_eq!(norm(&sig.r), norm(r), "r mismatch");
        assert_eq!(norm(&sig.s), norm(s), "s mismatch");
        assert_eq!(sig.v, v, "v mismatch");
    }

    #[derive(Serialize)]
    struct Dummy {
        #[serde(rename = "type")]
        kind: &'static str,
        num: u64,
    }

    fn eth_order(cloid: Option<&str>) -> OrderAction {
        OrderAction::new(
            vec![OrderWire {
                a: 1,
                b: true,
                p: "100".into(),
                s: "100".into(),
                r: false,
                t: OrderTypeWire { limit: LimitWire { tif: "Gtc" } },
                c: cloid.map(str::to_string),
            }],
            None,
        )
    }

    #[test]
    fn dummy_action_mainnet_and_testnet() {
        let a = Dummy { kind: "dummy", num: 100_000_000_000 };
        let m = Signer::from_hex(KEY, true).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&m, "0x53749d5b30552aeb2fca34b530185976545bb22d0b3ce6f62e31be961a59298", "0x755c40ba9bf05223521753995abb2f73ab3229be8ec921f350cb447e384d8ed8", 27);
        let t = Signer::from_hex(KEY, false).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&t, "0x542af61ef1f429707e3c76c5293c80d01f74ef853e34b76efffcb57e574f9510", "0x17b8b32f086e8cdede991f1e2c529f5dd5297cbe8128500e00cbaf766204a613", 28);
    }

    #[test]
    fn dummy_action_with_vault() {
        let a = Dummy { kind: "dummy", num: 100_000_000_000 };
        let vault = parse_address("0x1719884eb866cb12b2287399b15f7db5e7d775ea").unwrap();
        let m = Signer::from_hex(KEY, true).unwrap().sign_l1_action(&a, 0, Some(&vault), None).unwrap();
        check(&m, "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239", "0x4d402be7396ce74fbba3795769cda45aec00dc3125a984f2a9f23177b190da2c", 28);
        let t = Signer::from_hex(KEY, false).unwrap().sign_l1_action(&a, 0, Some(&vault), None).unwrap();
        check(&t, "0xe281d2fb5c6e25ca01601f878e4d69c965bb598b88fac58e475dd1f5e56c362b", "0x7ddad27e9a238d045c035bc606349d075d5c5cd00a6cd1da23ab5c39d4ef0f60", 27);
    }

    #[test]
    fn order_action() {
        let a = eth_order(None);
        let m = Signer::from_hex(KEY, true).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&m, "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e", "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e", 28);
        let t = Signer::from_hex(KEY, false).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&t, "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54", "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5", 27);
    }

    #[test]
    fn order_action_with_cloid() {
        let a = eth_order(Some("0x00000000000000000000000000000001"));
        let m = Signer::from_hex(KEY, true).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&m, "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3", "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da", 27);
        let t = Signer::from_hex(KEY, false).unwrap().sign_l1_action(&a, 0, None, None).unwrap();
        check(&t, "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d", "0x7f3e74825c9114bc59086f1eebea2928c190fdfbfde144827cb02b85bbe90988", 28);
    }

    #[test]
    fn phantom_agent_connection_id() {
        let a = OrderAction::new(
            vec![OrderWire {
                a: 4,
                b: true,
                p: "1670.1".into(),
                s: "0.0147".into(),
                r: false,
                t: OrderTypeWire { limit: LimitWire { tif: "Ioc" } },
                c: None,
            }],
            None,
        );
        let h = action_hash(&a, 1_677_777_606_040, None, None).unwrap();
        assert_eq!(hex::encode(h), "0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908");
    }
}
