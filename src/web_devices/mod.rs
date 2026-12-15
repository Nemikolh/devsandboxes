//! The web dashboard's paired devices and the pairing requests that mint
//! them (docs/architecture/web/devices.md): [`devices::Devices`], the file
//! of paired devices, each known by its token's SHA-256 only;
//! [`pairing::Pairings`], the pending requests, in memory, approved by
//! typing the code the device shows.
#![cfg_attr(not(test), allow(dead_code, reason = "wired into the daemon API by the next step"))]

pub mod devices;
pub mod pairing;

fn random_hex32() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("cannot read the OS random source: {e}"))?;
    Ok(hex::encode(bytes))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
