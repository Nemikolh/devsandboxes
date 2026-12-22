//! The Credentials tab (docs/architecture/dashboard/tabs-and-actions.md,
//! *Tabs*): this host's credentials as the daemon's `access.ls` lists them,
//! a tree of credential → secrets → each secret's rules and kept answers,
//! and `d` revoking the rule or kept answer a permission request left
//! (`access.revoke`, after a confirm). Revoking a credential or a secret
//! stays the CLI's. Rule repos, instance names and targets come from configs
//! and sandboxes: every cell and Detail line is plain, sanitized text.
//!
//! I/O-free: the list is asked for through [`App::take_credentials_fetch`]
//! (the tab shown, then every [`CREDENTIALS_REFRESH`] while it is, as
//! token expiry moves with time) and comes back through
//! [`App::set_credentials`]; a revoke goes out through
//! [`App::take_pending_access_revoke`].

use std::time::{Duration, Instant};

use crate::commands::access::{self, Credential, SecretRow, Token};
use crate::credentials::answers::{Kind, Remembered};
use crate::credentials::home::Rule;
use crate::credentials::tokens;

use super::view::{ConfirmModal, Confirmed};
use super::{App, Modal, Tab};

pub const CREDENTIALS_REFRESH: Duration = Duration::from_secs(5);

const EMPTY: &str = "no credentials on this host: `devsandbox login <credential>` adds one";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredNode {
    Credential(usize),
    Secret { credential: usize, secret: usize },
    Rule { credential: usize, secret: usize, rule: usize },
    Answer { credential: usize, secret: usize, answer: usize },
}

