use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::Duration;

use super::*;
use crate::credentials::home;
use crate::credentials::store::{OAuthToken, Record, Secret, Store};
use crate::serve::fleet::cred::tests::{key, peer};
use crate::serve::fleet::placements::PlacedClaim;

const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const PHANTOM: &str = "sk-ant-oat01-dsbx_placed";
const REFRESH: &str = "sk-ant-oat01-dsbx_placedrefresh";
const CLIENT: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dsv-cred-call-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn builtin(kind: &str, phantom: &str, minted: &[(&str, &str)]) -> PlacedClaim {
    let c = crate::credentials::builtin::by_kind(kind).unwrap();
    PlacedClaim {
        kind: c.kind.clone(),
        features: vec![format!("./{kind}")],
        builtin: true,
        native: false,
        version: c.version(),
        claim: c.canonical(),
        phantom: phantom.into(),
        minted: minted.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        agent_clients: Vec::new(),
    }
}

fn entry(id: &str, instance: &str, root: &Path, claims: Vec<PlacedClaim>) -> Entry {
    Entry {
        id: id.into(),
        machine: "box".into(),
        instance: instance.into(),
        sandbox: "web".into(),
        root: root.to_path_buf(),
        profile: Some("work".into()),
        moved: None,
        remotes: Default::default(),
        github: vec!["o/web".into()],
        claims,
        lfs: None,
        sent: None,
    }
}

fn box_key(name: &str) -> Option<PublicKey> {
    (name == "box").then(|| key(3))
}

struct Lap {
    dir: PathBuf,
    placements: PathBuf,
    id: String,
    pending: String,
}

impl Lap {
    fn new(tag: &str) -> Lap {
        let dir = scratch(tag);
        let placements = dir.join("placements.json");
        let (id, pending) = (placements::fresh_id().unwrap(), placements::fresh_id().unwrap());
        let root = dir.join("root");
        placements::update(&placements, |all| {
            placements::record(all, entry(&id, "web-2", &root, vec![builtin("anthropic", PHANTOM, &[])]));
            placements::record(all, entry(&pending, "", &root, vec![builtin("anthropic", "sk-ant-oat01-dsbx_pending", &[])]));
        })
        .unwrap();
        Lap { dir, placements, id, pending }
    }

    fn at(&self) -> Placer<'_> {
        Placer { placements: &self.placements, member: None }
    }

    fn entries(&self) -> Vec<Entry> {
        placements::load(&self.placements).unwrap()
    }
}

