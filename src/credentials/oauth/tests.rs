use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::RootCertStore;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use super::browser::{self, Callback, callback};
use super::device::{self, Authorization, Poller};
use super::openai_device;
use super::*;
use crate::broker::upstream::Timeouts;

pub(crate) struct FakeClock {
    pub now: Duration,
    pub slept: Vec<Duration>,
}

impl FakeClock {
    pub(crate) fn new() -> FakeClock {
        FakeClock { now: Duration::ZERO, slept: Vec::new() }
    }
}

pub(crate) const UNIX: u64 = 1_700_000_000;

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.now
    }
    fn sleep(&mut self, d: Duration) {
        self.slept.push(d);
        self.now += d;
    }
    fn unix(&self) -> u64 {
        UNIX
    }
}

pub(crate) fn http() -> Http {
    let mut roots = RootCertStore::empty();
    let ca = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
    roots.add(CertificateDer::from_pem_file(ca).unwrap()).unwrap();
    let timeouts = Timeouts { connect: Duration::from_secs(5), idle: Duration::from_secs(10) };
    Http::loopback(Upstream::new(roots, None, timeouts).unwrap())
}

pub(crate) fn json(status: u16, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

pub(crate) fn path(head: &str) -> &str {
    head.split(' ').nth(1).unwrap_or_default()
}

pub(crate) fn form(body: &[u8]) -> Vec<(String, String)> {
    form_decode(std::str::from_utf8(body).unwrap())
}

pub(crate) fn field<'a>(form: &'a [(String, String)], key: &str) -> Option<&'a str> {
    form.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

pub(crate) const GITHUB_TOKEN: &str = r#"{"access_token":"ghu_live","expires_in":28800,"refresh_token":"ghr_live","refresh_token_expires_in":15897600,"token_type":"bearer","scope":""}"#;

pub(crate) const GH_OAUTH_TOKEN: &str = r#"{"access_token":"gho_x","token_type":"bearer","scope":"repo,read:org"}"#;

pub(crate) fn device_provider() -> (u16, crate::broker::serve::tests::Seen) {
    device_provider_issuing(GITHUB_TOKEN)
}

