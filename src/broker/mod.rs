//! The credential broker's HTTP core (docs/architecture/credentials/broker.md,
//! *Per connection*): what `serve` runs over every request an
//! instance's `HTTP_PROXY` stream carries, before policy and injection.
//! All of it but [`upstream`] is pure over `BufRead` / `Write` / byte
//! slices, so it runs on any platform and tests need no sockets.
//!
//! - [`head`]: a request head, parsed with strict framing (one unambiguous
//!   body length or refusal), and case-insensitive header lookup.
//! - [`body`]: a request body by `Content-Length` or chunked, and a
//!   response body re-framed chunked.
//! - [`guard`]: the refusals that keep a browser in the sandbox from
//!   driving the broker (`Origin`, `Sec-Fetch-Site`, `Host`).
//! - [`redact`]: masking the injected value wherever it comes back.
//! - [`upstream`]: the HTTPS client calls go out on, with the address
//!   check on every address it dials.
//! - [`route`], [`rewrite`], [`refusal`]: a path against a claim's routes,
//!   upstream URLs turned into loopback ones, the broker's own answers.
//! - [`lfs`]: LFS batch responses' transfers behind handles on the
//!   instance's LFS listener.
//! - [`presence`]: the `presence` routes a call is and the targets they
//!   name.
//! - [`receive_pack`]: a push's commands read off its request ahead of
//!   the pack, and the `report-status` that refuses it.
//! - [`policy`], [`github`], [`orgs`], [`asks`], [`logins`], [`device`],
//!   [`exchange`], [`audit`], [`intercept`], [`serve`] (unix, with `serve`):
//!   the decision per call, the repo fence resolved to GitHub's ids, org
//!   slugs resolved to their ids, the permission requests held calls wait
//!   on, brokered logins' rewritten authorize URLs and recorded flows, a
//!   device login's user code and poll, their token exchange,
//!   `access.log`, intercept mode's TLS, and the
//!   [`Broker`](crate::devsbd::bridge::Broker) the daemon's bridges hand
//!   connections to.
//! - [`packages`] (unix): the package cache, registry tarballs answered
//!   from and kept in a per-machine store.
//! - [`placed`] (unix): a placed instance's logins and credentialed calls,
//!   relayed from its worker's broker to the member that placed it.
//! - [`websocket`] (unix): a switched WebSocket's two connections (TLS, or
//!   a placed instance's `CRED` stream) relayed as opaque bytes.
//!
//! A refusal reaches the caller as an `io::Error` of kind `InvalidData`
//! carrying an [`HttpError`] ([`refusal`]), so one `?` covers transport
//! failures and protocol violations alike while the caller can still answer
//! the latter with a status.
//! Any other `io::Error` is a transport failure: the connection drops with no
//! answer. `CONNECT` inside a brokered connection is refused (devsbd opens
//! tunnels), and so is `Upgrade`, but a WebSocket handshake in intercept
//! mode to a route its claim's `websocket` lists.

#![cfg_attr(not(unix), allow(dead_code, reason = "off unix nothing serves the broker"))]
#![allow(clippy::result_large_err, reason = "a `Refusal` is the slow path's value; boxing it would touch every `?`")]

#[cfg(test)]
mod anthropic_claim;
#[cfg(unix)]
pub mod asks;
#[cfg(unix)]
pub mod audit;
pub mod body;
#[cfg(test)]
mod chatgpt_claim;
#[cfg(unix)]
pub mod device;
#[cfg(unix)]
pub mod exchange;
#[cfg(test)]
mod gh_claim;
#[cfg(unix)]
pub mod github;
pub mod graphql;
pub mod guard;
pub mod head;
#[cfg(unix)]
pub mod intercept;
pub mod lfs;
#[cfg(unix)]
pub mod logins;
#[cfg(unix)]
pub mod orgs;
#[cfg(unix)]
pub mod packages;
#[cfg(unix)]
pub mod placed;
#[cfg(unix)]
pub mod policy;
pub mod presence;
pub mod receive_pack;
pub mod redact;
pub mod refusal;
pub mod rewrite;
pub mod route;
#[cfg(unix)]
pub mod serve;
pub mod upstream;
#[cfg(unix)]
pub mod websocket;

use std::fmt;
use std::io;

use crate::devsbd::control::CROCKFORD;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    HeadTooLarge,
    TooManyHeaders,
    Truncated,
    BareLineEnding,
    Malformed,
    UnsupportedVersion,
    BadTarget,
    Connect,
    LengthAndChunked,
    BadContentLength,
    BadTransferEncoding,
    Upgrade,
    Expectation,
    BadChunk,
    Trailers,
    Browser,
    Host,
}

impl HttpError {
    pub fn status(&self) -> u16 {
        match self {
            HttpError::HeadTooLarge | HttpError::TooManyHeaders => 431,
            HttpError::UnsupportedVersion => 505,
            HttpError::Expectation => 417,
            HttpError::Browser | HttpError::Host => 403,
            _ => 400,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HttpError::HeadTooLarge => "request head too large",
            HttpError::TooManyHeaders => "too many header fields",
            HttpError::Truncated => "connection closed inside a request head",
            HttpError::BareLineEnding => "line ending other than CRLF",
            HttpError::Malformed => "malformed request head",
            HttpError::UnsupportedVersion => "HTTP version other than 1.1 or 1.0",
            HttpError::BadTarget => "request target in neither origin-form nor absolute-form",
            HttpError::Connect => "CONNECT is not brokered",
            HttpError::LengthAndChunked => "both Content-Length and Transfer-Encoding",
            HttpError::BadContentLength => "invalid or conflicting Content-Length",
            HttpError::BadTransferEncoding => "Transfer-Encoding other than chunked",
            HttpError::Upgrade => "protocol upgrades are not brokered",
            HttpError::Expectation => "unsupported Expect",
            HttpError::BadChunk => "malformed chunk",
            HttpError::Trailers => "chunked trailers are not accepted",
            HttpError::Browser => "browser requests (Origin, Sec-Fetch-Site) are refused",
            HttpError::Host => "Host is not this listener's authority",
        })
    }
}

impl std::error::Error for HttpError {}

impl From<HttpError> for io::Error {
    fn from(e: HttpError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

pub fn refusal(e: &io::Error) -> Option<&HttpError> {
    e.get_ref()?.downcast_ref()
}

pub(crate) fn fresh_id(prefix: &str) -> Result<String, String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| format!("cannot read the OS random source: {e}"))?;
    let bits = u64::from_le_bytes(bytes);
    let chars: String = (0..12).map(|i| CROCKFORD[((bits >> (i * 5)) & 31) as usize] as char).collect();
    Ok(format!("{prefix}{chars}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_round_trips_through_io_error() {
        let e: io::Error = HttpError::LengthAndChunked.into();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(refusal(&e), Some(&HttpError::LengthAndChunked));
        assert_eq!(refusal(&io::Error::from(io::ErrorKind::UnexpectedEof)), None);
    }

    #[test]
    fn statuses() {
        assert_eq!(HttpError::BadChunk.status(), 400);
        assert_eq!(HttpError::HeadTooLarge.status(), 431);
        assert_eq!(HttpError::UnsupportedVersion.status(), 505);
        assert_eq!(HttpError::Expectation.status(), 417);
        assert_eq!(HttpError::Host.status(), 403);
    }
}