impl Drop for Lap {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn call_of(id: &str, upstream: &str) -> Request {
    CallFields { upstream: upstream.into() }.request(id)
}

#[test]
fn a_call_is_taken_only_from_the_placements_machine_once_settled_and_for_a_claims_upstream() {
    let lap = Lap::new("authorize");
    let why = |asking: PublicKey, req: &Request| call(&lap.at(), &asking, box_key, req).err().unwrap();
    let (placed, upstream) = call(&lap.at(), &key(3), box_key, &call_of(&lap.id, "platform.claude.com")).unwrap();
    assert_eq!(upstream, "platform.claude.com");
    assert_eq!((placed.caller().instance.as_str(), placed.caller().instance_id.as_str()), ("box/web-2", lap.id.as_str()));
    assert_eq!(why(key(4), &call_of(&lap.id, "platform.claude.com")), format!("`{}` isn't placed on the member asking", lap.id));
    assert_eq!(why(key(3), &call_of("P-0000000000ZZ", "platform.claude.com")), "this member placed no `P-0000000000ZZ`");
    assert_eq!(why(key(3), &call_of("nope", "platform.claude.com")), "bad placement id");
    assert_eq!(
        why(key(3), &call_of(&lap.pending, "platform.claude.com")),
        format!("`{}` isn't settled: its run hasn't named its instance yet", lap.pending)
    );
    for off in ["auth.openai.com", "evil.example", "api.anthropic.com.evil.example"] {
        assert_eq!(why(key(3), &call_of(&lap.id, off)), format!("`{off}` is no upstream of the claims `{}` keeps", lap.id));
    }
    let bare = Request { op: "call".into(), placement: lap.id.clone(), fields: Default::default() };
    assert_eq!(why(key(3), &bare), "bad call request: missing field `upstream`");
    for host in ["api.anthropic.com", "platform.claude.com", "claude.com", "claude.ai"] {
        assert!(claim_upstream(&lap.entries()[0], host), "{host}");
    }
}

#[test]
fn the_record_is_the_placements_claims_profile_fence_and_root_under_its_id() {
    let lap = Lap::new("record");
    let e = &lap.entries()[0];
    let r = record(e);
    assert_eq!((r.instance_id.as_str(), r.incarnation.as_deref(), r.sandbox.as_str()), (lap.id.as_str(), Some(lap.id.as_str()), "web"));
    assert_eq!((r.config_dir.as_deref(), r.profile.as_deref(), r.github_repos.as_slice()), (Some(e.root.as_path()), Some("work"), &["o/web".to_string()][..]));
    assert_eq!(r.placement, None, "served here, never relayed again");
    assert_eq!(r.placer_access, None, "the config here is read");
    let [c] = &r.claims[..] else { panic!("{:?}", r.claims) };
    assert_eq!((c.kind.as_str(), c.phantom.as_str(), c.builtin, c.state), ("anthropic", PHANTOM, true, None));
    assert_eq!(c.claim, crate::credentials::builtin::by_kind("anthropic").unwrap().canonical());
    assert_eq!(r.intercept, None, "no LFS listener");
    let r = record(&Entry { lfs: Some(29002), ..e.clone() });
    assert_eq!(r.intercept.and_then(|i| i.lfs), Some(29002), "the worker's LFS listener, its handles' port");
}

fn lfs_of(id: &str, port: u16) -> Request {
    LfsFields { port }.request(id)
}

#[test]
fn an_lfs_stream_is_taken_only_on_the_placements_listener_from_its_machine_once_settled() {
    let lap = Lap::new("lfs");
    placements::update(&lap.placements, |all| all.iter_mut().for_each(|e| e.lfs = Some(29002))).unwrap();
    let (placed, port) = lfs(&lap.at(), &key(3), box_key, &lfs_of(&lap.id, 29002)).unwrap();
    assert_eq!((placed.caller().instance.as_str(), placed.caller().instance_id.as_str(), port), ("box/web-2", lap.id.as_str(), 29002));
    let why = |asking: PublicKey, req: &Request| lfs(&lap.at(), &asking, box_key, req).err().unwrap();
    assert_eq!(why(key(3), &lfs_of(&lap.id, 29003)), format!("port 29003 is no LFS listener of `{}`", lap.id));
    assert_eq!(why(key(4), &lfs_of(&lap.id, 29002)), format!("`{}` isn't placed on the member asking", lap.id));
    assert!(why(key(3), &lfs_of(&lap.pending, 29002)).contains("isn't settled"));
    let bare = Request { op: "lfs".into(), placement: lap.id.clone(), fields: Default::default() };
    assert_eq!(why(key(3), &bare), "bad lfs request: missing field `port`");
    placements::update(&lap.placements, |all| all[0].lfs = None).unwrap();
    assert_eq!(why(key(3), &lfs_of(&lap.id, 29002)), format!("port 29002 is no LFS listener of `{}`", lap.id));
}

fn wait_of(id: &str, request: &str, timeout: Option<u64>) -> Request {
    WaitFields { id: request.into(), timeout }.request(id)
}

#[test]
fn a_wait_is_taken_for_a_request_id_from_the_placements_machine_once_settled() {
    let lap = Lap::new("wait-authorize");
    let r = "R-0123456789AB";
    let (id, wait) = wait(&lap.at(), &key(3), box_key, &wait_of(&lap.id, r, Some(7))).unwrap();
    assert_eq!(id, lap.id, "waited on under the placement id");
    assert_eq!((wait.op, wait.id.as_deref(), wait.timeout), (control::Op::AccessWait, Some(r), Some(7)));
    let why = |asking: PublicKey, req: &Request| super::wait(&lap.at(), &asking, box_key, req).err().unwrap();
    assert_eq!(why(key(3), &wait_of(&lap.id, "nope", None)), "bad request id `nope`");
    assert_eq!(why(key(4), &wait_of(&lap.id, r, None)), format!("`{}` isn't placed on the member asking", lap.id));
    assert!(why(key(3), &wait_of(&lap.pending, r, None)).contains("isn't settled"));
    assert_eq!(why(key(3), &wait_of("P-0000000000ZZ", r, None)), "this member placed no `P-0000000000ZZ`");
}

fn raised(asks: &Registry, instance_id: &str, scope: &str) -> String {
    let ask = asks::Ask {
        key: asks::AskKey { instance_id: instance_id.into(), credential: "gh".into(), scope: scope.into(), repo: None, presence: None },
        instance: "box/web-2".into(),
        sandbox: "web".into(),
        kind: "github".into(),
        method: "POST".into(),
        route: "/".into(),
        hold: Duration::ZERO,
        login: None,
    };
    let ticket = asks.ask(&ask).unwrap();
    let id = ticket.id().to_string();
    asks.wait(ticket);
    id
}

fn waited(lap: &Lap, broker: &Arc<Service>, req: Request) -> Result<String, cred::Answer> {
    let (p, m, b, sent) = (lap.placements.clone(), member_of(lap), Arc::clone(broker), req.clone());
    let log: fn(&str) = |_| {};
    let (origin, ours) = Stream::pair().unwrap();
    let t = std::thread::spawn(move || {
        cred::read_line(&mut &ours, "CRED request").unwrap();
        serve_wait(&Placer { placements: &p, member: Some(&m) }, Some(&b), &peer(Some(key(3))), key(3), sent, ours, log)
    });
    let answer = cred::request(&origin, &req).unwrap();
    let mut out = Vec::new();
    if answer.ok {
        relay_wait(&origin, "lap", &mut out);
    }
    drop(origin);
    t.join().unwrap();
    match answer.ok {
        true => Ok(String::from_utf8(out).unwrap()),
        false => Err(answer),
    }
}

fn placer_broker(lap: &Lap) -> Arc<Service> {
    Arc::new(Service::new(lap.dir.join("state.toml"), Err("none".into())).unwrap())
}

#[test]
fn a_relayed_wait_reads_the_placements_requests_answered_or_not() {
    let lap = Lap::new("wait");
    let broker = placer_broker(&lap);
    let asks = broker.asks();
    let (once, denied, open, other) = (raised(asks, &lap.id, "a"), raised(asks, &lap.id, "b"), raised(asks, &lap.id, "c"), raised(asks, "local-id", "a"));
    asks.answer(&once, asks::Answer::Once).unwrap();
    asks.answer(&other, asks::Answer::Once).unwrap();
    asks.decide(&denied, asks::Answer::Deny, None).unwrap();
    let wait = |request: &str| waited(&lap, &broker, wait_of(&lap.id, request, Some(0))).unwrap();
    assert_eq!(wait(&once), "status ok\nbody once\n");
    assert_eq!(wait(&denied), "status ok\nbody deny\n");
    assert_eq!(wait(&open), "status ok\nbody pending\n", "the timeout passed");
    assert_eq!(wait(&other), "status ok\nbody unknown\n", "a request of another instance on the placer");
    assert_eq!(wait("R-0123456789AB"), "status ok\nbody unknown\n");

    let (answering, answered) = (Arc::clone(asks), open.clone());
    let answer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        answering.decide(&answered, asks::Answer::Instance, None).unwrap();
    });
    assert_eq!(waited(&lap, &broker, wait_of(&lap.id, &open, Some(10))).unwrap(), "status ok\nbody instance\n", "held until answered");
    answer.join().unwrap();
}