pub(crate) fn device_provider_issuing(token: &'static str) -> (u16, crate::broker::serve::tests::Seen) {
    let polls = AtomicUsize::new(0);
    crate::broker::serve::tests::upstream_server(move |head, body| {
        let f = form(body);
        assert!(head.contains("\r\nAccept: application/json\r\n"), "{head}");
        match path(head) {
            "/device" => json(
                200,
                r#"{"device_code":"dev-123","user_code":"WDJB-MJHT","verification_uri":"https://github.com/login/device","expires_in":899,"interval":5}"#,
            ),
            "/token" if field(&f, "device_code") != Some("dev-123") => json(200, r#"{"error":"incorrect_device_code"}"#),
            "/token" => match polls.fetch_add(1, Ordering::SeqCst) {
                0 => json(200, r#"{"error":"authorization_pending","error_description":"wait"}"#),
                1 => json(200, r#"{"error":"slow_down","interval":10}"#),
                _ => json(200, token),
            },
            _ => json(404, "{}"),
        }
    })
}

fn reply(r: Result<Reply>) -> std::result::Result<TokenSet, OAuthError> {
    match r.unwrap() {
        Reply::Token(t) => Ok(t),
        Reply::Error(e) => Err(e),
    }
}

const JSON: Option<&str> = Some("application/json");

#[test]
fn github_token_replies() {
    let t = reply(parse_token_reply(200, JSON, GITHUB_TOKEN.as_bytes())).ok().unwrap();
    assert_eq!(t.access_token.expose(), "ghu_live");
    assert_eq!(t.refresh_token.as_ref().unwrap().expose(), "ghr_live");
    assert_eq!((t.expires_in, t.refresh_token_expires_in, t.scope.as_deref()), (Some(28800), Some(15897600), None));
    let r = t.into_record("https://x/t", "Iv1.c", UNIX);
    assert_eq!((r.expires_at, r.refresh_expires_at), (Some(UNIX + 28800), Some(UNIX + 15897600)));
    assert_eq!((r.token_url.as_str(), r.client_id.as_str()), ("https://x/t", "Iv1.c"));

    let e = reply(parse_token_reply(200, JSON, br#"{"error":"slow_down","error_description":"Too many","interval":10}"#));
    let e = e.err().unwrap();
    assert_eq!((e.code.as_str(), e.description.as_deref(), e.interval), ("slow_down", Some("Too many"), Some(10)));
    let form = Some("application/x-www-form-urlencoded; charset=utf-8");
    let t = reply(parse_token_reply(200, form, b"access_token=gho_x&scope=repo%2Cgist&token_type=bearer")).ok().unwrap();
    assert_eq!((t.access_token.expose(), t.scope.as_deref(), t.expires_in), ("gho_x", Some("repo,gist"), None));
    let e = reply(parse_token_reply(200, form, b"error=bad_verification_code&error_description=The+code+is+wrong"));
    assert_eq!(e.err().unwrap().to_string(), "bad_verification_code (The code is wrong)");
}

#[test]
fn a_jwt_access_tokens_record_expires_at_the_earlier_of_its_exp_and_expires_in() {
    let access = crate::credentials::jwt::tests::token(serde_json::json!({ "exp": UNIX + 3600 }), "sig");
    let expires_at = |expires_in: &str| {
        let body = format!(r#"{{"access_token":"{access}"{expires_in}}}"#);
        reply(parse_token_reply(200, JSON, body.as_bytes())).ok().unwrap().into_record("https://x/t", "c", UNIX).expires_at
    };
    assert_eq!(expires_at(""), Some(UNIX + 3600), "no `expires_in`: the token's own `exp`");
    assert_eq!(expires_at(r#","expires_in":864000"#), Some(UNIX + 3600), "an `expires_in` past the token's life");
    assert_eq!(expires_at(r#","expires_in":600"#), Some(UNIX + 600), "a shorter `expires_in`");
    let no_exp = crate::credentials::jwt::tests::token(serde_json::json!({ "sub": "x" }), "sig");
    let body = format!(r#"{{"access_token":"{no_exp}"}}"#);
    assert_eq!(reply(parse_token_reply(200, JSON, body.as_bytes())).ok().unwrap().into_record("https://x/t", "c", UNIX).expires_at, None);
}

#[test]
fn rfc6749_replies_and_refusals() {
    let e = reply(parse_token_reply(400, JSON, br#"{"error":"invalid_grant","error_description":"bad\ncode"}"#));
    assert_eq!(e.err().unwrap().to_string(), "invalid_grant (bad\\ncode)", "control characters escaped");
    let t = reply(parse_token_reply(200, None, br#"{"access_token":"a","expires_in":"3600","token_type":"Bearer"}"#));
    assert_eq!(t.ok().unwrap().expires_in, Some(3600));

    for (status, body, wants) in [
        (500, &br#"{"access_token":"sekrit"}"#[..], "answered 500 with no access token"),
        (200, br#"{"token_type":"bearer"}"#, "answered 200 with no access token"),
        (200, br#"{"access_token":"sekrit","token_type":"mac"}"#, "a `mac` token, not a bearer one"),
        (200, b"<html>sekrit</html>", "neither a JSON object nor a form"),
        (200, br#"["sekrit"]"#, "neither a JSON object nor a form"),
    ] {
        let err = format!("{:#}", parse_token_reply(status, JSON, body).err().unwrap());
        assert!(err.contains(wants) && !err.contains("sekrit"), "{err}");
    }
}

#[test]
fn only_https_urls_without_control_characters_reach_the_opener() {
    assert!(openable("https://github.com/login/device"));
    for url in ["http://github.com/login/device", "file:///etc/passwd", "javascript:alert(1)", "https://x/\u{1b}[31m", "https://x/\n", "-https://x"] {
        assert!(!openable(url), "{url:?}");
    }
}

#[test]
fn forms_encode_and_decode() {
    let enc = form_encode(&[("redirect_uri", "http://127.0.0.1:5/callback"), ("a b", "x+y&z=é~")]);
    assert_eq!(enc, "redirect_uri=http%3A%2F%2F127.0.0.1%3A5%2Fcallback&a%20b=x%2By%26z%3D%C3%A9~");
    let back = form_decode(&enc);
    assert_eq!(back, [("redirect_uri".into(), "http://127.0.0.1:5/callback".into()), ("a b".into(), "x+y&z=é~".into())]);
    assert_eq!(form_decode("a=%zz&b&&c=%4"), [("a".into(), "%zz".into()), ("b".into(), String::new()), ("c".into(), "%4".into())]);
}

#[test]
fn base64url_and_pkce() {
    for (raw, want) in [("", ""), ("f", "Zg"), ("fo", "Zm8"), ("foo", "Zm9v"), ("foob", "Zm9vYg"), ("fooba", "Zm9vYmE")] {
        assert_eq!(base64url(raw.as_bytes()), want);
    }
    assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    let octets = [
        116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37, 77, 105, 214, 191, 240,
        91, 88, 5, 88, 83, 132, 141, 121,
    ];
    let verifier = base64url(&octets);
    assert_eq!(verifier, "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
    assert_eq!(pkce_challenge(&verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");

    let (a, b) = (random(32).unwrap(), random(32).unwrap());
    assert_eq!(a.len(), 43, "RFC 7636's 43-character minimum");
    assert_ne!(a, b);
}

#[test]
fn device_authorization_replies() {
    let form = Some("application/x-www-form-urlencoded");
    let a = device::parse_authorization(
        200,
        form,
        b"device_code=d&expires_in=900&interval=5&user_code=AB-CD&verification_uri=https%3A%2F%2Fgithub.com%2Flogin%2Fdevice",
    )
    .unwrap();
    assert_eq!((a.device_code.expose(), a.user_code.as_str(), a.expires_in, a.interval), ("d", "AB-CD", 900, Some(5)));
    assert_eq!(a.verification_uri, "https://github.com/login/device");
    let google = br#"{"device_code":"d","user_code":"u","verification_url":"https://g/device","expires_in":60}"#;
    assert_eq!(device::parse_authorization(200, JSON, google).unwrap().verification_uri, "https://g/device");

    for (status, body, wants) in [
        (200, &br#"{"error":"device_flow_disabled"}"#[..], "refused: device_flow_disabled"),
        (400, br#"{"error":"invalid_client","error_description":"no"}"#, "refused: invalid_client (no)"),
        (500, br#"{"device_code":"sekrit"}"#, "answered 500"),
        (200, br#"{"device_code":"sekrit","verification_uri":"https://x","expires_in":5}"#, "no `user_code`"),
    ] {
        let err = format!("{:#}", device::parse_authorization(status, JSON, body).err().unwrap());
        assert!(err.contains(wants) && !err.contains("sekrit"), "{err}");
    }
}

fn auth(expires_in: u64, interval: Option<u64>) -> Authorization {
    Authorization {
        device_code: Secret::new("d".into()),
        user_code: "u".into(),
        verification_uri: "https://x".into(),
        verification_uri_complete: None,
        expires_in,
        interval,
    }
}

fn err(code: &str, interval: Option<u64>) -> Reply {
    Reply::Error(OAuthError { code: code.into(), description: None, interval })
}

fn token() -> Reply {
    parse_token_reply(200, JSON, GITHUB_TOKEN.as_bytes()).unwrap()
}

fn run_poll(a: &Authorization, replies: Vec<Reply>) -> (Result<TokenSet>, Vec<u64>) {
    let mut clock = FakeClock::new();
    let mut replies = replies.into_iter();
    let out = device::poll(a, &mut clock, || Ok(replies.next().expect("polled past the script")));
    (out, clock.slept.iter().map(Duration::as_secs).collect())
}

#[test]
fn the_device_poll_waits_slows_down_and_ends() {
    let (out, slept) = run_poll(&auth(900, Some(5)), vec![err("authorization_pending", None), token()]);
    assert_eq!(out.unwrap().access_token.expose(), "ghu_live");
    assert_eq!(slept, [5, 5]);

    let replies = vec![err("slow_down", None), err("slow_down", Some(30)), err("authorization_pending", None), token()];
    let (out, slept) = run_poll(&auth(900, None), replies);
    assert!(out.is_ok());
    assert_eq!(slept, [5, 10, 30, 30], "5 s by default");

    for (code, wants) in [
        ("access_denied", "denied at the provider"),
        ("expired_token", "the code expired"),
        ("unsupported_grant_type", "refused: unsupported_grant_type"),
    ] {
        let (out, _) = run_poll(&auth(900, Some(1)), vec![err("authorization_pending", None), err(code, None)]);
        let e = out.err().unwrap().to_string();
        assert!(e.contains(wants), "{code}: {e}");
    }

    let (out, slept) = run_poll(&auth(12, Some(5)), vec![err("authorization_pending", None), err("authorization_pending", None)]);
    assert!(out.err().unwrap().to_string().contains("the code expired"));
    assert_eq!(slept, [5, 5, 5]);

    let mut p = Poller::new(&auth(10, Some(0)), Duration::from_secs(7));
    assert_eq!(p, Poller { interval: Duration::from_secs(1), deadline: Duration::from_secs(17) }, "at least 1 s");
    assert!(matches!(p.next(err("authorization_pending", None)).unwrap(), device::Step::Again));
}

#[test]
fn openais_user_code_takes_its_string_interval_or_a_number() {
    let parse = |body: &str| openai_device::parse_user_code(200, JSON, body.as_bytes());
    let interval = |body: &str| parse(body).unwrap().interval.as_secs();
    let c = parse(r#"{"device_auth_id":"h","user_code":"ABCD-1234","interval":"5"}"#).unwrap();
    assert_eq!((c.handle.expose(), c.user_code.as_str(), c.interval), ("h", "ABCD-1234", Duration::from_secs(5)));
    assert_eq!(parse(r#"{"device_auth_id":"h","usercode":"WXYZ"}"#).unwrap().user_code, "WXYZ", "Codex's alias");
    assert_eq!(interval(r#"{"device_auth_id":"h","user_code":"u","interval":7}"#), 7, "a number too");
    assert_eq!(interval(r#"{"device_auth_id":"h","user_code":"u","interval":" 10 "}"#), 10, "trimmed, as Codex reads it");
    assert_eq!(interval(r#"{"device_auth_id":"h","user_code":"u"}"#), 5, "none: 5 s");
    assert_eq!(interval(r#"{"device_auth_id":"h","user_code":"u","interval":"0"}"#), 1, "at least 1 s");
    assert_eq!(interval(r#"{"device_auth_id":"h","user_code":"u","interval":"soon"}"#), 5);

    for (status, body, wants) in [
        (404, &b"{}"[..], "answered 404: device code login isn't enabled there"),
        (500, br#"{"device_auth_id":"sekrit"}"#, "answered 500"),
        (200, br#"{"device_auth_id":"sekrit"}"#, "no `user_code`"),
        (200, br#"{"user_code":"u"}"#, "no `device_auth_id`"),
        (200, b"sekrit", "neither a JSON object nor a form"),
    ] {
        let err = format!("{:#}", openai_device::parse_user_code(status, JSON, body).err().unwrap());
        assert!(err.contains(wants) && !err.contains("sekrit"), "{err}");
    }
}

#[test]
fn openais_poll_is_pending_on_403_and_404_and_issues_the_code_and_verifier() {
    let issued = br#"{"authorization_code":"c","code_challenge":"ch","code_verifier":"v"}"#;
    let openai_device::Polled::Issued { code, verifier } = openai_device::parse_poll(200, JSON, issued).unwrap() else { panic!() };
    assert_eq!((code.expose(), verifier.expose()), ("c", "v"));
    for status in [403, 404] {
        assert!(matches!(openai_device::parse_poll(status, JSON, b"sekrit").unwrap(), openai_device::Polled::Pending));
    }
    for (status, body, wants) in [
        (400, &br#"{"error":"sekrit"}"#[..], "the poll endpoint answered 400"),
        (401, b"", "answered 401"),
        (200, br#"{"authorization_code":"sekrit"}"#, "no `code_verifier`"),
    ] {
        let err = format!("{:#}", openai_device::parse_poll(status, JSON, body).err().unwrap());
        assert!(err.contains(wants) && !err.contains("sekrit"), "{err}");
    }
}

#[test]
fn openais_poll_gives_up_after_15_minutes() {
    let pending = || Ok(openai_device::Polled::Pending);
    let mut clock = FakeClock::new();
    let err = openai_device::poll(Duration::from_secs(5), &mut clock, pending).err().unwrap().to_string();
    assert_eq!(err, "the login wasn't approved within 15 minutes: run `devsandbox login` again");
    assert_eq!(clock.now, openai_device::TIMEOUT, "the last sleep cut to the deadline");
    let mut clock = FakeClock::new();
    openai_device::poll(Duration::from_secs(7 * 60), &mut clock, pending).unwrap_err();
    assert_eq!(clock.slept.iter().map(Duration::as_secs).collect::<Vec<_>>(), [420, 420, 60]);

    let mut asked = 0;
    let mut clock = FakeClock::new();
    let (code, _) = openai_device::poll(Duration::from_secs(5), &mut clock, || {
        asked += 1;
        Ok(match asked {
            1 => openai_device::Polled::Pending,
            _ => openai_device::Polled::Issued { code: Secret::new("c".into()), verifier: Secret::new("v".into()) },
        })
    })
    .unwrap();
    assert_eq!((code.expose(), clock.slept.as_slice()), ("c", &[Duration::from_secs(5)][..]), "asked at once, then each interval");
}

struct Seen {
    shown: String,
    opened: Vec<String>,
}

impl Ui for Seen {
    fn show(&mut self, text: &str) {
        self.shown.push_str(text);
    }
    fn open(&mut self, url: &str) {
        self.opened.push(url.to_string());
    }
}

#[test]
fn device_login_end_to_end() {
    let (port, seen) = device_provider();
    let at = device::Endpoints {
        client_id: "Iv1.mine",
        device_url: &format!("https://127.0.0.1:{port}/device"),
        token_url: &format!("https://127.0.0.1:{port}/token"),
        scope: None,
    };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let mut clock = FakeClock::new();
    let rec = device::login(&http(), &at, &mut clock, &mut ui).unwrap();
    assert_eq!(rec.access_token.expose(), "ghu_live");
    assert_eq!(rec.refresh_token.unwrap().expose(), "ghr_live");
    assert_eq!((rec.expires_at, rec.client_id.as_str()), (Some(UNIX + 28800), "Iv1.mine"));
    assert_eq!(rec.token_url, at.token_url);
    assert!(ui.shown.contains("Open https://github.com/login/device and enter the code WDJB-MJHT"), "{}", ui.shown);
    assert_eq!(ui.opened, ["https://github.com/login/device"]);
    assert_eq!(clock.slept.iter().map(Duration::as_secs).collect::<Vec<_>>(), [5, 5, 10]);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(form(&seen[0].1), [("client_id".into(), "Iv1.mine".into())]);
    let poll = form(&seen[1].1);
    assert_eq!(field(&poll, "grant_type"), Some("urn:ietf:params:oauth:grant-type:device_code"));
    assert_eq!((field(&poll, "client_id"), field(&poll, "device_code")), (Some("Iv1.mine"), Some("dev-123")));
}

#[test]
fn device_login_with_a_scope_and_a_token_that_never_expires() {
    let (port, seen) = device_provider_issuing(GH_OAUTH_TOKEN);
    let at = device::Endpoints {
        client_id: "178c6fc778ccc68e1d6a",
        device_url: &format!("https://127.0.0.1:{port}/device"),
        token_url: &format!("https://127.0.0.1:{port}/token"),
        scope: Some("repo read:org"),
    };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let rec = device::login(&http(), &at, &mut FakeClock::new(), &mut ui).unwrap();
    assert_eq!(rec.access_token.expose(), "gho_x");
    assert_eq!((rec.refresh_token.is_none(), rec.expires_at, rec.refresh_expires_at), (true, None, None));
    assert_eq!(rec.scope.as_deref(), Some("repo,read:org"));
    assert!(!refresh::due(&rec, u64::MAX), "never due");
    let code = form(&seen.lock().unwrap()[0].1);
    assert_eq!(code, [("client_id".into(), "178c6fc778ccc68e1d6a".into()), ("scope".into(), "repo read:org".into())]);
}

#[test]
fn the_oauth_endpoints_take_the_address_check() {
    let (port, seen) = device_provider();
    let public = Http { upstream: http().upstream, private: false };
    let at = device::Endpoints {
        client_id: "c",
        device_url: &format!("https://127.0.0.1:{port}/device"),
        token_url: &format!("https://127.0.0.1:{port}/token"),
        scope: None,
    };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let err = format!("{:#}", device::login(&public, &at, &mut FakeClock::new(), &mut ui).err().unwrap());
    assert!(err.contains("loopback, link-local, private or reserved"), "{err}");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn callbacks_count_only_with_this_state() {
    let s = "st4te";
    assert_eq!(callback("GET", "/callback?code=abc&state=st4te", s), Callback::Code("abc".into()));
    assert_eq!(callback("GET", "/callback?state=st4te&code=a%2Fb", s), Callback::Code("a/b".into()));
    for (target, status) in [
        ("/callback?code=abc&state=other", 400),
        ("/callback?code=abc&state=st4t", 400),
        ("/callback?code=abc", 400),
        ("/callback?code=abc&state=st4te&state=st4te", 400),
        ("/callback?code=a&code=b&state=st4te", 400),
        ("/callback?state=st4te", 400),
        ("/callback?code=&state=st4te", 400),
        ("/callback?error=access_denied&state=other", 400),
        ("/favicon.ico", 404),
        ("/callbackx?code=abc&state=st4te", 404),
    ] {
        assert!(matches!(callback("GET", target, s), Callback::Refused(st, _) if st == status), "{target}");
    }
    assert!(matches!(callback("POST", "/callback?code=abc&state=st4te", s), Callback::Refused(405, _)));
    assert_eq!(
        callback("GET", "/callback?error=access_denied&error_description=The+user+said%0Ano&state=st4te", s),
        Callback::Denied("access_denied (The user said\\nno)".into())
    );
}

#[test]
fn authorize_urls() {
    let u = browser::authorize_url("https://github.com/login/oauth/authorize", "Iv1.c", None, None, "http://127.0.0.1:9/callback", "s", "ch");
    assert_eq!(
        u,
        "https://github.com/login/oauth/authorize?response_type=code&client_id=Iv1.c&\
         redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fcallback&state=s&code_challenge=ch&code_challenge_method=S256"
    );
    assert!(browser::authorize_url("https://x/a?prompt=consent", "c", None, None, "r", "s", "ch").starts_with("https://x/a?prompt=consent&response_type=code&"));
    let u = browser::authorize_url("https://x/a", "c", Some("repo read:org"), None, "r", "s", "ch");
    assert!(u.ends_with("&code_challenge_method=S256&scope=repo%20read%3Aorg"), "{u}");
    let u = browser::authorize_url("https://x/a", "c", None, Some("https://mcp.example.com/mcp"), "r", "s", "ch");
    assert!(u.ends_with("&code_challenge_method=S256&resource=https%3A%2F%2Fmcp.example.com%2Fmcp"), "{u}");
}

pub(crate) fn browser_opener(challenge: Arc<Mutex<Option<String>>>) -> impl FnMut(&str) + Send + 'static {
    move |url: &str| {
        let query = form_decode(url.split_once('?').unwrap().1);
        let get = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("code_challenge_method"), "S256");
        *challenge.lock().unwrap() = Some(get("code_challenge"));
        let (redirect, state) = (get("redirect_uri"), get("state"));
        std::thread::spawn(move || {
            let rest = redirect.strip_prefix("http://").unwrap();
            let (authority, path) = rest.split_once('/').unwrap();
            let call = |target: String| {
                let mut tcp = TcpStream::connect(authority).unwrap();
                write!(tcp, "GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").unwrap();
                let mut out = String::new();
                tcp.read_to_string(&mut out).unwrap();
                out
            };
            assert!(call("/favicon.ico".into()).starts_with("HTTP/1.1 404 "));
            assert!(call(format!("/{path}?code=forged&state=nope")).starts_with("HTTP/1.1 400 "));
            let ok = call(format!("/{path}?code=the-code&state={state}"));
            assert!(ok.starts_with("HTTP/1.1 200 ") && ok.contains("Logged in"), "{ok}");
        });
    }
}

fn code_answer(challenge: &Mutex<Option<String>>, head: &str, body: &[u8]) -> Vec<u8> {
    let f = form(body);
    let verified = field(&f, "code_verifier").map(pkce_challenge) == *challenge.lock().unwrap();
    match (path(head), field(&f, "grant_type"), field(&f, "code")) {
        ("/token", Some("authorization_code"), Some("the-code")) if verified => json(200, GITHUB_TOKEN),
        ("/token", ..) => json(400, r#"{"error":"invalid_grant"}"#),
        _ => json(404, "{}"),
    }
}

pub(crate) fn code_provider(challenge: Arc<Mutex<Option<String>>>) -> (u16, crate::broker::serve::tests::Seen) {
    crate::broker::serve::tests::upstream_server(move |head, body| code_answer(&challenge, head, body))
}

pub(crate) const ISSUED: &str = r#"{"client_id":"dyn-client","client_secret":"REALclientsecret","client_secret_expires_at":0}"#;

pub(crate) fn registering_provider(
    challenge: Arc<Mutex<Option<String>>>,
    status: u16,
    issued: &'static str,
) -> (u16, crate::broker::serve::tests::Seen) {
    crate::broker::serve::tests::upstream_server(move |head, body| match path(head) {
        "/register" => json(status, issued),
        _ => code_answer(&challenge, head, body),
    })
}

struct Browser<F>(F, String);

impl<F: FnMut(&str)> Ui for Browser<F> {
    fn show(&mut self, text: &str) {
        self.1.push_str(text);
    }
    fn open(&mut self, url: &str) {
        (self.0)(url)
    }
}

#[test]
fn browser_login_end_to_end() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = code_provider(challenge.clone());
    let at = browser::Endpoints {
        client: browser::Client::Fixed("Iv1.c"),
        authorize_url: "https://github.example/login/oauth/authorize",
        token_url: &format!("https://127.0.0.1:{port}/token"),
        scope: None,
        resource: Some("https://mcp.example.com/mcp"),
        metadata: None,
    };
    let mut ui = Browser(browser_opener(challenge), String::new());
    let rec = browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut ui).unwrap();
    assert_eq!((rec.access_token.expose(), rec.client_id.as_str()), ("ghu_live", "Iv1.c"));
    assert_eq!(rec.resource.as_deref(), Some("https://mcp.example.com/mcp"));
    assert!(ui.1.contains("visit:\n  https://github.example/login/oauth/authorize?response_type=code&"), "{}", ui.1);
    assert!(ui.1.contains("&resource=https%3A%2F%2Fmcp.example.com%2Fmcp"), "{}", ui.1);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let f = form(&seen[0].1);
    assert!(field(&f, "redirect_uri").unwrap().starts_with("http://127.0.0.1:"));
    assert!(field(&f, "redirect_uri").unwrap().ends_with("/callback"));
    assert_eq!(field(&f, "client_id"), Some("Iv1.c"));
    assert_eq!(field(&f, "client_secret"), None);
    assert_eq!(field(&f, "resource"), Some("https://mcp.example.com/mcp"));
    assert_eq!(rec.client_secret, None);
}

#[test]
fn the_registration_request_and_its_replies() {
    let body = browser::registration("http://127.0.0.1:9/callback", None);
    assert_eq!(
        body,
        serde_json::json!({
            "client_name": "devsandbox",
            "redirect_uris": ["http://127.0.0.1:9/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })
    );
    assert_eq!(browser::registration("r", Some("read write"))["scope"], "read write");

    let r = browser::parse_registration(201, JSON, ISSUED.as_bytes()).unwrap();
    assert_eq!((r.client_id.as_str(), r.client_secret.unwrap().expose()), ("dyn-client", "REALclientsecret"));
    let r = browser::parse_registration(200, JSON, br#"{"client_id":"public"}"#).unwrap();
    assert_eq!((r.client_id.as_str(), r.client_secret.is_none()), ("public", true));

    let long = format!(r#"{{"client_id":"{}"}}"#, "a".repeat(browser::MAX_CLIENT_ID + 1));
    for (status, body, wants) in [
        (
            400,
            &br#"{"error":"invalid_redirect_uri","error_description":"loopback\nonly"}"#[..],
            "refused the client (400): invalid_redirect_uri (loopback\\nonly)",
        ),
        (500, br#"{"client_id":"sekrit"}"#, "the registration endpoint answered 500"),
        (500, b"<html>sekrit</html>", "the registration endpoint answered 500"),
        (201, br#"{"client_secret":"sekrit"}"#, "issued no `client_id`"),
        (201, br#"{"client_id":"","client_secret":"sekrit"}"#, "issued no `client_id`"),
        (201, br#"{"client_id":"a b","client_secret":"sekrit"}"#, "with whitespace"),
        (201, long.as_bytes(), "over 512 bytes"),
    ] {
        let err = format!("{:#}", browser::parse_registration(status, JSON, body).err().unwrap());
        assert!(err.contains(wants) && !err.contains("sekrit"), "{err}");
    }
}

fn registered_endpoints(port: u16) -> (String, String) {
    (format!("https://127.0.0.1:{port}/token"), format!("https://127.0.0.1:{port}/register"))
}

#[test]
fn browser_login_registers_its_client_for_the_listeners_redirect() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = registering_provider(challenge.clone(), 201, ISSUED);
    let (token_url, register_url) = registered_endpoints(port);
    let at = browser::Endpoints {
        client: browser::Client::Register(&register_url),
        authorize_url: "https://mcp.example.com/authorize",
        token_url: &token_url,
        scope: Some("read"),
        resource: None,
        metadata: None,
    };
    let opened = Arc::new(Mutex::new(Vec::new()));
    let (log, mut open) = (opened.clone(), browser_opener(challenge));
    let mut ui = Browser(
        move |url: &str| {
            log.lock().unwrap().push(url.to_string());
            open(url)
        },
        String::new(),
    );
    let rec = browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut ui).unwrap();
    assert_eq!((rec.client_id.as_str(), rec.client_secret.as_ref().unwrap().expose()), ("dyn-client", "REALclientsecret"));
    assert!(!format!("{rec:?}").contains("REALclientsecret"), "masked in Debug");

    let opened = opened.lock().unwrap();
    let query = form_decode(opened[0].split_once('?').unwrap().1);
    let redirect = field(&query, "redirect_uri").unwrap();
    assert_eq!(field(&query, "client_id"), Some("dyn-client"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().map(|(head, _)| path(head)).collect::<Vec<_>>(), ["/register", "/token"]);
    assert!(seen[0].0.to_ascii_lowercase().contains("\r\ncontent-type: application/json\r\n"), "{}", seen[0].0);
    let sent: serde_json::Value = serde_json::from_slice(&seen[0].1).unwrap();
    assert_eq!(sent, browser::registration(redirect, Some("read")), "the listener's exact redirect");
    let f = form(&seen[1].1);
    assert_eq!(
        (field(&f, "client_id"), field(&f, "client_secret"), field(&f, "redirect_uri")),
        (Some("dyn-client"), Some("REALclientsecret"), Some(redirect))
    );
}

#[test]
fn a_refused_exchange_never_carries_the_code_verifier_or_client_secret_on() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = crate::broker::serve::tests::upstream_server(|head, body| match path(head) {
        "/register" => json(201, ISSUED),
        _ => {
            let f = form(body);
            let echo = ["code", "code_verifier", "client_secret"].map(|k| field(&f, k).unwrap_or_default().to_string()).join(" ");
            json(400, &format!(r#"{{"error":"invalid_grant","error_description":"{echo} is bad"}}"#))
        }
    });
    let (token_url, register_url) = registered_endpoints(port);
    let at = browser::Endpoints {
        client: browser::Client::Register(&register_url),
        authorize_url: "https://mcp.example.com/authorize",
        token_url: &token_url,
        scope: None,
        resource: None,
        metadata: None,
    };
    let mut ui = Browser(browser_opener(challenge), String::new());
    let err = format!("{:#}", browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut ui).err().unwrap());
    let seen = seen.lock().unwrap();
    let verifier = field(&form(&seen[1].1), "code_verifier").unwrap().to_string();
    assert!(err.contains("refused the code: invalid_grant (") && err.contains("is bad"), "{err}");
    assert!(!err.contains("the-code") && !err.contains(&verifier) && !err.contains("REALclientsecret"), "{err}");
}

#[test]
fn a_refused_registration_ends_the_login_before_the_browser() {
    for (status, issued, wants) in [
        (
            400,
            r#"{"error":"invalid_redirect_uri","error_description":"Redirect URI not allowed"}"#,
            "refused the client (400): invalid_redirect_uri (Redirect URI not allowed)",
        ),
        (500, r#"{"error":"server_error"}"#, "refused the client (500): server_error"),
        (500, "oops", "the registration endpoint answered 500"),
        (201, r#"{"client_secret":"sekrit"}"#, "issued no `client_id`"),
    ] {
        let (port, seen) = registering_provider(Arc::default(), status, issued);
        let (token_url, register_url) = registered_endpoints(port);
        let at = browser::Endpoints {
            client: browser::Client::Register(&register_url),
            authorize_url: "https://mcp.example.com/authorize",
            token_url: &token_url,
            scope: None,
            resource: None,
            metadata: None,
        };
        let mut ui = Seen { shown: String::new(), opened: Vec::new() };
        let err = format!("{:#}", browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut ui).err().unwrap());
        assert!(err.contains(&format!("registering devsandbox at {register_url}")) && err.contains(wants), "{err}");
        assert!(!err.contains("sekrit"), "{err}");
        assert!(ui.opened.is_empty() && ui.shown.is_empty(), "no browser");
        assert_eq!(seen.lock().unwrap().len(), 1, "no exchange");
    }
}

#[test]
fn browser_login_times_out_and_takes_a_denial() {
    let at = browser::Endpoints {
        client: browser::Client::Fixed("c"),
        authorize_url: "https://x/a",
        token_url: "https://x/t",
        scope: None,
        resource: None,
        metadata: None,
    };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let err = browser::login(&http(), &at, Duration::from_millis(200), &mut SystemClock::new(), &mut ui).err().unwrap();
    assert!(err.to_string().contains("no login callback within"), "{err}");

    struct Deny;
    impl Ui for Deny {
        fn show(&mut self, _: &str) {}
        fn open(&mut self, url: &str) {
            let query = form_decode(url.split_once('?').unwrap().1);
            let get = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
            let (redirect, state) = (get("redirect_uri"), get("state"));
            std::thread::spawn(move || {
                let authority = redirect.strip_prefix("http://").unwrap().split_once('/').unwrap().0.to_string();
                let mut tcp = TcpStream::connect(&authority).unwrap();
                write!(tcp, "GET /callback?error=access_denied&state={state} HTTP/1.1\r\nHost: {authority}\r\n\r\n").unwrap();
                let _ = tcp.read_to_end(&mut Vec::new());
            });
        }
    }
    let err = browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut Deny).err().unwrap();
    assert!(err.to_string().contains("denied at the provider: access_denied"), "{err}");
}

const RESOURCE: &str = "https://mcp.example.com/mcp";
const PRM: &str = "/.well-known/oauth-protected-resource/mcp";
const RFC8414: &str = "/.well-known/oauth-authorization-server";

fn base(head: &str) -> String {
    let host = head.split("\r\n").find_map(|l| l.strip_prefix("Host: ")).unwrap();
    format!("https://{host}")
}

fn resource_doc(issuer: &str) -> serde_json::Value {
    serde_json::json!({ "resource": RESOURCE, "authorization_servers": [issuer], "bearer_methods_supported": ["header"] })
}

fn server_doc(issuer: &str, base: &str) -> serde_json::Value {
    serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": "https://mcp.example.com/authorize",
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["plain", "S256"],
    })
}

type Docs = fn(&str, &str) -> Option<Vec<u8>>;

fn served(base: &str, path: &str) -> Option<Vec<u8>> {
    match path {
        PRM => Some(json(200, &resource_doc(base).to_string())),
        RFC8414 => Some(json(200, &server_doc(base, base).to_string())),
        _ => None,
    }
}

fn metadata_provider(
    challenge: Arc<Mutex<Option<String>>>,
    docs: impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> (u16, crate::broker::serve::tests::Seen) {
    crate::broker::serve::tests::upstream_server(move |head, body| {
        docs(&base(head), path(head)).unwrap_or_else(|| match path(head) {
            "/register" => json(201, ISSUED),
            _ => code_answer(&challenge, head, body),
        })
    })
}

fn checked_login(port: u16, metadata: &str, ui: &mut dyn Ui) -> Result<OAuthToken> {
    let (token_url, register_url) = registered_endpoints(port);
    let at = browser::Endpoints {
        client: browser::Client::Register(&register_url),
        authorize_url: "https://mcp.example.com/authorize",
        token_url: &token_url,
        scope: None,
        resource: Some(RESOURCE),
        metadata: Some(metadata),
    };
    browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), ui)
}

fn paths(seen: &crate::broker::serve::tests::Seen) -> Vec<String> {
    seen.lock().unwrap().iter().map(|(head, _)| path(head).to_string()).collect()
}

#[test]
fn a_browser_login_checks_its_pinned_endpoints_against_the_servers_metadata() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = metadata_provider(challenge.clone(), served);
    let mut ui = Browser(browser_opener(challenge), String::new());
    let rec = checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).unwrap();
    assert_eq!((rec.client_id.as_str(), rec.resource.as_deref()), ("dyn-client", Some(RESOURCE)));
    assert!(!ui.1.contains("warning"), "{}", ui.1);
    assert_eq!(paths(&seen), [PRM, RFC8414, "/register", "/token"], "checked before the registration");
    let seen = seen.lock().unwrap();
    assert!(seen[0].0.starts_with("GET ") && seen[0].0.contains("\r\nAccept: application/json\r\n"), "{}", seen[0].0);
}

const OPENID: &str = "/.well-known/openid-configuration";

fn edited(
    openid: bool,
    doc: &'static str,
    key: &'static str,
    value: serde_json::Value,
) -> impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static {
    move |base, path| {
        let (which, mut body) = match path {
            PRM => (PRM, resource_doc(base)),
            RFC8414 if openid => return Some(json(404, "{}")),
            RFC8414 => (RFC8414, server_doc(base, base)),
            OPENID if openid => (RFC8414, server_doc(base, base)),
            _ => return None,
        };
        if which == doc {
            let fields = body.as_object_mut().unwrap();
            match &value {
                serde_json::Value::Null => fields.remove(key),
                v => {
                    let host = base.strip_prefix("https://").unwrap();
                    fields.insert(key.into(), serde_json::from_str(&v.to_string().replace("{host}", host)).unwrap())
                }
            };
        }
        Some(json(200, &body.to_string()))
    }
}

fn refused_login(docs: impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static) -> (String, Vec<String>) {
    let (port, seen) = metadata_provider(Arc::default(), docs);
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let err = format!("{:#}", checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).err().unwrap());
    assert!(ui.opened.is_empty() && ui.shown.is_empty(), "no browser: {err}");
    let paths = paths(&seen);
    assert!(!paths.iter().any(|p| p == "/register" || p == "/token"), "{err}: {paths:?}");
    (err, paths)
}

#[test]
fn a_server_naming_other_endpoints_ends_the_login_before_the_browser() {
    use serde_json::{Value, json};
    for (openid, doc, key, value, wants) in [
        (
            false,
            RFC8414,
            "authorization_endpoint",
            json!("https://evil.example/authorize"),
            "`authorization_endpoint` is `https://evil.example/authorize` there, the claim pins `https://mcp.example.com/authorize`",
        ),
        (false, RFC8414, "token_endpoint", json!("https://evil.example/token"), "`token_endpoint` is `https://evil.example/token` there, the claim pins `https://127.0.0.1:"),
        (false, RFC8414, "registration_endpoint", Value::Null, "`registration_endpoint` is absent there, the claim pins `https://127.0.0.1:"),
        (false, RFC8414, "code_challenge_methods_supported", json!(["plain"]), "`code_challenge_methods_supported` lacks `S256`"),
        (false, RFC8414, "code_challenge_methods_supported", Value::Null, "`code_challenge_methods_supported` lacks `S256`"),
        (false, PRM, "resource", json!("https://mcp.example.com/other\n"), "`resource` is `https://mcp.example.com/other\\n` there, the claim pins `https://mcp.example.com/mcp`"),
        (true, RFC8414, "token_endpoint", json!("https://evil.example/token"), "`token_endpoint` is `https://evil.example/token` there"),
        (true, RFC8414, "code_challenge_methods_supported", json!(["plain"]), "`code_challenge_methods_supported` lacks `S256`"),
    ] {
        let (err, paths) = refused_login(edited(openid, doc, key, value));
        assert!(err.contains(wants), "{key}: {err}");
        assert!(err.contains("disagrees with this devsandbox's claim") && err.ends_with("out of date with the server: upgrade devsandbox"), "{err}");
        assert_eq!(paths.iter().any(|p| p == OPENID), openid, "{paths:?}");
    }

    let long = format!("https://mcp.example.com/{}", "a".repeat(500));
    let (err, _) = refused_login(edited(false, PRM, "resource", json!(long)));
    assert!(err.contains(&format!("`{}…` there", &long[..200])) && !err.contains(&long[..201]), "{err}");
}

#[test]
fn a_malformed_server_document_ends_the_login_without_asking_for_an_upgrade() {
    use serde_json::{Value, json};
    for (doc, key, value, wants) in [
        (RFC8414, "issuer", json!("https://evil.example"), "`issuer` is `https://evil.example`, `authorization_servers[0]` names `https://127.0.0.1:"),
        (RFC8414, "issuer", Value::Null, "`issuer` is absent"),
        (RFC8414, "token_endpoint", Value::Null, "`token_endpoint` is absent"),
        (RFC8414, "authorization_endpoint", json!(5), "`authorization_endpoint` isn't a string"),
        (RFC8414, "code_challenge_methods_supported", json!("S256"), "`code_challenge_methods_supported` isn't a list of strings"),
        (PRM, "resource", json!(5), "`resource` isn't a string"),
        (PRM, "authorization_servers", Value::Null, "`authorization_servers` is absent"),
        (PRM, "authorization_servers", json!([]), "`authorization_servers` is empty"),
    ] {
        let (err, _) = refused_login(edited(false, doc, key, value));
        assert!(err.contains(&format!("{PRM}) is malformed: {wants}")), "{key}: {err}");
        assert!(!err.contains("upgrade"), "{err}");
    }
}

#[test]
fn an_issuer_that_isnt_an_https_url_is_never_fetched() {
    use serde_json::json;
    for (issuer, wants) in [
        ("http://{host}", "isn't an https URL"),
        ("https://{host}/?tenant=1", "has a query or fragment"),
        ("https://{host}/a b", "holds whitespace or a control character"),
    ] {
        let (err, paths) = refused_login(edited(false, PRM, "authorization_servers", json!([issuer])));
        assert!(err.contains("is malformed: `authorization_servers[0]` `") && err.contains(wants), "{err}");
        assert_eq!(paths, [PRM], "nothing fetched for the issuer");
    }
}

#[test]
fn an_issuer_with_a_path_is_looked_up_by_path_insertion_then_openid_discovery() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = metadata_provider(challenge.clone(), |base, path| {
        let issuer = format!("{base}/tenant");
        match path {
            PRM => Some(json(200, &resource_doc(&issuer).to_string())),
            "/.well-known/oauth-authorization-server/tenant" => Some(json(404, "{}")),
            "/tenant/.well-known/openid-configuration" => Some(json(200, &server_doc(&issuer, base).to_string())),
            _ => None,
        }
    });
    let mut ui = Browser(browser_opener(challenge), String::new());
    checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).unwrap();
    assert!(!ui.1.contains("warning"), "{}", ui.1);
    let want = [PRM, "/.well-known/oauth-authorization-server/tenant", "/tenant/.well-known/openid-configuration", "/register", "/token"];
    assert_eq!(paths(&seen), want);
}

#[test]
fn an_issuers_scheme_is_matched_in_any_case() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = metadata_provider(challenge.clone(), |base, path| {
        let issuer = base.replace("https://", "HTTPS://");
        match path {
            PRM => Some(json(200, &resource_doc(&issuer).to_string())),
            RFC8414 => Some(json(200, &server_doc(&issuer, base).to_string())),
            _ => None,
        }
    });
    let mut ui = Browser(browser_opener(challenge), String::new());
    checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).unwrap();
    assert!(!ui.1.contains("warning"), "{}", ui.1);
    assert_eq!(paths(&seen), [PRM, RFC8414, "/register", "/token"]);
}

#[test]
fn an_openid_configuration_listing_no_pkce_methods_warns_and_the_login_goes_on() {
    let challenge = Arc::new(Mutex::new(None));
    let (port, seen) = metadata_provider(challenge.clone(), edited(true, RFC8414, "code_challenge_methods_supported", serde_json::Value::Null));
    let mut ui = Browser(browser_opener(challenge), String::new());
    checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).unwrap();
    assert!(
        ui.1.starts_with(
            "warning: the server's OpenID configuration lists no `code_challenge_methods_supported`, so PKCE `S256` is unconfirmed; \
             logging in with the claim's endpoints\n"
        ),
        "{}",
        ui.1
    );
    assert_eq!(paths(&seen), [PRM, RFC8414, OPENID, "/register", "/token"]);
}

#[test]
fn unreadable_metadata_warns_and_the_login_goes_on_with_the_pinned_endpoints() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let unread = [PRM, "/register", "/token"].as_slice();
    let after_rfc8414 = [PRM, RFC8414, "/register", "/token"].as_slice();
    let cases: [(Docs, &str, &[&str]); 7] = [
        (|_, p| (p == PRM).then(|| json(500, "{}")), "answered 500", unread),
        (|_, p| (p == PRM).then(|| json(200, "<html>sekrit</html>")), "/.well-known/oauth-protected-resource/mcp's reply isn't a JSON object", unread),
        (
            |_, p| (p == PRM).then(|| b"HTTP/1.1 302 Found\r\nLocation: https://elsewhere/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()),
            "answered 302",
            unread,
        ),
        (
            |b, p| if p == RFC8414 || p == OPENID { Some(json(404, "{}")) } else { served(b, p) },
            "/.well-known/openid-configuration answered 404",
            &[PRM, RFC8414, OPENID, "/register", "/token"],
        ),
        (|b, p| if p == RFC8414 { Some(json(403, "{}")) } else { served(b, p) }, "/.well-known/oauth-authorization-server answered 403", after_rfc8414),
        (|b, p| if p == RFC8414 { Some(json(500, "{}")) } else { served(b, p) }, "/.well-known/oauth-authorization-server answered 500", after_rfc8414),
        (|b, p| if p == RFC8414 { Some(json(200, "[1]")) } else { served(b, p) }, "/.well-known/oauth-authorization-server's reply isn't a JSON object", after_rfc8414),
    ];
    for (docs, wants, fetched) in cases {
        let challenge = Arc::new(Mutex::new(None));
        let (port, seen) = metadata_provider(challenge.clone(), docs);
        let mut ui = Browser(browser_opener(challenge), String::new());
        checked_login(port, &format!("https://127.0.0.1:{port}{PRM}"), &mut ui).unwrap();
        assert!(ui.1.starts_with("warning: cannot read the server's OAuth metadata, logging in with the claim's endpoints: "), "{}", ui.1);
        assert!(ui.1.contains(wants) && !ui.1.contains("sekrit"), "{wants}: {}", ui.1);
        assert_eq!(paths(&seen), fetched, "{wants}: no OpenID fallback but on a 404");
    }

    let challenge = Arc::new(Mutex::new(None));
    let (port, _) = metadata_provider(challenge.clone(), served);
    let mut ui = Browser(browser_opener(challenge), String::new());
    checked_login(port, &format!("https://127.0.0.1:{closed}{PRM}"), &mut ui).unwrap();
    let wants = format!("warning: cannot read the server's OAuth metadata, logging in with the claim's endpoints: cannot read https://127.0.0.1:{closed}{PRM}: ");
    assert!(ui.1.starts_with(&wants), "{}", ui.1);
}

#[test]
fn a_metadata_server_that_never_answers_warns_within_the_timeout() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let _held: Vec<_> = listener.incoming().collect();
    });
    let pinned = metadata::Pinned { resource: RESOURCE, authorize_url: "https://mcp.example.com/authorize", token_url: "https://x/token", register_url: None };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let started = std::time::Instant::now();
    metadata::check(&http(), &format!("https://127.0.0.1:{port}{PRM}"), &pinned, Duration::from_millis(300), &mut ui).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    let wants = format!("warning: cannot read the server's OAuth metadata, logging in with the claim's endpoints: cannot read https://127.0.0.1:{port}{PRM}: ");
    assert!(ui.shown.starts_with(&wants), "{}", ui.shown);
    assert_eq!(metadata::TIMEOUT, Duration::from_secs(10));
}

#[test]
fn the_lookup_urls_insert_the_issuers_path_or_say_whats_wrong() {
    use super::metadata::lookup_urls;
    let ok = |rfc8414: &str, openid: &str| Ok((rfc8414.to_string(), openid.to_string()));
    let root = ok("https://mcp.linear.app/.well-known/oauth-authorization-server", "https://mcp.linear.app/.well-known/openid-configuration");
    assert_eq!(lookup_urls("https://mcp.linear.app"), root);
    assert_eq!(lookup_urls("https://mcp.linear.app/"), root);
    assert_eq!(lookup_urls("HTTPS://mcp.linear.app"), root, "the scheme in any case");
    assert_eq!(
        lookup_urls("https://github.com/login/oauth"),
        ok("https://github.com/.well-known/oauth-authorization-server/login/oauth", "https://github.com/login/oauth/.well-known/openid-configuration")
    );
    assert_eq!(
        lookup_urls("https://auth.example:8443/t/"),
        ok("https://auth.example:8443/.well-known/oauth-authorization-server/t", "https://auth.example:8443/t/.well-known/openid-configuration")
    );
    for (issuer, why) in [
        ("http://mcp.linear.app", "isn't an https URL"),
        ("https:/x", "isn't an https URL"),
        ("https://x/?a=1", "has a query or fragment"),
        ("https://x/#f", "has a query or fragment"),
        ("https:///path", "has no host"),
        ("https://x/a b", "holds whitespace or a control character"),
        ("https://x/\u{1b}", "holds whitespace or a control character"),
    ] {
        assert_eq!(lookup_urls(issuer), Err(why), "{issuer}");
    }
}

#[test]
fn server_strings_are_escaped_then_cut_when_echoed() {
    use super::metadata::{MAX_ECHO, echo};
    assert_eq!(echo("a\nb"), "a\\nb");
    assert_eq!(echo(&"é".repeat(MAX_ECHO)), "é".repeat(MAX_ECHO));
    assert_eq!(echo(&"é".repeat(MAX_ECHO + 1)), format!("{}…", "é".repeat(MAX_ECHO)));
    assert_eq!(echo(&format!("{}\n", "a".repeat(MAX_ECHO - 1))), format!("{}\\…", "a".repeat(MAX_ECHO - 1)), "cut after escaping");
}

#[test]
fn the_metadata_documents_are_read_field_by_field() {
    use super::metadata::{Pinned, Problem, check_server, issuer};
    let map = |v: serde_json::Value| v.as_object().unwrap().clone();
    let doc = map(serde_json::json!({ "resource": RESOURCE, "authorization_servers": ["https://as.example", "https://other.example"] }));
    assert_eq!(issuer(&doc, RESOURCE), Ok("https://as.example".to_string()), "the first");
    fn differs<T>(what: &str) -> std::result::Result<T, Problem> {
        Err(Problem::Differs(what.to_string()))
    }
    fn malformed<T>(what: &str) -> std::result::Result<T, Problem> {
        Err(Problem::Malformed(what.to_string()))
    }
    assert_eq!(
        issuer(&doc, "https://mcp.example.com/x"),
        differs("`resource` is `https://mcp.example.com/mcp` there, the claim pins `https://mcp.example.com/x`")
    );
    assert_eq!(issuer(&map(serde_json::json!({ "authorization_servers": ["https://as.example"] })), RESOURCE), malformed("`resource` is absent"));
    let servers = |s: serde_json::Value| issuer(&map(serde_json::json!({ "resource": RESOURCE, "authorization_servers": s })), RESOURCE);
    assert_eq!(servers(serde_json::json!("https://as.example")), malformed("`authorization_servers` isn't a list"));
    assert_eq!(servers(serde_json::json!([1])), malformed("`authorization_servers[0]` isn't a string"));

    let server = map(server_doc("https://as.example", "https://as.example"));
    let pinned = |register_url| Pinned {
        resource: RESOURCE,
        authorize_url: "https://mcp.example.com/authorize",
        token_url: "https://as.example/token",
        register_url,
    };
    assert_eq!(check_server(&server, "https://as.example", &pinned(Some("https://as.example/register")), false), Ok(None));
    assert_eq!(
        check_server(&server, "https://as.example/", &pinned(None), false),
        malformed("`issuer` is `https://as.example`, `authorization_servers[0]` names `https://as.example/`")
    );
    assert_eq!(
        check_server(&server, "https://as.example", &pinned(Some("https://as.example/reg")), false),
        differs("`registration_endpoint` is `https://as.example/register` there, the claim pins `https://as.example/reg`")
    );
    let mut unregistered = server.clone();
    unregistered.remove("registration_endpoint");
    assert_eq!(check_server(&unregistered, "https://as.example", &pinned(None), false), Ok(None), "no registration, none checked");

    let mut unlisted = server.clone();
    unlisted.remove("code_challenge_methods_supported");
    let lacks = differs("`code_challenge_methods_supported` lacks `S256`, which the login sends");
    assert_eq!(check_server(&unlisted, "https://as.example", &pinned(None), false), lacks, "RFC 8414: no list is no PKCE");
    assert!(matches!(check_server(&unlisted, "https://as.example", &pinned(None), true), Ok(Some(w)) if w.contains("unconfirmed")), "OpenID: unknown");
    unlisted.insert("code_challenge_methods_supported".into(), serde_json::json!(["plain"]));
    assert_eq!(check_server(&unlisted, "https://as.example", &pinned(None), true), lacks, "an explicit list without it fails either way");
}

#[test]
fn a_browser_login_with_metadata_but_no_resource_is_refused() {
    let at = browser::Endpoints {
        client: browser::Client::Fixed("c"),
        authorize_url: "https://x/a",
        token_url: "https://x/t",
        scope: None,
        resource: None,
        metadata: Some("https://x/.well-known/oauth-protected-resource"),
    };
    let mut ui = Seen { shown: String::new(), opened: Vec::new() };
    let err = browser::login(&http(), &at, Duration::from_secs(20), &mut SystemClock::new(), &mut ui).err().unwrap();
    assert!(err.to_string().contains("`metadata` without `resource`"), "{err}");
    assert!(ui.opened.is_empty() && ui.shown.is_empty());
}