impl CredNode {
    fn credential(self) -> usize {
        match self {
            CredNode::Credential(c)
            | CredNode::Secret { credential: c, .. }
            | CredNode::Rule { credential: c, .. }
            | CredNode::Answer { credential: c, .. } => c,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shade {
    Plain,
    Dim,
    Warn,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredRow {
    pub tree: String,
    pub kind: String,
    pub source: String,
    pub token: (String, Shade),
    pub expires: (String, Shade),
    pub instances: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailLine {
    pub label: String,
    pub value: String,
    pub shade: Shade,
}

fn line(label: &str, value: impl Into<String>, shade: Shade) -> DetailLine {
    DetailLine { label: label.to_string(), value: value.into(), shade }
}

fn plain(s: &str) -> String {
    crate::inbox::sanitize(s).replace('\n', " ")
}

fn rule_secret(c: &Credential, r: &Rule) -> usize {
    r.profile.as_deref().and_then(|p| c.secrets.iter().position(|s| s.profile.as_deref() == Some(p))).unwrap_or(0)
}

pub fn credential_nodes(list: &[Credential], expanded: &std::collections::BTreeSet<String>) -> Vec<CredNode> {
    let mut nodes = Vec::new();
    for (credential, c) in list.iter().enumerate() {
        nodes.push(CredNode::Credential(credential));
        if !expanded.contains(&c.name) {
            continue;
        }
        for (secret, s) in c.secrets.iter().enumerate() {
            nodes.push(CredNode::Secret { credential, secret });
            let rules = c.rules.iter().enumerate().filter(|(_, r)| rule_secret(c, r) == secret);
            nodes.extend(rules.map(|(rule, _)| CredNode::Rule { credential, secret, rule }));
            nodes.extend((0..s.answers.len()).map(|answer| CredNode::Answer { credential, secret, answer }));
        }
    }
    nodes
}

fn token_cell(s: &SecretRow) -> (String, Shade) {
    if s.broken.is_some() {
        return ("broken".into(), Shade::Danger);
    }
    match s.token {
        Token::Static => ("static".into(), Shade::Plain),
        Token::OAuth { .. } => ("oauth".into(), Shade::Plain),
        Token::Missing => ("none stored".into(), Shade::Warn),
        Token::Unreadable { .. } => ("unreadable".into(), Shade::Danger),
    }
}

fn expiry_shade(e: &access::Expires) -> Shade {
    if e.expired {
        Shade::Danger
    } else if e.warn {
        Shade::Warn
    } else {
        Shade::Plain
    }
}

fn expires_cell(e: Option<&access::Expires>) -> (String, Shade) {
    match e {
        Some(e) => (tokens::in_days(tokens::Left { days: e.days, expired: e.expired, warn: e.warn }), expiry_shade(e)),
        None => ("-".into(), Shade::Dim),
    }
}

fn worst(a: Shade, b: Shade) -> Shade {
    let rank = |s: Shade| match s {
        Shade::Dim => 0,
        Shade::Plain => 1,
        Shade::Warn => 2,
        Shade::Danger => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn users(c: &Credential) -> Vec<&str> {
    let mut out: Vec<&str> = c.secrets.iter().flat_map(|s| &s.instances).map(|u| u.instance.as_str()).collect();
    out.sort();
    out.dedup();
    out
}

fn answer_word(a: &Remembered) -> &'static str {
    match a.answer {
        Kind::Instance => "this instance",
        Kind::Deny => "deny",
    }
}

fn answer_marker(a: &Remembered) -> &'static str {
    match a.answer {
        Kind::Instance => "this-instance",
        Kind::Deny => "deny",
    }
}

fn answer_scope(a: &Remembered) -> String {
    let mut scope = access::on_repo(&a.scope, a.repo.as_deref());
    if let Some(p) = &a.presence {
        scope.push_str(&format!(" for {}", p.target));
    }
    plain(&scope)
}

fn credential_row(c: &Credential, expanded: bool) -> CredRow {
    let token = match c.secrets.as_slice() {
        [one] => token_cell(one),
        many => (format!("{} secrets", many.len()), many.iter().map(|s| token_cell(s).1).fold(Shade::Plain, worst)),
    };
    let soonest = c.secrets.iter().filter_map(|s| s.expires.as_ref()).min_by_key(|e| e.at);
    CredRow {
        tree: format!("{} {}", if expanded { "▾" } else { "▸" }, plain(&c.name)),
        kind: plain(&c.kind),
        source: plain(&c.source),
        token,
        expires: expires_cell(soonest),
        instances: users(c).len().to_string(),
    }
}

fn secret_row(s: &SecretRow) -> CredRow {
    let name = match &s.profile {
        None => "shared".to_string(),
        Some(p) => format!("@{}", plain(p)),
    };
    let mut instances: Vec<&str> = s.instances.iter().map(|u| u.instance.as_str()).collect();
    instances.dedup();
    CredRow {
        tree: format!("  {name}"),
        kind: String::new(),
        source: String::new(),
        token: token_cell(s),
        expires: expires_cell(s.expires.as_ref()),
        instances: instances.len().to_string(),
    }
}

fn child_row(tree: String) -> CredRow {
    CredRow {
        tree,
        kind: String::new(),
        source: String::new(),
        token: (String::new(), Shade::Plain),
        expires: (String::new(), Shade::Plain),
        instances: String::new(),
    }
}

fn rule_row(r: &Rule) -> CredRow {
    let id = r.id.as_deref().unwrap_or("by hand");
    child_row(format!("    rule {} ({id})", plain(&access::rule_fields(r))))
}

fn answer_row(a: &Remembered) -> CredRow {
    child_row(format!("    {} {} · {} ({})", answer_word(a), answer_scope(a), plain(&a.instance), a.id))
}

fn version_lines(c: &Credential, label: &str, rows: &[access::VersionRow], shade: Shade) -> Vec<DetailLine> {
    rows.iter()
        .map(|v| {
            let mut using: Vec<&str> = c
                .secrets
                .iter()
                .flat_map(|s| &s.instances)
                .filter(|u| u.version == v.version)
                .map(|u| u.instance.as_str())
                .collect();
            using.sort();
            using.dedup();
            let mut text = access::short(&v.version).to_string();
            if v.latest {
                text.push_str(" (latest)");
            }
            text.push_str(&match (using.is_empty(), v.unused) {
                (true, true) => " · unused".to_string(),
                (true, false) => " · no instance here".to_string(),
                (false, _) => format!(" · {}", plain(&using.join(", "))),
            });
            line(label, text, shade)
        })
        .collect()
}

fn credential_detail(c: &Credential) -> Vec<DetailLine> {
    let all = |l: &Option<Vec<String>>, every: &str| l.as_ref().map_or(every.to_string(), |l| plain(&l.join(", ")));
    let mut out = vec![
        line("credential", format!("{}: {}, source {}", plain(&c.name), plain(&c.kind), plain(&c.source)), Shade::Plain),
        line("profiles", all(&c.profiles, "every profile"), Shade::Plain),
    ];
    if let Some(r) = c.secrets.iter().find(|s| s.profile.is_none()).and_then(|s| s.reach.as_ref()) {
        out.push(line("reach", plain(&access::reach_text(r)), Shade::Plain));
    }
    let own: Vec<String> = c.secrets.iter().filter_map(|s| s.profile.as_deref()).map(|p| format!("@{}", plain(p))).collect();
    if !own.is_empty() {
        out.push(line("own secrets", own.join(", "), Shade::Plain));
    }
    if c.max.is_some() {
        out.push(line("max", all(&c.max, "every scope"), Shade::Plain));
    }
    for (label, list) in [("members", &c.members), ("approvers", &c.approvers), ("delegate", &c.delegate), ("as", &c.as_)] {
        if !list.is_empty() {
            out.push(line(label, plain(&list.join(", ")), Shade::Plain));
        }
    }
    if c.broad {
        out.push(line("broad", "its token may reach every repo the account can access", Shade::Warn));
    }
    if !c.orgs.is_empty() {
        out.push(line("orgs", plain(&c.orgs.join(", ")), Shade::Plain));
    } else if c.org_fence {
        out.push(line("orgs", "none (org routes refused)", Shade::Warn));
    }
    match c.approved.as_slice() {
        [] => out.push(line("approved", "none", Shade::Plain)),
        rows => out.extend(version_lines(c, "approved", rows, Shade::Plain)),
    }
    out.extend(version_lines(c, "pending", &c.pending, Shade::Warn));
    let users = users(c);
    out.push(line("instances", if users.is_empty() { "none here".to_string() } else { plain(&users.join(", ")) }, Shade::Plain));
    out
}

fn secret_detail(c: &Credential, s: &SecretRow, now: u64) -> Vec<DetailLine> {
    let login = access::login_spelling(c, s);
    let mut out = vec![line("secret", plain(&s.key), Shade::Plain)];
    if let Some(r) = &s.reach {
        out.push(line("reach", plain(&access::reach_text(r)), Shade::Plain));
    }
    if s.untracked {
        let p = plain(s.profile.as_deref().unwrap_or_default());
        out.push(line("note", format!("no `for.{p}` table in credentials.toml: never used"), Shade::Dim));
    }
    let shade = match s.token {
        Token::Missing => Shade::Warn,
        Token::Unreadable { .. } => Shade::Danger,
        _ => Shade::Plain,
    };
    out.push(line("token", plain(&access::render_token(&s.token, &login, now)), shade));
    if let Some(b) = &s.broken {
        out.push(line("broken", format!("{} (since {}): `devsandbox login {login}`", plain(&b.reason), plain(&b.at)), Shade::Danger));
    }
    if let Some(e) = &s.expires {
        let left = tokens::in_days(tokens::Left { days: e.days, expired: e.expired, warn: e.warn });
        out.push(line("expires", format!("{left} ({})", crate::inbox::rfc3339(e.at)), expiry_shade(e)));
    }
    if s.instances.is_empty() {
        out.push(line("instances", "none here", Shade::Plain));
    }
    for (i, u) in s.instances.iter().enumerate() {
        let mut text = format!("{}  {}  {}", plain(&u.instance), access::short(&u.version), if u.approved { "approved" } else { "not approved" });
        if let Some(why) = &u.unknown {
            text.push_str(&format!(" (may take another credential: {})", plain(why)));
        }
        let shade = if u.approved { Shade::Plain } else { Shade::Warn };
        out.push(line(if i == 0 { "instances" } else { "" }, text, shade));
    }
    out
}

fn rule_detail(c: &Credential, r: &Rule) -> Vec<DetailLine> {
    let any = |v: &Option<String>| v.as_deref().map_or("any".to_string(), plain);
    let mut out = vec![
        line("rule", plain(&access::on_repo(&r.scope, r.repo.as_deref())), Shade::Plain),
        line("credential", plain(&c.name), Shade::Plain),
        line("sandbox", any(&r.sandbox), Shade::Plain),
        line("profile", any(&r.profile), Shade::Plain),
    ];
    match &r.id {
        Some(id) => {
            out.push(line("request", id.clone(), Shade::Plain));
            out.push(line("", "d revokes it: its calls are asked again", Shade::Dim));
        }
        None => out.push(line("request", "none: written by hand in credentials.toml (edit it there)", Shade::Dim)),
    }
    out
}

fn answer_detail(a: &Remembered) -> Vec<DetailLine> {
    let mut out = vec![
        line("kept answer", answer_word(a), Shade::Plain),
        line("scope", plain(&access::on_repo(&a.scope, a.repo.as_deref())), Shade::Plain),
    ];
    if let Some(p) = &a.presence {
        out.push(line("target", plain(&p.target), Shade::Plain));
        out.push(line("call", plain(&p.route), Shade::Plain));
    }
    out.extend([
        line("instance", plain(&a.instance), Shade::Plain),
        line("secret", plain(&a.credential), Shade::Plain),
        line("request", a.id.clone(), Shade::Plain),
        line("since", plain(&a.at), Shade::Plain),
        line("", "d revokes it: its calls are asked again", Shade::Dim),
    ]);
    out
}

impl App {
    pub fn credential_nodes(&self) -> Vec<CredNode> {
        credential_nodes(&self.credentials, &self.expanded_credentials)
    }

    fn selected_credential_node(&self) -> Option<CredNode> {
        self.credential_nodes().get(self.selected[Tab::Credentials.index()]).copied()
    }

    pub fn credential_rows(&self) -> Vec<CredRow> {
        let list = &self.credentials;
        self.credential_nodes()
            .into_iter()
            .map(|node| match node {
                CredNode::Credential(c) => credential_row(&list[c], self.expanded_credentials.contains(&list[c].name)),
                CredNode::Secret { credential, secret } => secret_row(&list[credential].secrets[secret]),
                CredNode::Rule { credential, rule, .. } => rule_row(&list[credential].rules[rule]),
                CredNode::Answer { credential, secret, answer } => answer_row(&list[credential].secrets[secret].answers[answer]),
            })
            .collect()
    }

    pub fn credential_detail(&self, now: u64) -> Vec<DetailLine> {
        let list = &self.credentials;
        match self.selected_credential_node() {
            None => Vec::new(),
            Some(CredNode::Credential(c)) => credential_detail(&list[c]),
            Some(CredNode::Secret { credential, secret }) => secret_detail(&list[credential], &list[credential].secrets[secret], now),
            Some(CredNode::Rule { credential, rule, .. }) => rule_detail(&list[credential], &list[credential].rules[rule]),
            Some(CredNode::Answer { credential, secret, answer }) => answer_detail(&list[credential].secrets[secret].answers[answer]),
        }
    }

    pub fn credentials_empty_line(&self) -> String {
        match (&self.credentials_error, self.credentials_loaded) {
            (Some(why), _) => why.clone(),
            (None, false) => "loading…".into(),
            (None, true) => EMPTY.into(),
        }
    }

    pub fn set_credentials(&mut self, list: Result<Vec<Credential>, String>) {
        self.credentials_loading = false;
        match list {
            Ok(list) => {
                self.credentials = list;
                self.credentials_error = None;
                self.credentials_loaded = true;
            }
            Err(why) => {
                self.credentials.clear();
                self.credentials_error = Some(why);
            }
        }
        self.clamp_selection();
    }

    pub(super) fn credentials_shown(&mut self) {
        self.credentials_fetch = true;
        self.credentials_due = None;
    }

    pub fn tick_credentials(&mut self, now: Instant) {
        if self.tab != Tab::Credentials {
            self.credentials_due = None;
            return;
        }
        match self.credentials_due {
            Some(due) if now < due => {}
            Some(_) => {
                self.credentials_fetch = true;
                self.credentials_due = Some(now + CREDENTIALS_REFRESH);
            }
            None => self.credentials_due = Some(now + CREDENTIALS_REFRESH),
        }
    }

    pub fn take_credentials_fetch(&mut self) -> bool {
        let fetch = std::mem::take(&mut self.credentials_fetch) && !self.credentials_loading;
        self.credentials_loading |= fetch;
        fetch
    }

    pub(super) fn credentials_expand(&mut self) {
        if let Some(CredNode::Credential(c)) = self.selected_credential_node() {
            self.expanded_credentials.insert(self.credentials[c].name.clone());
            self.clamp_selection();
        }
    }

    pub(super) fn credentials_toggle(&mut self) {
        if let Some(CredNode::Credential(c)) = self.selected_credential_node() {
            let name = self.credentials[c].name.clone();
            if !self.expanded_credentials.remove(&name) {
                self.expanded_credentials.insert(name);
            }
            self.clamp_selection();
        }
    }

    pub(super) fn credentials_collapse(&mut self) {
        let Some(node) = self.selected_credential_node() else { return };
        let c = node.credential();
        if node == CredNode::Credential(c) {
            self.expanded_credentials.remove(&self.credentials[c].name);
            self.clamp_selection();
            return;
        }
        if let Some(pos) = self.credential_nodes().iter().position(|n| *n == CredNode::Credential(c)) {
            self.selected[Tab::Credentials.index()] = pos;
        }
    }

    pub(super) fn revoke_selected_access(&mut self) {
        let list = &self.credentials;
        let (request, what, body) = match self.selected_credential_node() {
            Some(CredNode::Rule { credential, rule, .. }) => {
                let (c, r) = (&list[credential], &list[credential].rules[rule]);
                let fields = plain(&access::rule_fields(r));
                let Some(id) = r.id.clone() else {
                    self.status = Some(format!("the rule {fields} of {} is written in credentials.toml: edit it there", plain(&c.name)));
                    return;
                };
                let what = format!("the rule of request {id} on {}", plain(&c.name));
                (id, what, vec![format!("  {fields}")])
            }
            Some(CredNode::Answer { credential, secret, answer }) => {
                let a = &list[credential].secrets[secret].answers[answer];
                let what = format!("the {} answer of request {} on {}", answer_marker(a), a.id, plain(&a.credential));
                (a.id.clone(), what, vec![format!("  {} for instance {}", answer_scope(a), plain(&a.instance))])
            }
            Some(_) => {
                self.status = Some(
                    "d revokes a rule or a kept answer (→ shows a credential's): a credential or a secret is `devsandbox access revoke`'s"
                        .into(),
                );
                return;
            }
            None => return,
        };
        let mut body = body;
        body.push("  its calls are asked again".into());
        let question = format!("Revoke {what}?");
        self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::AccessRevoke { request, what }));
    }

    pub(super) fn access_revoke_confirmed(&mut self, request: String, what: String) {
        self.status = Some(format!("revoking {what}…"));
        self.pending_access_revoke = Some(request);
    }

    pub fn take_pending_access_revoke(&mut self) -> Option<String> {
        self.pending_access_revoke.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::access::{Expires, Reach, Use, VersionRow};
    use crate::credentials::home::Broken;
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    const V0: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const V1: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn secret(key: &str, profile: Option<&str>, token: Token) -> SecretRow {
        SecretRow {
            key: key.into(),
            profile: profile.map(String::from),
            reach: profile.is_none().then(|| Reach { profiles: None, except: vec!["work".into()] }),
            untracked: false,
            token,
            broken: None,
            expires: None,
            instances: Vec::new(),
            answers: Vec::new(),
        }
    }

    fn kept(id: &str, credential: &str, instance: &str, answer: Kind) -> Remembered {
        Remembered {
            id: id.into(),
            instance_id: format!("{instance}-id"),
            instance: instance.into(),
            credential: credential.into(),
            scope: "pr.write".into(),
            repo: Some("o/r\u{1b}[2J".into()),
            presence: None,
            answer,
            at: "2026-11-23T10:00:00Z".into(),
        }
    }

    fn credential(name: &str, kind: &str, secrets: Vec<SecretRow>) -> Credential {
        Credential {
            name: name.into(),
            kind: kind.into(),
            source: "file".into(),
            profiles: None,
            max: None,
            members: Vec::new(),
            approvers: Vec::new(),
            delegate: Vec::new(),
            as_: Vec::new(),
            broad: false,
            orgs: Vec::new(),
            org_fence: false,
            approved: Vec::new(),
            pending: Vec::new(),
            rules: Vec::new(),
            secrets,
        }
    }

    fn fixture() -> Vec<Credential> {
        let mut shared = secret("gh", None, Token::Static);
        shared.instances = vec![Use { instance: "web-1".into(), version: V0.into(), approved: true, unknown: None }];
        shared.answers = vec![kept("R-BBBBBBBBBBBB", "gh", "web-1", Kind::Deny)];
        let mut work = secret("gh@work", Some("work"), Token::Missing);
        work.expires = Some(Expires { at: 1_900_000_000, days: 3, expired: false, warn: true });
        work.instances = vec![Use { instance: "api\u{7}".into(), version: V1.into(), approved: false, unknown: Some("cannot read its config".into()) }];
        let mut gh = credential("gh", "github", vec![shared, work]);
        gh.rules = vec![
            Rule { scope: "pr.read".into(), repo: Some("o/r".into()), sandbox: Some("web".into()), profile: None, id: Some("R-AAAAAAAAAAAA".into()) },
            Rule { scope: "issues.read".into(), repo: None, sandbox: None, profile: Some("work".into()), id: None },
        ];
        gh.approved = vec![VersionRow { version: V0.into(), latest: true, unused: false }];
        gh.pending = vec![VersionRow { version: V1.into(), latest: false, unused: false }];
        let mut s = secret("s", None, Token::OAuth { expires_at: Some(1), refresh_expires_at: None, refreshable: false, scope: None });
        s.expires = Some(Expires { at: 1, days: 0, expired: true, warn: false });
        vec![gh, credential("s", "sentry", vec![s])]
    }

    fn shown(list: Vec<Credential>) -> App {
        let mut app = new_app();
        app.on_key(key(KeyCode::Char('7')));
        app.set_credentials(Ok(list));
        app
    }

    fn trees(app: &App) -> Vec<String> {
        app.credential_rows().into_iter().map(|r| r.tree).collect()
    }

    #[test]
    fn seven_shows_the_tab_last_and_asks_for_the_list() {
        let mut app = new_app();
        assert_eq!(Tab::ALL.last(), Some(&Tab::Credentials));
        assert_eq!(app.tabs().last(), Some(&Tab::Credentials), "listed without a machine too");
        assert!(!app.take_credentials_fetch(), "nothing asked before the tab is shown");
        app.on_key(key(KeyCode::Char('7')));
        assert_eq!(app.tab, Tab::Credentials);
        assert!(app.take_credentials_fetch(), "shown: fetched now");
        assert!(!app.take_credentials_fetch());
        assert_eq!(app.credentials_empty_line(), "loading…");
        app.on_key(key(KeyCode::Char('7')));
        assert!(!app.take_credentials_fetch(), "already shown");
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::WebUi);
        app.on_key(key(KeyCode::Tab));
        assert!(!app.take_credentials_fetch(), "shown again, but the first fetch is still unanswered");
        app.set_credentials(Ok(Vec::new()));
        app.on_key(key(KeyCode::BackTab));
        app.on_key(key(KeyCode::Tab));
        assert!(app.take_credentials_fetch(), "shown again once answered");
    }

    #[test]
    fn the_list_is_refetched_every_five_seconds_while_shown() {
        let mut app = new_app();
        let t0 = Instant::now();
        app.tick_credentials(t0);
        app.tick_credentials(t0 + CREDENTIALS_REFRESH * 2);
        assert!(!app.take_credentials_fetch(), "hidden: no tick");
        app.on_key(key(KeyCode::Char('7')));
        assert!(app.take_credentials_fetch());
        app.tick_credentials(t0);
        app.tick_credentials(t0 + CREDENTIALS_REFRESH - Duration::from_millis(1));
        assert!(!app.take_credentials_fetch());
        app.tick_credentials(t0 + CREDENTIALS_REFRESH);
        assert!(!app.take_credentials_fetch(), "the first fetch still unanswered: no second one queued");
        app.set_credentials(Ok(Vec::new()));
        app.tick_credentials(t0 + CREDENTIALS_REFRESH * 2);
        assert!(app.take_credentials_fetch(), "5 s on");
        app.set_credentials(Ok(Vec::new()));
        app.tick_credentials(t0 + CREDENTIALS_REFRESH + Duration::from_secs(1));
        assert!(!app.take_credentials_fetch());
        app.on_key(key(KeyCode::Char('1')));
        app.tick_credentials(t0 + CREDENTIALS_REFRESH * 3);
        assert!(!app.take_credentials_fetch(), "left: no more ticks");
    }

    #[test]
    fn credentials_expand_into_secrets_rules_and_kept_answers_and_stay_so_across_refreshes() {
        let mut app = shown(fixture());
        assert_eq!(trees(&app), ["▸ gh", "▸ s"]);
        app.on_key(key(KeyCode::Right));
        assert_eq!(
            trees(&app),
            [
                "▾ gh",
                "  shared",
                "    rule pr.read on o/r, sandbox web (R-AAAAAAAAAAAA)",
                "    deny pr.write on o/r[2J · web-1 (R-BBBBBBBBBBBB)",
                "  @work",
                "    rule issues.read, profile work (by hand)",
                "▸ s",
            ]
        );
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Right));
        assert_eq!(app.credential_nodes().len(), 7, "→ on a child expands nothing");
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected(), 0, "← on a child jumps to its credential");
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.set_credentials(Ok(fixture()));
        assert_eq!(app.credential_nodes().len(), 7, "a refresh keeps it expanded");
        assert_eq!(app.selected(), 2);
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(trees(&app), ["▸ gh", "▸ s"]);
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(app.credential_nodes().len(), 7);
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(app.credential_nodes().len(), 2);
        app.on_key(key(KeyCode::Char(' ')));
        for _ in 0..10 {
            app.on_key(key(KeyCode::Down));
        }
        assert_eq!(app.selected(), 6);
        app.set_credentials(Ok(fixture()[1..].to_vec()));
        assert_eq!(app.selected(), 0, "clamped when the list shrinks");
    }