#[test]
fn a_placements_waits_are_capped_and_past_the_cap_refused_retryable() {
    let lap = Lap::new("wait-cap");
    let broker = placer_broker(&lap);
    let request = raised(broker.asks(), &lap.id, "a");
    let held: Vec<_> = (0..MAX_WAITS_PER_PLACEMENT).map(|_| broker.wait_slot(&lap.id, MAX_WAITS_PER_PLACEMENT).unwrap()).collect();
    let refused = waited(&lap, &broker, wait_of(&lap.id, &request, Some(0))).unwrap_err();
    assert_eq!(refused, cred::Answer::retryable(format!("`{}` already has 8 waits held here: wait again once one ends", lap.id)));
    assert!(broker.wait_slot("P-0000000000ZZ", MAX_WAITS_PER_PLACEMENT).is_some(), "per placement");
    drop(held);
    assert_eq!(waited(&lap, &broker, wait_of(&lap.id, &request, Some(0))).unwrap(), "status ok\nbody pending\n");
}

#[test]
fn a_relayed_waits_pings_pass_and_a_cut_or_a_bad_answer_is_no_host() {
    let relayed = |bytes: &'static [u8]| {
        let (origin, placer) = Stream::pair().unwrap();
        (&placer).write_all(bytes).unwrap();
        drop(placer);
        let mut out = Vec::new();
        relay_wait(&origin, "lap", &mut out);
        String::from_utf8(out).unwrap()
    };
    let ping = format!("{}\n", control::FOLLOW_PING_LINE);
    assert_eq!(relayed(b"{\"kind\":\"ping\"}\n{\"kind\":\"ping\"}\nstatus ok\nbody once\n"), format!("{ping}{ping}status ok\nbody once\n"));
    let cut = relayed(b"{\"kind\":\"ping\"}\n");
    assert_eq!(cut, format!("{ping}status no-host\nbody the member `lap`, which placed this sandbox, cut the wait: the stream ended before its response\n"));
    let bad = relayed(b"status maybe\nbody x\n");
    assert!(bad.starts_with("status no-host\nbody the member `lap`, which placed this sandbox, cut the wait: a bad response: "), "{bad}");
}

#[test]
fn a_wait_before_the_broker_is_up_is_a_retryable_refusal() {
    let lap = Lap::new("wait-early");
    let log: fn(&str) = |_| {};
    let (p, req) = (lap.placements.clone(), wait_of(&lap.id, "R-0123456789AB", None));
    let sent = req.clone();
    let answer = served(move |s| serve_wait(&Placer { placements: &p, member: None }, None, &peer(Some(key(3))), key(3), sent, s, log), &req);
    assert_eq!(answer, cred::Answer::retryable(NO_BROKER));
}

