//! Renewing an OAuth login's token behind the phantom
//! (docs/architecture/credentials/broker.md, *Renewal*): RFC 6749 §6's
//! `refresh_token` grant, ahead of expiry by [`MARGIN`] or after an upstream
//! 401, one refresh at a time per secret ([`Renewer`], by secret key).
//!
//! A refused refresh marks the secret broken in `credentials.toml`
//! (`home::Entry::broken`, or its profile's `for` table); a provider that
//! can't be reached marks nothing.
//!
//! [`RECENT`]: a 401 right after a refresh is about something else, so it
//! doesn't refresh again. [`MARGIN`] exceeds the upstream client's idle
//! timeout, so no token expires mid-call.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use super::{Http, OAuthError, Reply, TokenSet};
use crate::broker::redact::Secrets;
use crate::credentials::SecretKey;
use crate::credentials::home::{self, Broken};
use crate::credentials::store::{OAuthToken, Record, Secret, Store};

pub const MARGIN: u64 = 10 * 60;

pub const RECENT: u64 = 60;

pub fn due(t: &OAuthToken, now: u64) -> bool {
    t.expires_at.is_some_and(|at| now.saturating_add(MARGIN) >= at)
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant, reason = "one per refresh, returned and dropped: boxing buys nothing")]
pub enum Refreshed {
    Token(OAuthToken),
    Refused(String),
    Unavailable(String),
}

fn transient(e: &OAuthError) -> bool {
    matches!(e.code.as_str(), "temporarily_unavailable" | "server_error" | "slow_down")
}