    #[test]
    fn rows_carry_token_state_expiry_and_instance_counts() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Right));
        let rows = app.credential_rows();
        let gh = &rows[0];
        assert_eq!((gh.kind.as_str(), gh.source.as_str(), gh.instances.as_str()), ("github", "file", "2"));
        assert_eq!(gh.token, ("2 secrets".into(), Shade::Warn), "the worst of its secrets");
        assert_eq!(gh.expires, ("in 3 days".into(), Shade::Warn), "within the warn window: yellow");
        assert_eq!((rows[1].token.clone(), rows[1].expires.clone()), (("static".into(), Shade::Plain), ("-".into(), Shade::Dim)));
        assert_eq!(rows[4].token, ("none stored".into(), Shade::Warn));
        let s = rows.last().unwrap();
        assert_eq!((s.token.clone(), s.expires.clone(), s.instances.as_str()), (("oauth".into(), Shade::Plain), ("expired".into(), Shade::Danger), "0"));
        let mut broken = fixture();
        broken[1].secrets[0].broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "refused".into() });
        broken[1].secrets[0].token = Token::Unreadable { error: "e".into() };
        app.set_credentials(Ok(broken));
        assert_eq!(app.credential_rows().last().unwrap().token, ("broken".into(), Shade::Danger));
    }

    #[test]
    fn detail_describes_the_selected_row_in_plain_text() {
        let mut app = shown(fixture());
        let labels = |lines: &[DetailLine]| lines.iter().map(|l| format!("{}: {}", l.label, l.value)).collect::<Vec<_>>();
        let gh = labels(&app.credential_detail(0));
        assert_eq!(
            gh,
            [
                "credential: gh: github, source file",
                "profiles: every profile",
                "reach: every profile but work",
                "own secrets: @work",
                "approved: 0123456789ab (latest) · web-1",
                "pending: fedcba987654 · api",
                "instances: api, web-1",
            ]
        );
        assert_eq!(app.credential_detail(0)[5].shade, Shade::Warn, "a pending version stands out");
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        let shared = labels(&app.credential_detail(0));
        assert_eq!(shared[..3], ["secret: gh", "reach: every profile but work", "token: static"]);
        assert_eq!(shared[3], "instances: web-1  0123456789ab  approved");
        app.on_key(key(KeyCode::Down));
        let rule = labels(&app.credential_detail(0));
        assert_eq!(rule, ["rule: pr.read on o/r", "credential: gh", "sandbox: web", "profile: any", "request: R-AAAAAAAAAAAA", ": d revokes it: its calls are asked again"]);
        app.on_key(key(KeyCode::Down));
        let answer = labels(&app.credential_detail(0));
        assert_eq!(
            answer,
            [
                "kept answer: deny",
                "scope: pr.write on o/r[2J",
                "instance: web-1",
                "secret: gh",
                "request: R-BBBBBBBBBBBB",
                "since: 2026-11-23T10:00:00Z",
                ": d revokes it: its calls are asked again",
            ]
        );
        app.on_key(key(KeyCode::Down));
        let work = app.credential_detail(0);
        assert_eq!(labels(&work)[1], "token: none stored: `devsandbox login gh@work`");
        assert_eq!(work[1].shade, Shade::Warn);
        assert_eq!((work[2].value.as_str(), work[2].shade), ("in 3 days (2030-03-17T17:46:40Z)", Shade::Warn));
        assert_eq!(labels(&work)[3], "instances: api  fedcba987654  not approved (may take another credential: cannot read its config)");
        app.on_key(key(KeyCode::Down));
        let by_hand = labels(&app.credential_detail(0));
        assert_eq!(by_hand[4], "request: none: written by hand in credentials.toml (edit it there)");
        for l in [gh, shared, rule, answer, by_hand].concat() {
            assert!(!l.chars().any(|c| c.is_control()), "{l:?}");
        }
    }

    #[test]
    fn d_revokes_a_rule_or_kept_answer_after_a_confirm() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Revoke the rule of request R-AAAAAAAAAAAA on gh?");
        assert_eq!(view.body, ["  pr.read on o/r, sandbox web", "  its calls are asked again"]);
        for no in [KeyCode::Char('n'), KeyCode::Esc] {
            app.on_key(key(no));
            assert!(matches!(app.modal, Modal::None));
            assert_eq!(app.take_pending_access_revoke(), None, "{no:?}: kept");
            app.on_key(key(KeyCode::Char('d')));
        }
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_access_revoke().as_deref(), Some("R-AAAAAAAAAAAA"));
        assert_eq!(app.status.as_deref(), Some("revoking the rule of request R-AAAAAAAAAAAA on gh…"));

        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Revoke the deny answer of request R-BBBBBBBBBBBB on gh?");
        assert_eq!(view.body[0], "  pr.write on o/r[2J for instance web-1", "sanitized");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_access_revoke().as_deref(), Some("R-BBBBBBBBBBBB"));
    }

    #[test]
    fn d_on_a_hand_written_rule_or_another_row_sends_nothing() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None));
        assert!(app.status.as_deref().is_some_and(|s| s.starts_with("d revokes a rule or a kept answer")), "{:?}", app.status);
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None), "a secret: no confirm");
        for _ in 0..4 {
            app.on_key(key(KeyCode::Down));
        }
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("the rule issues.read, profile work of gh is written in credentials.toml: edit it there"));
        assert_eq!(app.take_pending_access_revoke(), None);
        assert!(app.take_pending_inbox().is_empty() && app.take_pending_unport().is_none() && app.take_pending_device_revoke().is_none());
    }

    #[test]
    fn a_failed_fetch_empties_the_list_and_says_why() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Down));
        app.set_credentials(Err("credentials: needs devsandbox serve (connection lost)".into()));
        assert!(app.credential_rows().is_empty());
        assert_eq!(app.selected(), 0);
        assert_eq!(app.credentials_empty_line(), "credentials: needs devsandbox serve (connection lost)");
        app.set_credentials(Ok(Vec::new()));
        assert_eq!(app.credentials_empty_line(), EMPTY);
    }
}