#[test]
fn placed_records_every_settled_placement_and_mints_on_its_own_claim_only() {
    let lap = Lap::new("mint");
    let e = lap.entries()[0].clone();
    let placed = Placed::new(&lap.placements, &e);
    let keys: Vec<(String, String)> = placed.records().unwrap().into_iter().map(|(k, i)| (k, i.instance_id)).collect();
    assert_eq!(keys, [("box/web-2".to_string(), lap.id.clone())], "the pending one isn't served");
    placed.mint("anthropic", PHANTOM, &[("refresh_token", REFRESH)]).unwrap();
    assert_eq!(lap.entries()[0].claims[0].minted, BTreeMap::from([("refresh_token".to_string(), REFRESH.to_string())]));
    assert!(lap.entries()[1].claims[0].minted.is_empty());
    let e = format!("{:#}", placed.mint("anthropic", "sk-ant-oat01-dsbx_other", &[("refresh_token", "x")]).unwrap_err());
    assert_eq!(e, format!("placement `{}` no longer holds this `anthropic` claim", lap.id));
}

#[test]
fn placed_remembers_an_agent_client_on_its_own_claim_only_and_the_record_carries_it() {
    const CIMD: &str = "https://chatgpt.com/oauth/codex/client.json";
    let lap = Lap::new("remember");
    let e = lap.entries()[0].clone();
    let placed = Placed::new(&lap.placements, &e);
    placed.remember_client("anthropic", PHANTOM, CIMD).unwrap();
    placed.remember_client("anthropic", PHANTOM, CIMD).unwrap();
    let entries = lap.entries();
    assert_eq!(entries[0].claims[0].agent_clients, [CIMD], "once, in placements.json");
    assert!(entries[0].claims[0].minted.is_empty(), "never a minted phantom");
    assert!(entries[1].claims[0].agent_clients.is_empty(), "another placement's claim untouched");
    let records = placed.records().unwrap();
    assert_eq!(records[0].1.claims[0].agent_clients, [CIMD], "the placer's policy reads it from the record");
    let e = format!("{:#}", placed.remember_client("anthropic", "sk-ant-oat01-dsbx_other", CIMD).unwrap_err());
    assert_eq!(e, format!("placement `{}` no longer holds this `anthropic` claim", lap.id));
}

fn authorize_url() -> String {
    format!(
        "https://claude.ai/oauth/authorize?code=true&client_id={CLIENT}&response_type=code\
         &redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&code_challenge={CHALLENGE}&code_challenge_method=S256&state=s"
    )
}

fn open_of(id: &str, url: &str) -> Request {
    OpenFields { url: url.into() }.request(id)
}

#[test]
fn an_open_records_the_flow_under_the_placement_and_answers_the_rewritten_url() {
    let lap = Lap::new("open");
    let logins = Logins::new();
    let log: fn(&str) = |_| {};
    let opened = open(&lap.at(), &key(3), box_key, &open_of(&lap.id, &authorize_url()), &logins, log).unwrap();
    assert!(opened.starts_with("https://claude.ai/oauth/authorize?code=true&"), "{opened}");
    assert!(opened.contains("&redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback&"), "{opened}");
    assert!(!opened.contains(CHALLENGE), "the placer's challenge: {opened}");
    assert_eq!(logins.take("box/web-2", "anthropic", CHALLENGE), None);
    assert!(logins.take(&lap.id, "anthropic", CHALLENGE).is_some(), "recorded under the placement's id");

    let refuse = |asking: PublicKey, id: &str, url: &str| open(&lap.at(), &asking, box_key, &open_of(id, url), &logins, log).unwrap_err();
    assert_eq!(refuse(key(4), &lap.id, &authorize_url()), format!("`{}` isn't placed on the member asking", lap.id));
    assert!(refuse(key(3), &lap.pending, &authorize_url()).contains("isn't settled"));
    assert_eq!(refuse(key(3), &lap.id, "https://claude.ai/\n"), "not a URL an instance opens");
    let off = format!("no authorize endpoint of the claims `{}` keeps takes this URL", lap.id);
    for url in ["https://claude.ai/new", "https://auth.openai.com/oauth/authorize"] {
        assert_eq!(refuse(key(3), &lap.id, url), off, "{url}: never answered as is");
    }
    let doubt = refuse(key(3), &lap.id, "https://claude.ai/oauth/authorize?client_id=x");
    assert!(doubt.starts_with("an authorize URL for `anthropic`"), "{doubt}");
    assert_eq!(logins.take(&lap.id, "anthropic", CHALLENGE), None, "nothing more recorded");

    placements::update(&lap.placements, |all| all[0].claims = vec![builtin("chatgpt", "dsbx_chatgpt_x", &[])]).unwrap();
    let why = refuse(key(3), &lap.id, "https://auth.openai.com/oauth/authorize");
    assert_eq!(why, "`chatgpt`'s browser login can't be brokered from a sandbox: log in with `codex login --device-auth`");
}

fn served(handler: impl FnOnce(Stream) + Send + 'static, req: &Request) -> cred::Answer {
    let (origin, ours) = Stream::pair().unwrap();
    let t = std::thread::spawn(move || handler(ours));
    let answer = cred::request(&origin, req).unwrap();
    drop(origin);
    t.join().unwrap();
    answer
}

