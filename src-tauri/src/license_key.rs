//! Murmela's own license keys, checked offline. They're signed on murmela.com when someone
//! buys, claims a trial or earns a referral reward (website/site/netlify/lib/license-keys.mjs,
//! same format); this build carries only the public key, so it can check a key but never
//! make one.
//!
//! A key is "MURMELA-" + Crockford base32 of a payload and its Ed25519 signature (64 bytes)
//! over "murmela-license-v1" + payload. Payload, version 1: version, kind (1 Pro,
//! 2 Lifetime, 3 Trial, 4 Reward), issue day (u16 big-endian, days since 2020-01-01),
//! months (trial length or reward), seats (Macs the licence covers), 8-byte key id, then a
//! length byte and up to 40 bytes of UTF-8: the practice's name, empty for single users.
//! Seats and the name are licence terms shown in Settings, not a lock (plan section 3).

use chrono::{Days, NaiveDate};
use ed25519_dalek::{Signature, VerifyingKey};

/// Public half of murmela.com's signing key (`node scripts/license-key.mjs generate`).
#[cfg(not(test))]
const PUBLIC_KEY: [u8; 32] = hex32("e6c4dde72c23a3f4e9724b382ebe2df057f04cc6628abf54bc58d797535ec8e8");
/// Public key of the test seed (bytes 1..=32) in license-keys.test.mjs.
#[cfg(test)]
const PUBLIC_KEY: [u8; 32] = hex32("79b5562e8fe654f94078b112e8a98ba7901f853ae695bed7e0e3910bad049664");

/// Key ids (hex) that no longer unlock anything, e.g. after a refund or a key posted online.
/// Keys already on a Mac stay; this only stops new activations in builds that carry the id.
const REVOKED_KEY_IDS: &[&str] = &[];

const CONTEXT: &[u8] = b"murmela-license-v1";
const PREFIX: &str = "MURMELA";
const FIXED_BYTES: usize = 15;
const SIGNATURE_BYTES: usize = 64;
const ORG_MAX_BYTES: usize = 40;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedKind {
    Pro,
    Lifetime,
    Trial,
    Reward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedKey {
    pub kind: SignedKind,
    /// Purchase or claim day. A Pro key's update year counts from here.
    pub issued: NaiveDate,
    /// A trial's length, or what a reward adds. 0 for Pro and Lifetime.
    pub months: u32,
    /// Macs the licence covers: 1, or a practice pack's size.
    pub seats: u32,
    /// The practice the key was sold to; None for single users.
    pub org: Option<String>,
    pub id: String,
}

/// The key in one spelling: upper case, without spaces or dashes after the prefix. Used to
/// store it and to recognise it again however it was pasted.
pub fn canonical(text: &str) -> Option<String> {
    let squashed: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    let body = squashed.strip_prefix(PREFIX)?;
    Some(format!("{PREFIX}-{body}"))
}

/// True when the text is meant as one of our keys (and not a Lemon Squeezy key).
pub fn looks_signed(text: &str) -> bool {
    canonical(text).is_some()
}

/// Why a key that looks like ours was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// Not decodable, or the signature doesn't match: a typo or a made-up key.
    Invalid,
    /// A newer key format than this build knows.
    TooNew,
    Revoked,
}

pub fn read(text: &str) -> Result<SignedKey, KeyError> {
    read_with(text, &PUBLIC_KEY)
}