pub fn refresh(http: &Http, t: &OAuthToken, now: u64) -> Refreshed {
    let Some(rt) = &t.refresh_token else {
        return Refreshed::Refused("no refresh token was issued".into());
    };
    let mut fields = vec![("grant_type", "refresh_token"), ("refresh_token", rt.expose()), ("client_id", t.client_id.as_str())];
    fields.extend(t.client_secret.as_ref().map(|s| ("client_secret", s.expose())));
    fields.extend(t.resource.as_deref().map(|r| ("resource", r)));
    let masked = |text: String| {
        let mut bytes = text.into_bytes();
        let secrets = [Some(&t.access_token), Some(rt), t.client_secret.as_ref()];
        Secrets::new(secrets.into_iter().flatten().map(|s| s.expose().as_bytes().to_vec())).mask(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    match http.token_encoded(&t.token_url, t.body, &fields) {
        Ok(Reply::Token(set)) => Refreshed::Token(renewed(t, set, now)),
        Ok(Reply::Error(e)) if transient(&e) => Refreshed::Unavailable(masked(format!("the token endpoint answered {e}"))),
        Ok(Reply::Error(e)) => Refreshed::Refused(masked(e.to_string())),
        Err(e) => Refreshed::Unavailable(masked(format!("{e:#}"))),
    }
}

pub fn renewed(old: &OAuthToken, set: TokenSet, now: u64) -> OAuthToken {
    let rotated = set.refresh_token.is_some();
    let scope = set.scope.clone().or_else(|| old.scope.clone());
    let mut new = set.into_record(&old.token_url, &old.client_id, now);
    if !rotated {
        new.refresh_token = old.refresh_token.clone();
        new.refresh_expires_at = old.refresh_expires_at;
    }
    new.scope = scope;
    new.client_secret = old.client_secret.clone();
    new.resource = old.resource.clone();
    new.body = old.body;
    new.id_claims = new.id_claims.or_else(|| old.id_claims.clone());
    new
}

#[derive(Debug, Clone)]
pub struct Fresh {
    pub token: Secret,
    pub renewable: bool,
    pub refreshed: bool,
    pub pasted: bool,
    pub ends: Option<u64>,
}

fn fresh(rec: &Record, refreshed: bool) -> Fresh {
    Fresh {
        token: rec.access_token().clone(),
        renewable: matches!(rec, Record::OAuth(t) if t.refresh_token.is_some()),
        refreshed,
        pasted: matches!(rec, Record::Static { .. }),
        ends: crate::credentials::tokens::ends_at(Some(rec), None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Missing,
    Store(String),
    Refused(String),
    Unavailable(String),
}

pub struct Renewer {
    data: PathBuf,
    flights: Mutex<HashMap<String, Arc<Mutex<Option<u64>>>>>,
}

impl Renewer {
    pub fn new(data: PathBuf) -> Renewer {
        Renewer { data, flights: Mutex::default() }
    }

    pub fn token(&self, name: &str, now: u64, refresh: &dyn Fn(&OAuthToken) -> Refreshed) -> Result<Fresh, Failure> {
        self.current(name, now, refresh).map(|(rec, refreshed)| fresh(&rec, refreshed))
    }

    pub fn current(&self, name: &str, now: u64, refresh: &dyn Fn(&OAuthToken) -> Refreshed) -> Result<(Record, bool), Failure> {
        match Store::in_data(&self.data).get(name) {
            Err(e) => Err(self.store_failure(name, &e, now)),
            Ok(None) => Err(Failure::Missing),
            Ok(Some(Record::OAuth(t))) if due(&t, now) && t.refresh_token.is_some() => {
                self.renew(name, now, refresh, None).and_then(|r| r.ok_or(Failure::Missing))
            }
            Ok(Some(r)) => Ok((r, false)),
        }
    }

    pub fn after_401(
        &self,
        name: &str,
        used: &Secret,
        now: u64,
        refresh: &dyn Fn(&OAuthToken) -> Refreshed,
    ) -> Result<Option<Fresh>, Failure> {
        Ok(self.renew(name, now, refresh, Some(used))?.map(|(rec, refreshed)| fresh(&rec, refreshed)))
    }

    fn renew(
        &self,
        name: &str,
        now: u64,
        refresh: &dyn Fn(&OAuthToken) -> Refreshed,
        after_401: Option<&Secret>,
    ) -> Result<Option<(Record, bool)>, Failure> {
        let flight = self.flight(name);
        let mut last = flight.lock().unwrap_or_else(PoisonError::into_inner);
        let recent = last.is_some_and(|at| now < at.saturating_add(RECENT));
        let out = Store::in_data(&self.data).renew(name, |rec| {
            let Some(rec) = rec else { return (None, Err(Failure::Missing)) };
            let keep = || (None, Ok(after_401.is_none().then(|| (rec.clone(), false))));
            let t = match rec {
                Record::OAuth(t) if t.refresh_token.is_some() => t,
                _ => return keep(),
            };
            let wanted = match after_401 {
                None => due(t, now),
                Some(used) if t.access_token != *used => return (None, Ok(Some((rec.clone(), false)))),
                Some(_) => !recent,
            };
            if !wanted {
                return keep();
            }
            match refresh(t) {
                Refreshed::Token(new) => {
                    let rec = Record::OAuth(new);
                    (Some(rec.clone()), Ok(Some((rec, true))))
                }
                Refreshed::Refused(why) => (None, Err(Failure::Refused(why))),
                Refreshed::Unavailable(why) => (None, Err(Failure::Unavailable(why))),
            }
        });
        match out {
            Err(e) => Err(self.store_failure(name, &e, now)),
            Ok(Ok(Some((rec, true)))) => {
                *last = Some(now);
                let _ = SecretKey::parse(name).and_then(|key| home::clear_broken(&home::path(&self.data), &key));
                Ok(Some((rec, true)))
            }
            Ok(Err(Failure::Refused(why))) => {
                self.mark_broken(name, format!("its refresh was refused: {why}"), now);
                Err(Failure::Refused(why))
            }
            Ok(other) => other,
        }
    }

    fn flight(&self, name: &str) -> Arc<Mutex<Option<u64>>> {
        let mut map = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        map.entry(name.to_string()).or_default().clone()
    }

    fn store_failure(&self, name: &str, e: &anyhow::Error, now: u64) -> Failure {
        let why = format!("{e:#}");
        self.mark_broken(name, format!("the credential store can't be used: {why}"), now);
        Failure::Store(why)
    }

    pub fn mark_broken(&self, name: &str, reason: String, now: u64) {
        let broken = Broken { at: crate::inbox::rfc3339(now), reason };
        let _ = SecretKey::parse(name).and_then(|key| home::mark_broken(&home::path(&self.data), &key, broken));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::credentials::claim::Body;
    use crate::credentials::home::{Entry, Home};
    use crate::credentials::oauth::parse_token_reply;
    use crate::credentials::oauth::tests::{GITHUB_TOKEN, UNIX, field, form, http, json, path};

    fn token(access: &str, refresh: Option<&str>, expires_at: Option<u64>, token_url: &str) -> OAuthToken {
        OAuthToken {
            access_token: Secret::new(access.into()),
            refresh_token: refresh.map(|r| Secret::new(r.into())),
            expires_at,
            refresh_expires_at: refresh.map(|_| UNIX + 1000),
            token_url: token_url.into(),
            client_id: "Iv1.c".into(),
            client_secret: None,
            scope: Some("repo".into()),
            resource: None,
            body: Body::Form,
            id_claims: None,
        }
    }

    #[test]
    fn the_margin_outlasts_a_call_the_upstream_client_waits_on() {
        assert!(MARGIN > crate::broker::upstream::Timeouts::default().idle.as_secs());
    }

    #[test]
    fn due_within_the_margin() {
        let t = token("a", Some("r"), Some(UNIX + MARGIN + 1), "https://x/t");
        assert!(!due(&t, UNIX));
        assert!(due(&t, UNIX + 1));
        assert!(due(&t, UNIX + MARGIN + 100), "expired");
        assert!(!due(&token("a", Some("r"), None, "https://x/t"), UNIX), "no lifetime given");
    }

    #[test]
    fn renewed_rotates_or_keeps_the_refresh_token() {
        let old = token("a", Some("ghr_old"), Some(UNIX), "https://x/t");
        let set = |body: &str| match parse_token_reply(200, Some("application/json"), body.as_bytes()).unwrap() {
            Reply::Token(t) => t,
            Reply::Error(_) => unreachable!(),
        };
        let new = renewed(&old, set(GITHUB_TOKEN), UNIX + 5);
        assert_eq!((new.access_token.expose(), new.refresh_token.as_ref().unwrap().expose()), ("ghu_live", "ghr_live"));
        assert_eq!((new.expires_at, new.refresh_expires_at), (Some(UNIX + 5 + 28800), Some(UNIX + 5 + 15897600)));
        assert_eq!((new.token_url.as_str(), new.client_id.as_str(), new.scope.as_deref()), ("https://x/t", "Iv1.c", Some("repo")));

        let new = renewed(&old, set(r#"{"access_token":"b","expires_in":60,"scope":"gist"}"#), UNIX);
        assert_eq!(new.refresh_token.as_ref().unwrap().expose(), "ghr_old");
        assert_eq!((new.refresh_expires_at, new.expires_at, new.scope.as_deref()), (old.refresh_expires_at, Some(UNIX + 60), Some("gist")));
    }

    #[test]
    fn renewed_takes_a_new_id_tokens_claims_never_the_token() {
        let set = |body: String| match parse_token_reply(200, Some("application/json"), body.as_bytes()).unwrap() {
            Reply::Token(t) => t,
            Reply::Error(_) => unreachable!(),
        };
        let id = crate::credentials::jwt::tests::token(serde_json::json!({ "email": "new@example.com" }), "REALidsig");
        let kept = crate::credentials::store::IdClaims { header: r#"{"alg":"RS256"}"#.into(), claims: r#"{"email":"old@example.com"}"#.into() };
        let old = OAuthToken { id_claims: Some(kept.clone()), body: Body::Json, ..token("a", Some("rt_old"), Some(UNIX), "https://x/t") };

        let new = renewed(&old, set(format!(r#"{{"access_token":"b","id_token":"{id}","refresh_token":"rt_new"}}"#)), UNIX);
        let claims = new.id_claims.as_ref().unwrap();
        assert!(claims.claims.contains("new@example.com") && !claims.claims.contains("REAL") && !claims.header.contains("REAL"), "{claims:?}");
        assert_eq!((new.refresh_token.as_ref().unwrap().expose(), new.body), ("rt_new", Body::Json), "rotated, in the record's encoding");
        let stored = toml::to_string(&new).unwrap();
        assert!(!stored.contains(&id) && !stored.contains("REALidsig"), "{stored}");

        let new = renewed(&old, set(r#"{"access_token":"b","id_token":"not-a-jwt"}"#.into()), UNIX);
        assert_eq!(new.id_claims, Some(kept.clone()), "an id token that isn't a JWT keeps the old claims");
        let new = renewed(&old, set(r#"{"access_token":"b"}"#.into()), UNIX);
        assert_eq!(new.id_claims, Some(kept));
    }

    fn provider() -> (u16, crate::broker::serve::tests::Seen) {
        crate::broker::serve::tests::upstream_server(|head, body| {
            let f = form(body);
            assert_eq!(path(head), "/token");
            assert_eq!((field(&f, "grant_type"), field(&f, "client_id")), (Some("refresh_token"), Some("Iv1.c")));
            match field(&f, "refresh_token") {
                Some("ghr_old") => json(200, GITHUB_TOKEN),
                Some("ghr_busy") => json(400, r#"{"error":"temporarily_unavailable"}"#),
                Some("ghr_500") => json(500, "{}"),
                _ => json(400, r#"{"error":"invalid_grant","error_description":"The refresh token is bad"}"#),
            }
        })
    }

    #[test]
    fn refresh_against_the_token_endpoint() {
        let (port, seen) = provider();
        let url = format!("https://127.0.0.1:{port}/token");
        let http = http();
        let Refreshed::Token(t) = refresh(&http, &token("ghu_old", Some("ghr_old"), Some(UNIX), &url), UNIX) else { panic!() };
        assert_eq!((t.access_token.expose(), t.refresh_token.unwrap().expose()), ("ghu_live", "ghr_live"));
        assert!(matches!(
            refresh(&http, &token("ghu_old", Some("ghr_dead"), None, &url), UNIX),
            Refreshed::Refused(why) if why == "invalid_grant (The refresh token is bad)"
        ));
        assert!(matches!(refresh(&http, &token("ghu_old", Some("ghr_busy"), None, &url), UNIX), Refreshed::Unavailable(_)));
        let Refreshed::Unavailable(why) = refresh(&http, &token("ghu_old", Some("ghr_500"), None, &url), UNIX) else { panic!() };
        assert!(why.contains("answered 500"), "{why}");
        assert_eq!(seen.lock().unwrap().len(), 4);

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let Refreshed::Unavailable(why) =
            refresh(&http, &token("ghu_old", Some("ghr_old"), None, &format!("https://127.0.0.1:{closed}/token")), UNIX)
        else {
            panic!()
        };
        assert!(why.contains("cannot reach"), "{why}");
        assert!(matches!(refresh(&http, &token("ghu_old", None, None, &url), UNIX), Refreshed::Refused(_)));
    }

    #[test]
    fn a_providers_error_never_carries_the_records_tokens_on() {
        let (port, _) = crate::broker::serve::tests::upstream_server(|_, body| {
            let f = form(body);
            let rt = field(&f, "refresh_token").unwrap_or_default().to_string();
            let secret = field(&f, "client_secret").unwrap_or_default();
            let code = if rt.ends_with("busy") { "temporarily_unavailable" } else { "invalid_grant" };
            json(400, &format!(r#"{{"error":"{code}","error_description":"{rt} for ghu_REALaccess is bad, see t={rt} {secret}"}}"#))
        });
        let url = format!("https://127.0.0.1:{port}/token");
        let http = http();
        for (rt, refused) in [("ghr_REALdead", true), ("ghr_REALbusy", false)] {
            let t = OAuthToken { client_secret: Some(Secret::new("REALclientsecret".into())), ..token("ghu_REALaccess", Some(rt), Some(UNIX), &url) };
            let why = match refresh(&http, &t, UNIX) {
                Refreshed::Refused(why) if refused => why,
                Refreshed::Unavailable(why) if !refused => why,
                other => panic!("{rt}: {other:?}"),
            };
            assert!(!why.contains("REAL") && why.contains("is bad"), "{why}");
        }
    }

    #[test]
    fn a_record_renews_in_its_encoding() {
        let (port, seen) = crate::broker::serve::tests::upstream_server(|_, _| json(200, GITHUB_TOKEN));
        let url = format!("https://127.0.0.1:{port}/token");
        let http = http();
        let mut t = token("a", Some("sk-ant-ort01-old"), Some(UNIX), &url);
        t.body = Body::Json;
        let Refreshed::Token(new) = refresh(&http, &t, UNIX) else { panic!() };
        assert_eq!(new.body, Body::Json, "kept for the next renewal");
        assert_eq!(new.resource, None);
        t.body = Body::Form;
        t.resource = Some("https://mcp.example.com/mcp".into());
        let Refreshed::Token(new) = refresh(&http, &t, UNIX) else { panic!() };
        assert_eq!((new.body, new.resource.as_deref()), (Body::Form, Some("https://mcp.example.com/mcp")));
        t.body = Body::Json;
        let Refreshed::Token(new) = refresh(&http, &t, UNIX) else { panic!() };
        assert_eq!((new.body, new.resource.as_deref()), (Body::Json, Some("https://mcp.example.com/mcp")));

        let seen = seen.lock().unwrap();
        let content_type = |head: &str| head.to_ascii_lowercase().lines().find_map(|l| l.strip_prefix("content-type: ").map(str::to_owned));
        assert_eq!(content_type(&seen[0].0).as_deref(), Some("application/json"));
        let sent: serde_json::Value = serde_json::from_slice(&seen[0].1).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"grant_type": "refresh_token", "refresh_token": "sk-ant-ort01-old", "client_id": "Iv1.c"})
        );
        assert_eq!(content_type(&seen[1].0).as_deref(), Some("application/x-www-form-urlencoded"));
        let f = form(&seen[1].1);
        assert_eq!(
            (field(&f, "grant_type"), field(&f, "refresh_token"), field(&f, "client_id"), field(&f, "resource")),
            (Some("refresh_token"), Some("sk-ant-ort01-old"), Some("Iv1.c"), Some("https://mcp.example.com/mcp"))
        );
        assert_eq!(content_type(&seen[2].0).as_deref(), Some("application/json"));
        let sent: serde_json::Value = serde_json::from_slice(&seen[2].1).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": "sk-ant-ort01-old",
                "client_id": "Iv1.c",
                "resource": "https://mcp.example.com/mcp"
            })
        );
    }

    #[test]
    fn a_registered_clients_secret_is_sent_and_kept() {
        let (port, seen) = crate::broker::serve::tests::upstream_server(|_, _| json(200, GITHUB_TOKEN));
        let url = format!("https://127.0.0.1:{port}/token");
        let t = OAuthToken { client_secret: Some(Secret::new("dyn-secret".into())), ..token("a", Some("r"), Some(UNIX), &url) };
        let Refreshed::Token(new) = refresh(&http(), &t, UNIX) else { panic!() };
        assert_eq!((new.client_id.as_str(), new.client_secret.as_ref().map(Secret::expose)), ("Iv1.c", Some("dyn-secret")));
        assert_eq!(new.access_token.expose(), "ghu_live");
        let f = form(&seen.lock().unwrap()[0].1);
        assert_eq!((field(&f, "client_id"), field(&f, "client_secret")), (Some("Iv1.c"), Some("dyn-secret")));

        let Refreshed::Token(new) = refresh(&http(), &token("a", Some("r"), Some(UNIX), &url), UNIX) else { panic!() };
        assert_eq!(new.client_secret, None);
        assert_eq!(field(&form(&seen.lock().unwrap()[1].1), "client_secret"), None, "none stored, none sent");
    }

    struct Rig {
        dir: PathBuf,
        renewer: Renewer,
    }

    impl Rig {
        fn new(tag: &str, rec: OAuthToken) -> Rig {
            let dir = std::env::temp_dir().join(format!("dsv-refresh-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let home = Home::from([("gh".to_string(), Entry::new("github", None))]);
            std::fs::write(home::path(&dir), home::serialize(&home).unwrap()).unwrap();
            Store::in_data(&dir).put("gh", &Record::OAuth(rec)).unwrap();
            Rig { renewer: Renewer::new(dir.clone()), dir }
        }

        fn stored(&self) -> OAuthToken {
            match Store::in_data(&self.dir).get("gh").unwrap() {
                Some(Record::OAuth(t)) => t,
                other => panic!("{other:?}"),
            }
        }

        fn broken(&self) -> Option<Broken> {
            home::load(&home::path(&self.dir)).unwrap()["gh"].broken.clone()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn counting(calls: &AtomicUsize) -> impl Fn(&OAuthToken) -> Refreshed + '_ {
        move |old| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let mut t = old.clone();
            t.access_token = Secret::new(format!("new-{n}"));
            t.refresh_token = Some(Secret::new(format!("ghr-{n}")));
            t.expires_at = Some(UNIX + 28800);
            Refreshed::Token(t)
        }
    }

    #[test]
    fn renewed_only_when_due_and_the_rotation_is_stored() {
        let (port, _) = provider();
        let url = format!("https://127.0.0.1:{port}/token");
        let rig = Rig::new("due", token("old", Some("ghr_old"), Some(UNIX + MARGIN + 10), &url));
        let http = http();
        let calls = AtomicUsize::new(0);
        let call = |t: &OAuthToken| {
            calls.fetch_add(1, Ordering::SeqCst);
            refresh(&http, t, UNIX + 20)
        };
        let f = rig.renewer.token("gh", UNIX, &call).unwrap();
        assert_eq!((f.token.expose(), f.renewable, f.refreshed, calls.load(Ordering::SeqCst)), ("old", true, false, 0));

        let f = rig.renewer.token("gh", UNIX + 20, &call).unwrap();
        assert_eq!((f.token.expose(), f.refreshed), ("ghu_live", true));
        let t = rig.stored();
        assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().unwrap().expose()), ("ghu_live", "ghr_live"));
        assert_eq!((t.expires_at, t.refresh_expires_at), (Some(UNIX + 20 + 28800), Some(UNIX + 20 + 15897600)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!rig.renewer.token("gh", UNIX + 30, &call).unwrap().refreshed);
        let (Record::OAuth(current), false) = rig.renewer.current("gh", UNIX + 30, &call).unwrap() else { panic!("the stored login") };
        assert_eq!((current.access_token.expose(), current.expires_at), ("ghu_live", Some(UNIX + 20 + 28800)), "the whole record");
        assert_eq!(rig.renewer.token("nope", UNIX, &call).unwrap_err(), Failure::Missing);
    }

    #[test]
    fn threads_share_one_refresh() {
        let rig = Rig::new("flight", token("old", Some("ghr_old"), Some(UNIX), "https://x/t"));
        let calls = AtomicUsize::new(0);
        let slow = |t: &OAuthToken| {
            std::thread::sleep(Duration::from_millis(100));
            counting(&calls)(t)
        };
        let barrier = Barrier::new(8);
        let tokens: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        rig.renewer.token("gh", UNIX, &slow).unwrap().token.expose().to_string()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(tokens.iter().all(|t| t == "new-0"), "{tokens:?}");
    }

    #[test]
    fn a_refused_refresh_marks_broken_and_an_unreachable_one_doesnt() {
        let rig = Rig::new("refused", token("old", Some("ghr_dead"), Some(UNIX), "https://x/t"));
        let down = |_: &OAuthToken| Refreshed::Unavailable("cannot reach https://x/t".into());
        assert!(matches!(rig.renewer.token("gh", UNIX, &down), Err(Failure::Unavailable(_))));
        assert_eq!(rig.broken(), None);

        let refused = |_: &OAuthToken| Refreshed::Refused("invalid_grant".into());
        assert_eq!(rig.renewer.token("gh", UNIX, &refused).unwrap_err(), Failure::Refused("invalid_grant".into()));
        let b = rig.broken().unwrap();
        assert_eq!((b.at.as_str(), b.reason.as_str()), ("2023-11-14T22:13:20Z", "its refresh was refused: invalid_grant"));
        assert_eq!(rig.stored().access_token.expose(), "old", "the store is left alone");
        rig.renewer.mark_broken("gh", "later".into(), UNIX + 1);
        assert_eq!(rig.broken(), Some(b));

        let calls = AtomicUsize::new(0);
        assert!(rig.renewer.token("gh", UNIX, &counting(&calls)).unwrap().refreshed);
        assert_eq!(rig.broken(), None, "a refresh that works clears it");
    }

    #[test]
    fn a_profile_secrets_marks_go_on_its_own_table() {
        let rig = Rig::new("profile", token("shared", Some("ghr_shared"), Some(UNIX + 28800), "https://x/t"));
        home::update(&home::path(&rig.dir), |h| {
            Ok(h.get_mut("gh").unwrap().for_.insert("personal".into(), home::ProfileSecret::default()))
        })
        .unwrap();
        Store::in_data(&rig.dir).put("gh@personal", &Record::OAuth(token("own", Some("ghr_dead"), Some(UNIX), "https://x/t"))).unwrap();
        let personal = || home::load(&home::path(&rig.dir)).unwrap()["gh"].for_["personal"].broken.clone();
        let refused = |_: &OAuthToken| Refreshed::Refused("invalid_grant".into());
        assert_eq!(rig.renewer.token("gh@personal", UNIX, &refused).unwrap_err(), Failure::Refused("invalid_grant".into()));
        assert_eq!(personal().map(|b| b.reason), Some("its refresh was refused: invalid_grant".into()));
        assert_eq!(rig.broken(), None, "the shared secret isn't marked");

        rig.renewer.mark_broken("gh", "shared".into(), UNIX);
        let calls = AtomicUsize::new(0);
        assert!(rig.renewer.token("gh@personal", UNIX, &counting(&calls)).unwrap().refreshed);
        assert_eq!(personal(), None, "a refresh that works clears its own mark");
        assert_eq!(rig.broken().map(|b| b.reason), Some("shared".into()), "and only its own");
        assert_eq!(rig.stored().access_token.expose(), "shared", "the shared record untouched");
    }

    #[test]
    fn an_unreadable_store_marks_broken() {
        use std::os::unix::fs::PermissionsExt;
        let rig = Rig::new("store", token("old", Some("r"), None, "https://x/t"));
        let store = Store::in_data(&rig.dir);
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let calls = AtomicUsize::new(0);
        let Err(Failure::Store(why)) = rig.renewer.token("gh", UNIX, &counting(&calls)) else { panic!() };
        assert!(why.contains("must be 0600"), "{why}");
        assert!(rig.broken().unwrap().reason.starts_with("the credential store can't be used: "));
    }

    #[test]
    fn a_401_renews_once_then_not_within_recent() {
        let rig = Rig::new("401", token("old", Some("r"), Some(UNIX + 28800), "https://x/t"));
        let calls = AtomicUsize::new(0);
        let call = counting(&calls);
        let old = Secret::new("old".into());
        let f = rig.renewer.after_401("gh", &old, UNIX, &call).unwrap().unwrap();
        assert_eq!((f.token.expose(), f.refreshed), ("new-0", true));
        let f = rig.renewer.after_401("gh", &old, UNIX + 1, &call).unwrap().unwrap();
        assert_eq!((f.token.expose(), f.refreshed), ("new-0", false));
        let new = Secret::new("new-0".into());
        assert!(rig.renewer.after_401("gh", &new, UNIX + RECENT - 1, &call).unwrap().is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(rig.renewer.after_401("gh", &new, UNIX + RECENT, &call).unwrap().unwrap().refreshed);

        let mut no_refresh = token("a", None, None, "https://x/t");
        no_refresh.refresh_expires_at = None;
        Store::in_data(&rig.dir).put("gh", &Record::OAuth(no_refresh)).unwrap();
        assert!(rig.renewer.after_401("gh", &Secret::new("a".into()), UNIX + 999, &call).unwrap().is_none());
    }
}