fn member_of(lap: &Lap) -> PathBuf {
    use crate::serve::fleet::identity::SigningKey;
    use crate::serve::fleet::membership_api::test_support::{fleet, write};
    let member = lap.dir.join("member.toml");
    write(&member, &fleet("lap", &SigningKey::from_seed([2; 32]), "lap", &[("box", key(3))]));
    member
}

#[test]
fn a_call_for_another_upstream_or_from_another_member_is_refused_through_the_membership_log() {
    let lap = Lap::new("serve");
    let member = member_of(&lap);
    let log: fn(&str) = |_| {};
    let broker = Arc::new(Service::new(lap.dir.join("state.toml"), Err("none".into())).unwrap());
    let ask = |asking: PublicKey, req: Request| {
        let (p, m, b, sent) = (lap.placements.clone(), member.clone(), Arc::clone(&broker), req.clone());
        served(
            move |s| serve_call(&Placer { placements: &p, member: Some(&m) }, Some(&b), &peer(Some(asking)), asking, sent, s, log),
            &req,
        )
    };
    let id = &lap.id;
    assert_eq!(ask(key(3), call_of(id, "evil.example")), cred::Answer::refused(format!("`evil.example` is no upstream of the claims `{id}` keeps")));
    assert_eq!(ask(key(4), call_of(id, "platform.claude.com")), cred::Answer::refused(format!("`{id}` isn't placed on the member asking")));
    assert!(!ask(key(3), call_of(&lap.pending, "platform.claude.com")).retry, "only a broker not up is retryable");
}

#[test]
fn a_call_or_an_open_before_the_broker_is_up_is_a_retryable_refusal() {
    let lap = Lap::new("serve-early");
    let member = member_of(&lap);
    let log: fn(&str) = |_| {};
    let (p, m) = (lap.placements.clone(), member.clone());
    let req = call_of(&lap.id, "platform.claude.com");
    let sent = req.clone();
    let answer = served(move |s| serve_call(&Placer { placements: &p, member: Some(&m) }, None, &peer(Some(key(3))), key(3), sent, s, log), &req);
    assert_eq!(answer, cred::Answer::retryable(NO_BROKER));
    let (p, m) = (lap.placements.clone(), member);
    let req = open_of(&lap.id, &authorize_url());
    let sent = req.clone();
    let answer = served(move |s| serve_open(&Placer { placements: &p, member: Some(&m) }, None, &peer(Some(key(3))), key(3), sent, s, log), &req);
    assert_eq!(answer, cred::Answer::retryable(NO_BROKER));
}

