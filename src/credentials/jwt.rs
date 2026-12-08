//! Compact JWTs (RFC 7519) as phantoms are shaped from them: unpadded
//! base64url, a strict [`parse`] that never verifies a signature, and JWT
//! phantoms ([`phantom`], [`phantom_from`]): the real token's header and
//! claims with their own `iat`/`exp`, and the instance's phantom for that
//! token as the signature segment. The phantom table knows a presented
//! value by its [`marker`], so a re-minted JWT phantom is the same phantom
//! (docs/architecture/credentials/decisions.md, *JWT phantoms*).

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

const REMINTED: [&str; 4] = ["iat", "exp", "nbf", "jti"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jwt<'a> {
    pub header: Map<String, Value>,
    pub claims: Map<String, Value>,
    pub signature: &'a str,
}

pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

pub fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 4 == 1 {
        return None;
    }
    let value = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for chunk in text.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (j, &b) in chunk.iter().enumerate() {
            n |= u32::from(value(b)?) << (18 - 6 * j);
        }
        let bytes = chunk.len() - 1;
        if n & (0xff_ffff >> (8 * bytes)) != 0 {
            return None;
        }
        out.extend_from_slice(&n.to_be_bytes()[1..1 + bytes]);
    }
    Some(out)
}

pub fn parse(token: &str) -> Result<Jwt<'_>> {
    let mut parts = token.split('.');
    let (Some(header), Some(claims), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("a JWT is three `.`-separated segments");
    };
    if !is_segment(signature) {
        bail!("a JWT's signature isn't unpadded base64url");
    }
    Ok(Jwt { header: object(header, "header")?, claims: object(claims, "payload")?, signature })
}

pub fn marker(value: &str) -> &str {
    parse(value).map_or(value, |jwt| jwt.signature)
}

pub fn phantom(real: &str, marker: &str, now: u64, lifetime: u64) -> Result<String> {
    let jwt = parse(real).context("the real token")?;
    phantom_from(&jwt.header, &jwt.claims, marker, now, lifetime)
}

pub fn phantom_from(
    header: &Map<String, Value>,
    claims: &Map<String, Value>,
    marker: &str,
    now: u64,
    lifetime: u64,
) -> Result<String> {
    if !is_segment(marker) {
        bail!("a JWT phantom's marker isn't unpadded base64url");
    }
    let mut claims = claims.clone();
    for name in REMINTED {
        claims.remove(name);
    }
    claims.insert("iat".into(), now.into());
    claims.insert("exp".into(), now.saturating_add(lifetime).into());
    Ok(format!("{}.{}.{marker}", encode(header)?, encode(&claims)?))
}

pub fn lifetime(claims: &Map<String, Value>, now: u64, expires_in: Option<u64>) -> u64 {
    match claims.get("exp").and_then(Value::as_u64) {
        Some(exp) => exp.saturating_sub(now),
        None => expires_in.unwrap_or(0),
    }
}

pub fn access_life(real: &str, now: u64, expires_in: Option<u64>) -> u64 {
    parse(real).map_or(expires_in.unwrap_or(0), |j| lifetime(&j.claims, now, expires_in))
}

pub fn access_phantom(real: &str, marker: &str, now: u64, expires_in: Option<u64>) -> Option<String> {
    phantom(real, marker, now, access_life(real, now, expires_in)).ok()
}

pub fn id_phantom(header: &str, claims: &str, marker: &str, now: u64, access_life: u64) -> Option<String> {
    let header: Map<String, Value> = serde_json::from_str(header).ok()?;
    let claims: Map<String, Value> = serde_json::from_str(claims).ok()?;
    let seconds = |name: &str| claims.get(name).and_then(Value::as_u64);
    let own = seconds("exp").zip(seconds("iat")).and_then(|(exp, iat)| exp.checked_sub(iat)).filter(|life| *life > 0);
    phantom_from(&header, &claims, marker, now, own.unwrap_or(access_life)).ok()
}

