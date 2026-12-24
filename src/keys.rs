//! Watch-only key handling: account extended public key -> receive addresses.
//! Nothing in this program can hold or use a private key.

use anyhow::{Result, anyhow, bail, ensure};
use hmac::{Hmac, KeyInit, Mac};
use k256::elliptic_curve::PrimeField;
use k256::{ProjectivePoint, PublicKey, Scalar};
use ripemd::Ripemd160;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Mainnet,
    Testnet,
    Signet,
    Regtest,
}

impl Network {
    pub fn name(self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
            Network::Signet => "signet",
            Network::Regtest => "regtest",
        }
    }

    fn hrp(self) -> &'static str {
        match self {
            Network::Mainnet => "bc",
            Network::Testnet | Network::Signet => "tb",
            Network::Regtest => "bcrt",
        }
    }

    /// Hash of block 0, or None where every chain is private (regtest).
    pub fn genesis(self) -> Option<&'static str> {
        match self {
            Network::Mainnet => {
                Some("000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f")
            }
            Network::Testnet => {
                Some("000000000933ea01ad0ee984209779baaec3ced90fa3f408719526f8d77f4943")
            }
            Network::Signet => {
                Some("00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6")
            }
            Network::Regtest => None,
        }
    }
}

const PRIVATE_KEY: &str = "this is an extended PRIVATE key (it can spend your coins). satstall never \
     needs one, and it was not stored or printed. Remove it from the config, treat that wallet as \
     exposed if the file was shared, and use the account's extended PUBLIC key instead";

fn is_base58(c: char) -> bool {
    c.is_ascii_alphanumeric() && !matches!(c, '0' | 'O' | 'I' | 'l')
}

/// True if any word in `text` looks like xprv/zprv/tprv/... followed by key material.
/// Used on the raw config file, before a parser gets a chance to quote it in an error.
pub fn contains_private_key(text: &str) -> bool {
    text.split(|c: char| !is_base58(c)).any(|w| {
        w.match_indices("prv")
            .any(|(i, _)| i > 0 && b"xyztuvYZUV".contains(&w.as_bytes()[i - 1]) && w.len() - i > 20)
    })
}

#[derive(Clone)]
struct Node {
    key: PublicKey,
    chain: [u8; 32],
}

impl Node {
    fn compressed(&self) -> [u8; 33] {
        let bytes = self.key.to_sec1_bytes();
        bytes.as_ref().try_into().expect("k256 keys compress to 33 bytes")
    }

    /// BIP32 CKDpub for a non-hardened index.
    fn child(&self, index: u32) -> Result<Node> {
        ensure!(index < 0x8000_0000, "public derivation cannot use hardened indexes");
        let mut mac = Hmac::<Sha512>::new_from_slice(&self.chain).expect("any key length works");
        mac.update(&self.compressed());
        mac.update(&index.to_be_bytes());
        let out = mac.finalize().into_bytes();
        let mut left = [0u8; 32];
        left.copy_from_slice(&out[..32]);
        let tweak = Option::<Scalar>::from(Scalar::from_repr(left.into()))
            .ok_or_else(|| anyhow!("index {index} has no valid key"))?;
        let point = ProjectivePoint::GENERATOR * tweak + self.key.to_projective();
        let key = PublicKey::from_affine(point.to_affine())
            .map_err(|_| anyhow!("index {index} has no valid key"))?;
        let mut chain = [0u8; 32];
        chain.copy_from_slice(&out[32..]);
        Ok(Node { key, chain })
    }
}

/// Decodes base58check into the 78-byte BIP32 payload.
fn decode(text: &str) -> Result<[u8; 78]> {
    let raw = bs58::decode(text)
        .into_vec()
        .map_err(|_| anyhow!("xpub is not valid base58; copy it from your wallet again"))?;
    ensure!(raw.len() == 82, "xpub has the wrong length; copy it from your wallet again");
    let (payload, checksum) = raw.split_at(78);
    let hash = Sha256::digest(Sha256::digest(payload));
    ensure!(hash[..4] == *checksum, "xpub checksum does not match; it was mistyped or cut off");
    Ok(payload.try_into().expect("length checked"))
}

fn node(payload: &[u8; 78]) -> Result<Node> {
    Ok(Node {
        key: PublicKey::from_sec1_bytes(&payload[45..])
            .map_err(|_| anyhow!("xpub does not contain a valid public key"))?,
        chain: payload[13..45].try_into().expect("32 bytes"),
    })
}

/// The external (receive) chain of one BIP84 account.
#[derive(Clone)]
pub struct Account {
    receive: Node,
    network: Network,
    id: String,
}