#[test]
fn the_worker_cant_relay_or_open_without_its_placer() {
    let d = scratch("worker");
    let data = d.join("data");
    let lap = Lap::new("worker-lap");
    let mut inst = record(&lap.entries()[0]);
    inst.placement = Some(lap.id.clone());
    let own = d.join("own");
    std::fs::create_dir_all(&own).unwrap();
    inst.config_dir = Some(own);
    let relayed = relay(data.clone(), d.join("sockets"));
    let unreachable = |inst: &Instance| match relayed(inst, To::Call("platform.claude.com")) {
        Err(Unrelayed::Unreachable(why)) => why,
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("relayed"),
    };
    assert_eq!(unreachable(&inst), "its config isn't in the fleet root of the member that placed it");
    let cfg = data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    inst.config_dir = Some(cfg);
    assert!(unreachable(&inst).starts_with("cannot reach the member `lap`"), "{}", unreachable(&inst));
    let e = open_on_placer(&data, &d.join("sockets"), &inst, &authorize_url()).unwrap_err();
    assert!(e.starts_with("cannot reach the member `lap`"), "{e}");

    let sockets = d.join("sockets");
    std::fs::create_dir_all(&sockets).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(crate::serve::endpoint::fleet_socket(&sockets, "lap")).unwrap();
    std::thread::spawn(move || {
        for (stream, answer) in listener.incoming().zip([cred::Answer::retryable(NO_BROKER), cred::Answer::refused("no")]) {
            let mut stream = stream.unwrap();
            let mut channel = [0u8; 1];
            stream.read_exact(&mut channel).unwrap();
            cred::read_line(&mut stream, "CRED request").unwrap();
            cred::refused_with(stream, &answer);
        }
    });
    assert_eq!(unreachable(&inst), format!("the member `lap`: {NO_BROKER}"), "a broker not up yet: retried as a placer down");
    match relayed(&inst, To::Call("platform.claude.com")) {
        Err(Unrelayed::Refused(why)) => assert_eq!(why, "no"),
        other => panic!("{:?}", other.err()),
    }
    inst.placement = None;
    assert_eq!(unreachable(&inst), "the instance carries no placement id");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_wait_whose_placer_cant_be_reached_or_refuses_is_no_host_or_denied() {
    let d = scratch("worker-wait");
    let (data, sockets) = (d.join("data"), d.join("sockets"));
    let lap = Lap::new("worker-wait-lap");
    let cfg = data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let inst = Instance { placement: Some(lap.id.clone()), config_dir: Some(cfg), ..record(&lap.entries()[0]) };
    let wait_as = |inst: &Instance, req: &str| {
        let mut out = Vec::new();
        wait_on_placer(&data, &sockets, inst, &control::decode_request(req).unwrap(), &mut out);
        control::decode_response(&String::from_utf8(out).unwrap()).unwrap()
    };
    let wait = |req: &str| wait_as(&inst, req);
    std::fs::create_dir_all(d.join("own")).unwrap();
    let unplaced = Instance { config_dir: Some(d.join("own")), ..inst.clone() };
    let r = wait_as(&unplaced, "op access-wait\nid R-0123456789AB\n");
    assert_eq!(
        (r.status, r.body.as_str()),
        (Status::Failed, "its config isn't in the fleet root of the member that placed it"),
        "no placer to retry against: failed, not no-host"
    );
    assert_eq!(wait_as(&Instance { placement: None, ..inst.clone() }, "op access-wait\nid R-0123456789AB\n").status, Status::Failed);
    let r = wait("op access-wait\nid R-0123456789AB\n");
    assert_eq!(r.status, Status::NoHost, "{r:?}");
    assert!(r.body.starts_with("the member `lap`, which placed this sandbox, can't be reached: cannot reach the member `lap`"), "{r:?}");
    let r = wait("op access-wait\nid nope\n");
    assert_eq!((r.status, r.body.as_str()), (Status::Usage, "bad request id `nope`"), "checked before the placer is asked");

    std::fs::create_dir_all(&sockets).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(crate::serve::endpoint::fleet_socket(&sockets, "lap")).unwrap();
    let seen: Arc<Mutex<Vec<Request>>> = Arc::default();
    let into = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (stream, answer) in listener.incoming().zip([cred::Answer::retryable(NO_BROKER), cred::Answer::refused("no")]) {
            let mut stream = stream.unwrap();
            let mut channel = [0u8; 1];
            stream.read_exact(&mut channel).unwrap();
            into.lock().unwrap().push(Request::parse(&cred::read_line(&mut stream, "CRED request").unwrap()).unwrap());
            cred::refused_with(stream, &answer);
        }
    });
    let r = wait("op access-wait\nid R-0123456789AB\ntimeout 900\n");
    assert_eq!((r.status, r.body), (Status::NoHost, format!("the member `lap`, which placed this sandbox, can't be reached: {NO_BROKER}")));
    let r = wait("op access-wait\nid R-0123456789AB\n");
    assert_eq!((r.status, r.body.as_str()), (Status::Denied, "the member `lap`, which placed this sandbox, refused the wait: no"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], wait_of(&lap.id, "R-0123456789AB", Some(control::MAX_WAIT)), "the placement id, the timeout capped");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_placed_access_wait_crosses_a_real_link_to_the_placers_asks() {
    use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
    let slot: Arc<Mutex<Option<Arc<Service>>>> = Arc::default();
    let into = Arc::clone(&slot);
    let pair = Pair::build(
        "cred-call-access-wait",
        Vec::new(),
        |_| {},
        move |l| {
            let service = Arc::new(Service::new(l.state.clone().unwrap(), Err("no upstream in this test".into())).unwrap());
            *into.lock().unwrap() = Some(Arc::clone(&service));
            l.broker = Some(service);
        },
        |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        },
    );
    let broker = slot.lock().unwrap().clone().unwrap();
    pair.wait_box("box connected", connected);
    let lap = crate::serve::endpoint::fleet_socket(&pair.k_dir, "lap");
    wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());

    let l_data = pair.base.join("l-data");
    let root = pair.base.join("l-root");
    let id = placements::fresh_id().unwrap();
    let placed = entry(&id, "web-2", &root, vec![builtin("anthropic", PHANTOM, &[])]);
    placements::update(&l_data.join("placements.json"), |all| placements::record(all, placed.clone())).unwrap();
    let request = raised(broker.asks(), &id, "pr.write");
    let local = raised(broker.asks(), "id-w", "pr.write");

    let k_data = pair.base.join("k-data");
    let cfg = k_data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let inst = Instance { placement: Some(id.clone()), config_dir: Some(cfg), ..record(&placed) };
    let wait = |request: &str| {
        let mut out = Vec::new();
        let req = control::decode_request(&format!("op access-wait\nid {request}\ntimeout 10\n")).unwrap();
        wait_on_placer(&k_data, &pair.k_dir, &inst, &req, &mut out);
        String::from_utf8(out).unwrap()
    };
    let (answering, answered) = (Arc::clone(&broker), request.clone());
    let answer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        answering.asks().decide(&answered, asks::Answer::Once, None).unwrap();
    });
    assert_eq!(wait(&request), "status ok\nbody once\n", "held on the placer until answered there");
    answer.join().unwrap();
    assert_eq!(wait(&local), "status ok\nbody unknown\n", "the placer's own instance's request isn't the placement's");
    pair.finish();
}