fn is_segment(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn object(segment: &str, what: &str) -> Result<Map<String, Value>> {
    let bytes = base64url_decode(segment).with_context(|| format!("a JWT's {what} isn't unpadded base64url"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("a JWT's {what} isn't a JSON object"))
}

fn encode(object: &Map<String, Value>) -> Result<String> {
    Ok(base64url(&serde_json::to_vec(object)?))
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    pub(crate) fn token(claims: Value, signature: &str) -> String {
        let header = json!({ "alg": "RS256", "typ": "JWT", "kid": "k1" });
        format!("{}.{}.{signature}", base64url(header.to_string().as_bytes()), base64url(claims.to_string().as_bytes()))
    }

    fn real() -> String {
        token(
            json!({
                "iss": "https://auth.example.test",
                "aud": ["app"],
                "sub": "user-1",
                "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1", "chatgpt_plan_type": "plus" },
                "iat": 100,
                "exp": 4000,
                "nbf": 100,
                "jti": "real-jti",
            }),
            "c2lnbmF0dXJl",
        )
    }

    #[test]
    fn base64url_round_trips_unpadded_and_canonical_only() {
        for raw in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", &[0xfb, 0xff], &[0, 1, 2, 253, 254, 255]] {
            assert_eq!(base64url_decode(&base64url(raw)).as_deref(), Some(raw), "{raw:?}");
        }
        assert_eq!(base64url_decode("-_8").unwrap(), [0xfb, 0xff]);
        for bad in ["Zg==", "Zg=", "Z", "Zm9vY", "Z+8", "Z/8", "Zm 9", "Zh", "Zm9"] {
            assert_eq!(base64url_decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn parse_takes_three_segments_of_json_objects_unverified() {
        let real = real();
        let jwt = parse(&real).unwrap();
        assert_eq!(jwt.header["kid"], "k1");
        assert_eq!(jwt.claims["sub"], "user-1");
        assert_eq!(jwt.signature, "c2lnbmF0dXJl");

        let (h, c) = (base64url(br#"{"alg":"none"}"#), base64url(br#"{"sub":"x"}"#));
        let array = base64url(b"[1]");
        let string = base64url(br#""x""#);
        for bad in [
            format!("{h}.{c}"),
            format!("{h}.{c}.s.t"),
            format!("{h}.{c}."),
            format!(".{c}.s"),
            format!("{h}..s"),
            format!("{h}=.{c}.s"),
            format!("{h}.{c}.s="),
            format!("{h}.{c}.s+t"),
            format!("{h}.!!.s"),
            format!("{array}.{c}.s"),
            format!("{h}.{string}.s"),
            format!("{h}.{}.s", base64url(b"{not json")),
            "sk-ant-oat01-dsbx_plain".to_string(),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
            assert_eq!(marker(&bad), bad, "not a JWT: the value is its own marker");
        }
    }

    #[test]
    fn a_phantom_keeps_the_header_and_claims_with_its_own_times_and_the_marker_as_signature() {
        let real = real();
        let p = phantom(&real, "sk-ant-oat01-dsbx_abc", 1000, 3600).unwrap();
        let jwt = parse(&p).unwrap();
        let original = parse(&real).unwrap();
        assert_eq!(jwt.header, original.header);
        assert_eq!(jwt.signature, "sk-ant-oat01-dsbx_abc");
        assert_eq!(marker(&p), "sk-ant-oat01-dsbx_abc");
        assert_eq!((&jwt.claims["iat"], &jwt.claims["exp"]), (&json!(1000), &json!(4600)));
        assert!(!jwt.claims.contains_key("nbf") && !jwt.claims.contains_key("jti"));
        let mut kept = original.claims.clone();
        for name in REMINTED {
            kept.remove(name);
        }
        let mut copied = jwt.claims.clone();
        copied.remove("iat");
        copied.remove("exp");
        assert_eq!(copied, kept);

        let again = phantom(&real, "sk-ant-oat01-dsbx_abc", 5000, 60).unwrap();
        assert_ne!(again, p);
        assert_eq!(marker(&again), marker(&p), "a re-minted phantom is the same phantom");
        assert_eq!(phantom_from(&original.header, &original.claims, "sk-ant-oat01-dsbx_abc", 1000, 3600).unwrap(), p);
        assert_eq!(marker(&real), "c2lnbmF0dXJl", "a real token's marker is its own signature");
    }

    #[test]
    fn a_phantom_needs_a_real_jwt_and_a_base64url_marker() {
        let real = real();
        for bad in ["", "a.b", "x=", "x y"] {
            assert!(phantom(&real, bad, 1, 1).is_err(), "{bad:?}");
        }
        assert!(phantom("not.a.jwt", "dsbx_x_abc", 1, 1).is_err());
        assert!(phantom("sk-ant-oat01-plain", "dsbx_x_abc", 1, 1).is_err());
        let wide = phantom(&real, "m", u64::MAX - 1, 10).unwrap();
        assert_eq!(parse(&wide).unwrap().claims["exp"], json!(u64::MAX));
    }
}