impl Account {
    pub fn parse(text: &str, network: Network) -> Result<Account> {
        let text = text.trim();
        if contains_private_key(text) || text.get(1..4) == Some("prv") {
            bail!(PRIVATE_KEY);
        }
        ensure!(
            !text.contains(char::is_whitespace),
            "xpub must be a single extended public key; never put a seed phrase in this file"
        );
        ensure!(
            !text.is_empty() && !text.contains("REPLACE"),
            "xpub is still the placeholder; paste your wallet's account public key"
        );
        let payload = decode(text)?;
        let version = u32::from_be_bytes(payload[..4].try_into().expect("4 bytes"));
        let main = match version {
            0x0488_B21E | 0x04B2_4746 => true,  // xpub, zpub
            0x0435_87CF | 0x045F_1CF6 => false, // tpub, vpub
            0x0488_ADE4 | 0x049D_7878 | 0x04B2_430C | 0x0295_B005 | 0x02AA_7A99 | 0x0435_8394
            | 0x044A_4E28 | 0x045F_18BC | 0x0242_85B5 | 0x0257_5048 => bail!(PRIVATE_KEY),
            0x049D_7CB2 | 0x044A_5262 => bail!(
                "ypub/upub keys are for nested SegWit (BIP49). satstall only makes native SegWit \
                 addresses; export the account key of a native SegWit (BIP84) wallet"
            ),
            0x0295_B43F | 0x02AA_7ED3 | 0x0242_89EF | 0x0257_5483 => {
                bail!("multisig extended keys are not supported; use a single-key BIP84 account")
            }
            _ => bail!("unknown extended key type; expected xpub, zpub, tpub or vpub"),
        };
        ensure!(
            main == (network == Network::Mainnet),
            "the extended key is for {} but network is {}",
            if main { "mainnet" } else { "a test network" },
            network.name()
        );
        ensure!(
            payload[4] == 3 && payload[9] >= 0x80,
            "expected an account-level key (depth 3, like m/84'/0'/0'), got depth {}",
            payload[4]
        );
        let account = node(&payload)?;
        // Identifies the account in the state file without revealing the key.
        let id = hex::encode(&Sha256::digest(&payload[13..])[..8]);
        Ok(Account { receive: account.child(0)?, network, id })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// P2WPKH address at .../0/index.
    pub fn address(&self, index: u32) -> Result<String> {
        let key = self.receive.child(index)?.compressed();
        let hash = Ripemd160::digest(Sha256::digest(key));
        let hrp = bech32::Hrp::parse(self.network.hrp()).expect("constant prefix");
        Ok(bech32::segwit::encode_v0(hrp, &hash)?)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // Published BIP84 test vector.
    pub const ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";

    /// Same key, different version bytes (SLIP-132).
    pub fn with_version(key: &str, version: u32) -> String {
        let mut p = decode(key).unwrap().to_vec();
        p[..4].copy_from_slice(&version.to_be_bytes());
        let sum = Sha256::digest(Sha256::digest(&p));
        p.extend_from_slice(&sum[..4]);
        bs58::encode(p).into_string()
    }

    fn error(key: &str, network: Network) -> String {
        Account::parse(key, network).err().expect("must be rejected").to_string()
    }

    #[test]
    fn bip84_vector() {
        let a = Account::parse(ZPUB, Network::Mainnet).unwrap();
        assert_eq!(a.address(0).unwrap(), "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu");
        assert_eq!(a.address(1).unwrap(), "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g");
        let x = Account::parse(&with_version(ZPUB, 0x0488_B21E), Network::Mainnet).unwrap();
        assert_eq!(x.address(1).unwrap(), a.address(1).unwrap());
        assert_eq!(x.id(), a.id());
    }

    #[test]
    fn bip32_vector_2_public_derivation() {
        let master = node(&decode("xpub661MyMwAqRbcFW31YEwpkMuc5THy2PSt5bDMsktWQcFF8syAmRUapSCGu8ED9W6oDMSgv6Zz8idoc4a6mr8BDzTJY47LJhkJ8UB7WEGuduB").unwrap()).unwrap();
        let want = node(&decode("xpub69H7F5d8KSRgmmdJg2KhpAK8SR3DjMwAdkxj3ZuxV27CprR9LgpeyGmXUbC6wb7ERfvrnKZjXoUmmDznezpbZb7ap6r1D3tgFxHmwMkQTPH").unwrap()).unwrap();
        let got = master.child(0).unwrap();
        assert_eq!(got.compressed(), want.compressed());
        assert_eq!(got.chain, want.chain);
        assert!(master.child(0x8000_0000).is_err());
    }

    #[test]
    fn test_network_prefixes() {
        for (version, network, prefix) in [
            (0x0435_87CF, Network::Regtest, "bcrt1q"),
            (0x045F_1CF6, Network::Testnet, "tb1q"),
            (0x0435_87CF, Network::Signet, "tb1q"),
        ] {
            let a = Account::parse(&with_version(ZPUB, version), network).unwrap();
            assert!(a.address(0).unwrap().starts_with(prefix));
        }
    }

    #[test]
    fn rejects_private_keys_without_printing_them() {
        for version in [0x0488_ADE4, 0x04B2_430C, 0x0435_8394, 0x045F_18BC] {
            let key = with_version(ZPUB, version);
            assert_eq!(key.get(1..4), Some("prv"));
            assert!(contains_private_key(&format!("xpub = \"{key}\"")));
            // Also with a broken checksum.
            for k in [key.clone(), key[..100].to_string()] {
                let e = error(&k, Network::Mainnet);
                assert!(e.contains("PRIVATE"), "{e}");
                assert!(!e.contains(&k[..12]));
            }
        }
        assert!(!contains_private_key(ZPUB));
    }

    #[test]
    fn rejects_wrong_keys() {
        assert!(error(&with_version(ZPUB, 0x049D_7CB2), Network::Mainnet).contains("ypub"));
        assert!(error(&with_version(ZPUB, 0x044A_5262), Network::Testnet).contains("upub"));
        assert!(error(ZPUB, Network::Testnet).contains("network is testnet"));
        let tpub = with_version(ZPUB, 0x0435_87CF);
        assert!(error(&tpub, Network::Mainnet).contains("network is mainnet"));
        let typo = ZPUB.replace("Zys", "Zyt").replace("ZYs", "ZYt");
        assert!(error(&typo, Network::Mainnet).contains("checksum"));
        assert!(error("abandon abandon about", Network::Mainnet).contains("seed phrase"));
        let master = "xpub661MyMwAqRbcFW31YEwpkMuc5THy2PSt5bDMsktWQcFF8syAmRUapSCGu8ED9W6oDMSgv6Zz8idoc4a6mr8BDzTJY47LJhkJ8UB7WEGuduB";
        assert!(error(master, Network::Mainnet).contains("depth 0"));
    }
}
