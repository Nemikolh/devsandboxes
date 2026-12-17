//! OpenAI's device login (Codex's `codex login --device-auth`), run on the
//! home for a claim's `openai-device` login. Not RFC 8628: a JSON user-code
//! request answered with a handle, a JSON poll by that handle answered 403
//! or 404 while pending and then with an authorization code and the PKCE
//! verifier the provider made, and a code exchange at the claim's token
//! endpoint with the device callback as `redirect_uri`. The endpoints, the
//! client id and both encodings are the claim's `brokered` ones, so the
//! home's login calls exactly what a sandbox's brokered one does.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::{Clock, Http, Reply, Ui, encode, fields, openable, seconds, text};
use crate::broker::redact::Secrets;
use crate::credentials::claim::{Body, Brokered, Device};
use crate::credentials::store::{OAuthToken, Secret};

pub const TIMEOUT: Duration = Duration::from_secs(15 * 60);

const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);

pub struct UserCode {
    pub handle: Secret,
    pub user_code: String,
    pub interval: Duration,
}

pub fn parse_user_code(status: u16, content_type: Option<&str>, body: &[u8]) -> Result<UserCode> {
    match status {
        200..=299 => {}
        404 => bail!("the user-code endpoint answered 404: device code login isn't enabled there"),
        _ => bail!("the user-code endpoint answered {status}"),
    }
    let map = fields(content_type, body).context("the user-code endpoint's reply")?;
    let handle = text(&map, "device_auth_id").context("the user-code endpoint's reply has no `device_auth_id`")?;
    let user_code = text(&map, "user_code")
        .or_else(|| text(&map, "usercode"))
        .context("the user-code endpoint's reply has no `user_code`")?;
    Ok(UserCode {
        handle: Secret::new(handle),
        user_code,
        interval: seconds(&map, "interval").map_or(DEFAULT_INTERVAL, Duration::from_secs).max(Duration::from_secs(1)),
    })
}

pub enum Polled {
    Pending,
    Issued { code: Secret, verifier: Secret },
}

pub fn parse_poll(status: u16, content_type: Option<&str>, body: &[u8]) -> Result<Polled> {
    match status {
        200..=299 => {}
        403 | 404 => return Ok(Polled::Pending),
        _ => bail!("the poll endpoint answered {status}"),
    }
    let map = fields(content_type, body).context("the poll endpoint's reply")?;
    let need = |key: &str| text(&map, key).map(Secret::new).with_context(|| format!("the poll endpoint's reply has no `{key}`"));
    Ok(Polled::Issued { code: need("authorization_code")?, verifier: need("code_verifier")? })
}

pub fn poll(interval: Duration, clock: &mut dyn Clock, mut ask: impl FnMut() -> Result<Polled>) -> Result<(Secret, Secret)> {
    let deadline = clock.now() + TIMEOUT;
    loop {
        if let Polled::Issued { code, verifier } = ask()? {
            return Ok((code, verifier));
        }
        let now = clock.now();
        if now >= deadline {
            bail!("the login wasn't approved within {} minutes: run `devsandbox login` again", TIMEOUT.as_secs() / 60);
        }
        clock.sleep(interval.min(deadline - now));
    }
}

pub struct Endpoints<'a> {
    pub brokered: &'a Brokered,
    pub device: &'a Device,
    pub page: &'a str,
}

pub fn login(http: &Http, at: &Endpoints<'_>, dial: &dyn Fn(&str) -> String, clock: &mut dyn Clock, ui: &mut dyn Ui) -> Result<OAuthToken> {
    let (b, d) = (at.brokered, at.device);
    let client_id = b.client_id.as_deref().context("the claim's device login names no `clientId`")?;
    let post = |url: &str, encoding: Body, body: &[u8]| http.post_encoded(&dial(url), encoding, body);
    let (status, ct, body) = post(&d.usercode, Body::Json, &encode(Body::Json, &[("client_id", client_id)]))?;
    let code = parse_user_code(status, ct.as_deref(), &body).with_context(|| format!("calling {}", d.usercode))?;
    ui.show(&format!(
        "Open {} and enter the code {} (it expires in {} min); waiting…\n",
        crate::open::printable(at.page),
        crate::open::printable(&code.user_code),
        TIMEOUT.as_secs() / 60
    ));
    if openable(at.page) {
        ui.open(at.page);
    }
    let asked = encode(Body::Json, &[("device_auth_id", code.handle.expose()), ("user_code", &code.user_code)]);
    let (issued, verifier) = poll(code.interval, clock, || {
        let (status, ct, body) = post(&d.poll, Body::Json, &asked)?;
        parse_poll(status, ct.as_deref(), &body).with_context(|| format!("calling {}", d.poll))
    })?;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", issued.expose()),
        ("redirect_uri", d.redirect_uri.as_str()),
        ("code_verifier", verifier.expose()),
    ];
    match http.token_encoded(&dial(&b.token), b.body, &form)? {
        Reply::Token(t) => Ok(OAuthToken { body: b.refresh_encoding(), ..t.into_record(&b.token, client_id, clock.unix()) }),
        Reply::Error(e) => {
            let mut why = format!("the token endpoint refused the code: {e}").into_bytes();
            Secrets::new([code.handle.expose(), issued.expose(), verifier.expose()].map(|s| s.as_bytes().to_vec())).mask(&mut why);
            bail!("{}", String::from_utf8_lossy(&why))
        }
    }
}