fn read_with(text: &str, public_key: &[u8; 32]) -> Result<SignedKey, KeyError> {
    let canonical = canonical(text).ok_or(KeyError::Invalid)?;
    let bytes = base32_decode(&canonical[PREFIX.len() + 1..]).ok_or(KeyError::Invalid)?;
    if bytes.len() < FIXED_BYTES + SIGNATURE_BYTES {
        return Err(KeyError::Invalid);
    }
    let (payload, signature) = bytes.split_at(bytes.len() - SIGNATURE_BYTES);
    let verifying = VerifyingKey::from_bytes(public_key).map_err(|_| KeyError::Invalid)?;
    let signature = Signature::from_slice(signature).map_err(|_| KeyError::Invalid)?;
    let mut message = CONTEXT.to_vec();
    message.extend_from_slice(payload);
    verifying
        .verify_strict(&message, &signature)
        .map_err(|_| KeyError::Invalid)?;

    // Signed by us from here on: anything odd is a format this build doesn't know.
    if payload[0] != 1 {
        return Err(KeyError::TooNew);
    }
    let kind = match payload[1] {
        1 => SignedKind::Pro,
        2 => SignedKind::Lifetime,
        3 => SignedKind::Trial,
        4 => SignedKind::Reward,
        _ => return Err(KeyError::TooNew),
    };
    let day = u16::from_be_bytes([payload[2], payload[3]]);
    let issued = NaiveDate::from_ymd_opt(2020, 1, 1)
        .and_then(|epoch| epoch.checked_add_days(Days::new(u64::from(day))))
        .ok_or(KeyError::Invalid)?;
    let months = u32::from(payload[4]);
    let seats = u32::from(payload[5]);
    let id: String = payload[6..14].iter().map(|byte| format!("{byte:02x}")).collect();
    let org_len = usize::from(payload[14]);
    if org_len != payload.len() - FIXED_BYTES || org_len > ORG_MAX_BYTES || seats == 0 {
        return Err(KeyError::Invalid);
    }
    let org = std::str::from_utf8(&payload[FIXED_BYTES..])
        .map_err(|_| KeyError::Invalid)?
        .trim()
        .to_string();
    if REVOKED_KEY_IDS.contains(&id.as_str()) {
        return Err(KeyError::Revoked);
    }
    let months_fit = match kind {
        SignedKind::Trial | SignedKind::Reward => months > 0,
        SignedKind::Pro | SignedKind::Lifetime => months == 0,
    };
    if !months_fit {
        return Err(KeyError::Invalid);
    }
    Ok(SignedKey { kind, issued, months, seats, org: (!org.is_empty()).then_some(org), id })
}

/// Crockford base32, forgiving O for 0 and I/L for 1. None on other characters or stray
/// bits (a canonical encoding leaves fewer than 5, all zero).
fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() * 5 / 8);
    let mut value: u32 = 0;
    let mut bits = 0;
    for c in text.bytes() {
        let c = match c.to_ascii_uppercase() {
            b'O' => b'0',
            b'I' | b'L' => b'1',
            other => other,
        };
        let digit = ALPHABET.iter().position(|&a| a == c)? as u32;
        value = (value << 5) | digit;
        bits += 5;
        if bits >= 8 {
            bytes.push((value >> (bits - 8)) as u8);
            bits -= 8;
        }
        value &= (1 << bits) - 1;
    }
    (value == 0 && bits < 5).then_some(bytes)
}