#[test]
fn a_relayed_refresh_and_an_authorize_open_cross_a_real_link_to_the_placer() {
    use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
    let slot: Arc<Mutex<Option<Arc<Service>>>> = Arc::default();
    let into = Arc::clone(&slot);
    let pair = Pair::build(
        "cred-call-link",
        Vec::new(),
        |_| {},
        move |l| {
            let service = Arc::new(Service::new(l.state.clone().unwrap(), Err("no upstream in this test".into())).unwrap());
            *into.lock().unwrap() = Some(Arc::clone(&service));
            l.broker = Some(service);
        },
        |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        },
    );
    let broker = slot.lock().unwrap().clone().unwrap();
    pair.wait_box("box connected", connected);
    let lap = crate::serve::endpoint::fleet_socket(&pair.k_dir, "lap");
    wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());

    let l_data = pair.base.join("l-data");
    let root = pair.base.join("l-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n").unwrap();
    let id = placements::fresh_id().unwrap();
    let placed = Entry { profile: None, ..entry(&id, "web-2", &root, vec![builtin("anthropic", PHANTOM, &[("refresh_token", REFRESH)])]) };
    placements::update(&l_data.join("placements.json"), |all| placements::record(all, placed.clone())).unwrap();
    let home = home::Home::from([("claude".to_string(), home::Entry::new("anthropic", None))]);
    std::fs::write(home::path(&l_data), home::serialize(&home).unwrap()).unwrap();
    let login = OAuthToken {
        access_token: Secret::new("sk-ant-oat01-REALaccess".into()),
        refresh_token: Some(Secret::new("sk-ant-ort01-REALrefresh".into())),
        expires_at: Some(crate::state::Instance::now() + 28800),
        refresh_expires_at: None,
        token_url: "https://platform.claude.com/v1/oauth/token".into(),
        client_id: CLIENT.into(),
        client_secret: None,
        scope: Some("user:inference".into()),
        resource: None,
        body: crate::credentials::claim::Body::Json,
        id_claims: None,
    };
    Store::in_data(&l_data).put("claude", &Record::OAuth(login)).unwrap();

    let k_data = pair.base.join("k-data");
    let cfg = k_data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let inst = Instance { placement: Some(id.clone()), config_dir: Some(cfg), ..record(&placed) };
    let body = serde_json::json!({"grant_type": "refresh_token", "refresh_token": REFRESH, "client_id": CLIENT}).to_string();
    let request = format!(
        "POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let relayed = relay(k_data.clone(), pair.k_dir.clone());
    let stream = relayed(&inst, To::Call("platform.claude.com")).unwrap_or_else(|e| panic!("{e:?}"));
    (&stream).write_all(request.as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut answer = String::new();
    (&stream).read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert!(!answer.contains("REAL"), "{answer}");
    let tokens: Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!((tokens["access_token"].as_str(), tokens["refresh_token"].as_str()), (Some(PHANTOM), Some(REFRESH)), "{tokens}");
    let logged = std::fs::read_to_string(l_data.join("access.log")).unwrap();
    assert!(logged.contains("\"instance\":\"box/web-2\"") && logged.contains(&format!("\"instance_id\":\"{id}\"")), "{logged}");

    let other = Instance { placement: Some("P-0000000000ZZ".into()), ..inst.clone() };
    match relayed(&other, To::Call("platform.claude.com")) {
        Err(Unrelayed::Refused(why)) => assert_eq!(why, "this member placed no `P-0000000000ZZ`"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("relayed"),
    }

    let opened = open_on_placer(&k_data, &pair.k_dir, &inst, &authorize_url()).unwrap();
    assert!(opened.contains("redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback"), "{opened}");
    assert!(broker.logins().take(&id, "anthropic", CHALLENGE).is_some(), "the flow is the placer's");
    pair.finish();
}

fn test_upstream() -> crate::broker::upstream::Upstream {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let ca = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(ca).unwrap()).unwrap();
    let timeouts = crate::broker::upstream::Timeouts { connect: Duration::from_secs(5), idle: Duration::from_secs(10) };
    crate::broker::upstream::Upstream::new(roots, None, timeouts).unwrap()
}

#[test]
fn a_credentialed_call_crosses_a_real_link_and_is_injected_on_the_placer() {
    use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
    let (port, seen) = crate::broker::serve::tests::upstream_server(|head, _| {
        let auth = head.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("").to_string();
        let body = format!("{{\"you sent\":\"{auth}\"}}");
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    });
    let pair = Pair::build(
        "cred-call-inject",
        Vec::new(),
        |_| {},
        move |l| {
            let service = Service::new(l.state.clone().unwrap(), Ok(test_upstream())).unwrap();
            l.broker = Some(Arc::new(service.with_private_host("api.anthropic.com", &format!("localhost:{port}"))));
        },
        |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        },
    );
    pair.wait_box("box connected", connected);
    let lap = crate::serve::endpoint::fleet_socket(&pair.k_dir, "lap");
    wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());

    let l_data = pair.base.join("l-data");
    let root = pair.base.join("l-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n").unwrap();
    let id = placements::fresh_id().unwrap();
    let placed = Entry { profile: None, ..entry(&id, "web-2", &root, vec![builtin("anthropic", PHANTOM, &[])]) };
    placements::update(&l_data.join("placements.json"), |all| placements::record(all, placed.clone())).unwrap();
    let home = home::Home::from([("claude".to_string(), home::Entry::new("anthropic", None))]);
    std::fs::write(home::path(&l_data), home::serialize(&home).unwrap()).unwrap();
    Store::in_data(&l_data).put("claude", &Record::token(Secret::new("sk-ant-oat01-REALtoken".into()))).unwrap();

    let k_data = pair.base.join("k-data");
    let cfg = k_data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let inst = Instance { placement: Some(id.clone()), config_dir: Some(cfg), ..record(&placed) };
    let stream = relay(k_data, pair.k_dir.clone())(&inst, To::Call("api.anthropic.com")).unwrap_or_else(|e| panic!("{e:?}"));
    let request = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: api.anthropic.com\r\nAuthorization: Bearer {PHANTOM}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    (&stream).write_all(request.as_bytes()).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut answer = String::new();
    (&stream).read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert!(!answer.contains("REAL"), "masked on the placer: {answer}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.contains("\r\nAuthorization: Bearer sk-ant-oat01-REALtoken\r\n"), "{}", seen[0].0);
        assert_eq!(seen[0].1, b"{}");
    }
    let logged = std::fs::read_to_string(l_data.join("access.log")).unwrap();
    assert!(logged.contains("\"instance\":\"box/web-2\"") && logged.contains("\"verdict\":\"allow\""), "{logged}");
    pair.finish();
}