const fn hex32(text: &str) -> [u8; 32] {
    const fn nibble(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("public key must be lowercase hex"),
        }
    }
    let bytes = text.as_bytes();
    assert!(bytes.len() == 64, "public key must be 64 hex characters");
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nibble(bytes[2 * i]) << 4) | nibble(bytes[2 * i + 1]);
        i += 1;
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Signed with the test seed by license-keys.test.mjs (PRINT_VECTORS=1), issued 2026-12-06, id 0102030405060708.
    pub const PRO: &str = "MURMELA-040GKRR0040G40R40M30E20097EQ85VBS8T6R112WG48EPTQ620PPKNQNEYE5ZCPMC3GDXSSEDZGMN95HQK8EGBD06S3EJFQ5TSG90GW2497ZA70CPNT5NZPMV1N600";
    pub const LIFETIME: &str = "MURMELA-0410KRR0040G40R40M30E2005HCV8K5ZWYEDJRJBV3BSHCQK7DMXXBQJX1TYR3S0Q6KB7T107YY81MTPPSCE64325M4P7X8F11FFFXKEDH5N5Q5BN4P179X9VZQ461R";
    pub const TRIAL_3: &str = "MURMELA-041GKRR3040G40R40M30E200MFE3FFJJF4FP17F5R99HYRQBEYPVSF2YG558XNYJ83NCYNBJ4828TB8SBJW9KC58NP6JFZ0T5HSANWM2K6WPA6C6SZ3EA4B67E85T38";
    pub const REWARD_12: &str = "MURMELA-0420KRRC040G40R40M30E2000MC35J6BQGVSDEWCDFW8NRBN5Y4EA0G7PQ58Z63737V55NZ9455H4QRD3MFTD94B6YD7TB9RP3W3KV7ZD1S79E1JNN93YCWQPP93810";
    pub const REWARD_1: &str = "MURMELA-0420KRR1040G40R40M30E200M4EDHVHMVN7ARNGZ624V583DZASE6VTQ6WFZP29BV7CK3WAK3VJ8517Y3B51Y34Z2MAZCBKXXH9G4MH5N057BDDD3DKAE54XQKZZY1R";
    /// Pro for 5 Macs, "Praxis Müller & Partner".
    pub const PRACTICE_5: &str = "MURMELA-040GKRR00M0G40R40M30E20RA1S62Y39ECG4VGXWDHP6AWH04RG50RBJEHQ6AWQV6F78RXP9RC5K04YPKTEXW1EJQ16ANJH83E4DGS8HCEXPCX6X9JQNC5P0FCN0MARFZBC18BZXC3MVW3JP2KZ6RZSA97X29KWW8R40P";

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn reads_every_kind_signed_by_the_site_code() {
        for (key, kind, months) in [
            (PRO, SignedKind::Pro, 0),
            (LIFETIME, SignedKind::Lifetime, 0),
            (TRIAL_3, SignedKind::Trial, 3),
            (REWARD_12, SignedKind::Reward, 12),
            (REWARD_1, SignedKind::Reward, 1),
        ] {
            assert_eq!(
                read(key),
                Ok(SignedKey { kind, issued: day("2026-12-06"), months, seats: 1, org: None, id: "0102030405060708".into() })
            );
        }
    }

    #[test]
    fn reads_seats_and_the_practice_name() {
        let key = read(PRACTICE_5).unwrap();
        assert_eq!((key.kind, key.seats, key.org.as_deref()), (SignedKind::Pro, 5, Some("Praxis Müller & Partner")));
    }

    #[test]
    fn forgives_case_spaces_and_dashes() {
        let messy: String = PRO
            .to_lowercase()
            .chars()
            .enumerate()
            .flat_map(|(i, c)| if i % 9 == 8 { vec!['-', c] } else { vec![c] })
            .collect();
        assert!(read(&format!("  {messy}\n")).is_ok());
        assert_eq!(canonical(&messy).as_deref(), Some(PRO));
    }

    #[test]
    fn refuses_tampered_foreign_and_junk_keys() {
        let mut tampered = PRO.to_string();
        let swap = if &tampered[12..13] == "A" { "B" } else { "A" };
        tampered.replace_range(12..13, swap);
        assert_eq!(read(&tampered), Err(KeyError::Invalid));
        assert_eq!(read_with(PRO, &hex32("e6c4dde72c23a3f4e9724b382ebe2df057f04cc6628abf54bc58d797535ec8e8")), Err(KeyError::Invalid));
        assert_eq!(read("MURMELA-1234"), Err(KeyError::Invalid));
        assert_eq!(read("MURMELA-U000"), Err(KeyError::Invalid));
        assert!(!looks_signed("38b1460a-5104-4067-a91d-77b872934d51"));
        assert!(looks_signed("murmela-abc"));
    }
}