#[test]
fn a_placed_websocket_session_crosses_a_real_link_both_ways_after_its_101() {
    use crate::broker::serve::tests::{WS_PATH, Ws, handshake, read_head_from, ws_upstream};
    use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
    const CODEX: &str = "dsbx_chatgpt_placed";
    let up = ws_upstream(Ws::Echo);
    let port = up.port;
    let pair = Pair::build(
        "cred-call-ws",
        Vec::new(),
        |_| {},
        move |l| {
            let service = Service::new(l.state.clone().unwrap(), Ok(test_upstream())).unwrap();
            l.broker = Some(Arc::new(service.with_private_host("chatgpt.com", &format!("localhost:{port}")).with_notify(|_, _| {})));
        },
        |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        },
    );
    pair.wait_box("box connected", connected);
    let lap = crate::serve::endpoint::fleet_socket(&pair.k_dir, "lap");
    wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());

    let l_data = pair.base.join("l-data");
    let root = pair.base.join("l-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n").unwrap();
    let id = placements::fresh_id().unwrap();
    let placed = Entry { profile: None, ..entry(&id, "web-2", &root, vec![builtin("chatgpt", CODEX, &[])]) };
    placements::update(&l_data.join("placements.json"), |all| placements::record(all, placed.clone())).unwrap();
    let claim = crate::credentials::builtin::by_kind("chatgpt").unwrap();
    let mut held = home::Entry::new("chatgpt", None);
    held.approve(home::Version::of(claim));
    std::fs::write(home::path(&l_data), home::serialize(&home::Home::from([("chatgpt".to_string(), held)])).unwrap()).unwrap();
    Store::in_data(&l_data).put("chatgpt", &Record::token(Secret::new("REALchatgpt-token".into()))).unwrap();

    let k_data = pair.base.join("k-data");
    let cfg = k_data.join("fleet/lap/roots/0123456789abcdef/cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    let inst = Instance { placement: Some(id.clone()), config_dir: Some(cfg), ..record(&placed) };
    let stream = relay(k_data, pair.k_dir.clone())(&inst, To::Call("chatgpt.com")).unwrap_or_else(|e| panic!("{e:?}"));
    let request = format!("GET {WS_PATH} HTTP/1.1\r\nHost: chatgpt.com\r\n{}\r\n", handshake(CODEX));
    (&stream).write_all(request.as_bytes()).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let head = read_head_from(&mut &stream);
    assert!(head.starts_with("HTTP/1.1 101 ") && !head.contains("REAL"), "{head}");
    for word in ["over the link", ", and back again"] {
        (&stream).write_all(word.as_bytes()).unwrap();
        let mut echoed = vec![0u8; word.len()];
        (&stream).read_exact(&mut echoed).unwrap();
        assert_eq!(echoed, word.as_bytes(), "echoed while the stream stays open both ways");
    }
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    (&stream).read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "{rest:?}");
    up.ended.recv_timeout(Duration::from_secs(10)).expect("the worker's close ends the upstream's side");
    assert!(up.heads.lock().unwrap()[0].contains("\r\nAuthorization: Bearer REALchatgpt-token\r\n"), "injected on the placer");
    let logged = std::fs::read_to_string(l_data.join("access.log")).unwrap();
    assert!(logged.contains("\"status\":101") && logged.contains("\"instance\":\"box/web-2\""), "{logged}");
    pair.finish();
}
