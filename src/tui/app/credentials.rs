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
    Accent,
    Name,
    Ok,
    Shared,
    Profile,
}

pub type Segments = Vec<(String, Shade)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredRow {
    pub name: Segments,
    pub kind: String,
    pub source: String,
    pub token: (String, Shade),
    pub expires: (String, Shade),
    pub instances: (String, Shade),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailLine {
    pub label: String,
    pub value: Segments,
}

fn seg(text: impl Into<String>, shade: Shade) -> (String, Shade) {
    (text.into(), shade)
}

fn styled(label: &str, value: Segments) -> DetailLine {
    DetailLine { label: label.to_string(), value }
}

fn line(label: &str, value: impl Into<String>, shade: Shade) -> DetailLine {
    styled(label, vec![seg(value, shade)])
}

fn aligned(lines: Vec<DetailLine>) -> Vec<DetailLine> {
    let width = lines.iter().map(|l| l.label.chars().count()).max().unwrap_or(0);
    lines.into_iter().map(|l| DetailLine { label: format!("{:<width$}  ", l.label), ..l }).collect()
}

fn joined(parts: impl IntoIterator<Item = Segments>) -> Segments {
    let mut out = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(seg(", ", Shade::Plain));
        }
        out.extend(part);
    }
    out
}

fn names<'a>(list: impl IntoIterator<Item = &'a str>) -> Segments {
    joined(list.into_iter().map(|n| vec![seg(plain(n), Shade::Name)]))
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
        Shade::Warn => 2,
        Shade::Danger => 3,
        _ => 1,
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
        Kind::Instance => "allowed",
        Kind::Deny => "denied",
    }
}

fn answer_seg(a: &Remembered) -> (String, Shade) {
    let shade = match a.answer {
        Kind::Instance => Shade::Ok,
        Kind::Deny => Shade::Danger,
    };
    seg(answer_word(a), shade)
}

fn count_cell(n: usize) -> (String, Shade) {
    (n.to_string(), if n > 0 { Shade::Ok } else { Shade::Dim })
}

fn secret_name(s: &SecretRow) -> Segments {
    match &s.profile {
        None => vec![seg("shared", Shade::Shared)],
        Some(p) => vec![seg("@", Shade::Dim), seg(plain(p), Shade::Profile)],
    }
}

fn secret_key(s: &SecretRow) -> Segments {
    let key = plain(&s.key);
    let Some(p) = &s.profile else { return vec![seg(key, Shade::Shared)] };
    let p = plain(p);
    match key.strip_suffix(&format!("@{p}")) {
        Some(head) => vec![seg(head, Shade::Plain), seg("@", Shade::Dim), seg(p, Shade::Profile)],
        None => vec![seg(key, Shade::Plain)],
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
        name: vec![seg(format!("{} {}", if expanded { "▾" } else { "▸" }, plain(&c.name)), Shade::Accent)],
        kind: plain(&c.kind),
        source: plain(&c.source),
        token,
        expires: expires_cell(soonest),
        instances: count_cell(users(c).len()),
    }
}

fn secret_row(s: &SecretRow) -> CredRow {
    let mut instances: Vec<&str> = s.instances.iter().map(|u| u.instance.as_str()).collect();
    instances.dedup();
    let mut name = vec![seg("  ", Shade::Plain)];
    name.extend(secret_name(s));
    CredRow {
        name,
        kind: String::new(),
        source: String::new(),
        token: token_cell(s),
        expires: expires_cell(s.expires.as_ref()),
        instances: count_cell(instances.len()),
    }
}

fn child_row(name: Segments) -> CredRow {
    CredRow {
        name,
        kind: String::new(),
        source: String::new(),
        token: (String::new(), Shade::Plain),
        expires: (String::new(), Shade::Plain),
        instances: (String::new(), Shade::Plain),
    }
}

struct Grant {
    effect: (String, Shade),
    who: (String, Shade),
    scope: String,
    until: String,
    id: String,
}

fn rule_who(r: &Rule) -> String {
    r.sandbox.as_deref().map_or("every sandbox".into(), |s| format!("sandbox {}", plain(s)))
}

fn rule_scope(r: &Rule) -> String {
    let mut scope = plain(&access::on_repo(&r.scope, r.repo.as_deref()));
    if let Some(p) = &r.profile {
        scope.push_str(&format!(" (profile {})", plain(p)));
    }
    scope
}

fn rule_grant(r: &Rule) -> Grant {
    Grant {
        effect: seg("allowed", Shade::Ok),
        who: seg(rule_who(r), Shade::Plain),
        scope: rule_scope(r),
        until: "always (rule)".into(),
        id: r.id.as_deref().map_or("by hand".into(), plain),
    }
}

fn answer_grant(a: &Remembered) -> Grant {
    let instance = plain(&a.instance);
    let until = match a.answer {
        Kind::Instance => format!("until {instance}'s rm"),
        Kind::Deny => "until revoked".into(),
    };
    Grant { effect: answer_seg(a), who: seg(instance, Shade::Name), scope: answer_scope(a), until, id: plain(&a.id) }
}

fn secret_grants(c: &Credential, secret: usize) -> impl Iterator<Item = Grant> + '_ {
    let rules = c.rules.iter().filter(move |r| rule_secret(c, r) == secret).map(rule_grant);
    rules.chain(c.secrets[secret].answers.iter().map(answer_grant))
}

fn grant_widths(c: &Credential, secret: usize) -> [usize; 3] {
    secret_grants(c, secret).fold([0; 3], |[e, w, s], g| {
        [e.max(g.effect.0.chars().count()), w.max(g.who.0.chars().count()), s.max(g.scope.chars().count())]
    })
}

fn grant_row(g: Grant, [effect, who, scope]: [usize; 3]) -> CredRow {
    let pad = |text: &str, width: usize| seg(" ".repeat(width - text.chars().count() + 2), Shade::Plain);
    let [effect_pad, who_pad, scope_pad] = [pad(&g.effect.0, effect), pad(&g.who.0, who), pad(&g.scope, scope)];
    child_row(vec![
        seg("    ", Shade::Plain),
        g.effect,
        effect_pad,
        g.who,
        who_pad,
        seg(g.scope, Shade::Plain),
        scope_pad,
        seg(g.until, Shade::Dim),
        seg("  ", Shade::Plain),
        seg(g.id, Shade::Dim),
    ])
}

fn version_lines(c: &Credential, label: &str, rows: &[access::VersionRow], pending: bool) -> Vec<DetailLine> {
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
            let mut value = vec![seg(access::short(&v.version), Shade::Dim)];
            if v.latest {
                value.extend([seg(" ", Shade::Plain), seg("(latest)", Shade::Ok)]);
            }
            match (using.is_empty(), v.unused) {
                (true, true) => value.push(seg(" · unused", Shade::Plain)),
                (true, false) => value.push(seg(" · no instance here", Shade::Plain)),
                (false, _) => {
                    value.push(seg(" · ", Shade::Plain));
                    value.extend(names(using));
                }
            }
            if pending {
                value.iter_mut().for_each(|s| s.1 = Shade::Warn);
            }
            styled(label, value)
        })
        .collect()
}

fn credential_detail(c: &Credential) -> Vec<DetailLine> {
    let all = |l: &Option<Vec<String>>, every: &str| l.as_ref().map_or(every.to_string(), |l| plain(&l.join(", ")));
    let mut out = vec![
        styled(
            "credential",
            vec![seg(plain(&c.name), Shade::Accent), seg(format!(": {}, source {}", plain(&c.kind), plain(&c.source)), Shade::Plain)],
        ),
        line("profiles", all(&c.profiles, "every profile"), Shade::Plain),
    ];
    if let Some(r) = c.secrets.iter().find(|s| s.profile.is_none()).and_then(|s| s.reach.as_ref()) {
        out.push(line("reach", plain(&access::reach_text(r)), Shade::Plain));
    }
    let own = joined(c.secrets.iter().filter(|s| s.profile.is_some()).map(secret_name));
    if !own.is_empty() {
        out.push(styled("own secrets", own));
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
        rows => out.extend(version_lines(c, "approved", rows, false)),
    }
    out.extend(version_lines(c, "pending", &c.pending, true));
    let users = users(c);
    out.push(match users.is_empty() {
        true => line("instances", "none here", Shade::Plain),
        false => styled("instances", names(users)),
    });
    out
}

fn secret_detail(c: &Credential, s: &SecretRow, now: u64) -> Vec<DetailLine> {
    let login = access::login_spelling(c, s);
    let mut out = vec![styled("secret", secret_key(s))];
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
    let width = s.instances.iter().map(|u| plain(&u.instance).chars().count()).max().unwrap_or(0);
    for (i, u) in s.instances.iter().enumerate() {
        let name = plain(&u.instance);
        let pad = " ".repeat(width - name.chars().count() + 2);
        let approved = if u.approved { seg("approved", Shade::Ok) } else { seg("not approved", Shade::Warn) };
        let mut value = vec![seg(name, Shade::Name), seg(pad, Shade::Plain), seg(access::short(&u.version), Shade::Dim), seg("  ", Shade::Plain), approved];
        if let Some(why) = &u.unknown {
            value.push(seg(format!("  (may take another credential: {})", plain(why)), Shade::Dim));
        }
        out.push(styled(if i == 0 { "instances" } else { "" }, value));
    }
    out
}

fn picked(choice: &str, id: &str) -> DetailLine {
    styled("how", vec![seg(format!("you picked \"{choice}\" on "), Shade::Plain), seg(plain(id), Shade::Dim)])
}

fn rule_detail(c: &Credential, r: &Rule) -> Vec<DetailLine> {
    let mut out = vec![
        styled("answer", vec![seg("allowed", Shade::Ok), seg(format!(" for every instance of {}", rule_who(r)), Shade::Plain)]),
        match &r.id {
            Some(id) => picked("Always", id),
            None => line("how", "written by hand in credentials.toml (edit it there)", Shade::Dim),
        },
        line("scope", plain(&access::on_repo(&r.scope, r.repo.as_deref())), Shade::Plain),
    ];
    if let Some(p) = &r.profile {
        out.push(line("profile", plain(p), Shade::Plain));
    }
    out.push(line("credential", plain(&c.name), Shade::Accent));
    if r.id.is_some() {
        out.push(line("", "d revokes it: its calls are asked again", Shade::Dim));
    }
    out
}

fn answer_detail(a: &Remembered) -> Vec<DetailLine> {
    let (until, choice) = match a.answer {
        Kind::Instance if a.presence.is_some() => (" until it is removed", "This instance (this target)"),
        Kind::Instance => (" until it is removed", "This instance"),
        Kind::Deny => (" until revoked", "Deny"),
    };
    let mut out = vec![
        styled("answer", vec![answer_seg(a), seg(" for ", Shade::Plain), seg(plain(&a.instance), Shade::Name), seg(until, Shade::Plain)]),
        picked(choice, &a.id),
        line("scope", plain(&access::on_repo(&a.scope, a.repo.as_deref())), Shade::Plain),
    ];
    if let Some(p) = &a.presence {
        out.push(line("target", plain(&p.target), Shade::Plain));
        out.push(line("call", plain(&p.route), Shade::Plain));
    }
    out.extend([
        line("secret", plain(&a.credential), Shade::Plain),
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
                CredNode::Rule { credential, secret, rule } => {
                    grant_row(rule_grant(&list[credential].rules[rule]), grant_widths(&list[credential], secret))
                }
                CredNode::Answer { credential, secret, answer } => {
                    grant_row(answer_grant(&list[credential].secrets[secret].answers[answer]), grant_widths(&list[credential], secret))
                }
            })
            .collect()
    }

    pub fn credential_detail(&self, now: u64) -> Vec<DetailLine> {
        let list = &self.credentials;
        aligned(match self.selected_credential_node() {
            None => Vec::new(),
            Some(CredNode::Credential(c)) => credential_detail(&list[c]),
            Some(CredNode::Secret { credential, secret }) => secret_detail(&list[credential], &list[credential].secrets[secret], now),
            Some(CredNode::Rule { credential, rule, .. }) => rule_detail(&list[credential], &list[credential].rules[rule]),
            Some(CredNode::Answer { credential, secret, answer }) => answer_detail(&list[credential].secrets[secret].answers[answer]),
        })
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
        let (request, what, question, on) = match self.selected_credential_node() {
            Some(CredNode::Rule { credential, rule, .. }) => {
                let (c, r) = (&list[credential], &list[credential].rules[rule]);
                let allowing = format!("allowing {} {}", rule_who(r), rule_scope(r));
                let Some(id) = r.id.clone() else {
                    self.status = Some(format!("{allowing} on {} is written by hand in credentials.toml: edit it there", plain(&c.name)));
                    return;
                };
                let what = format!("{allowing} ({})", plain(&id));
                let question = format!("Stop {allowing}?");
                let on = format!("  on {}, request {}", plain(&c.name), plain(&id));
                (id, what, question, on)
            }
            Some(CredNode::Answer { credential, secret, answer }) => {
                let a = &list[credential].secrets[secret].answers[answer];
                let verb = match a.answer {
                    Kind::Instance => "allowing",
                    Kind::Deny => "denying",
                };
                let doing = format!("{verb} {} {}", plain(&a.instance), answer_scope(a));
                let what = format!("{doing} ({})", plain(&a.id));
                let question = format!("Stop {doing}?");
                let on = format!("  on {}, request {}", plain(&a.credential), plain(&a.id));
                (a.id.clone(), what, question, on)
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
        let body = vec![on, "  its next matching call asks again".into()];
        self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::AccessRevoke { request, what }));
    }

    pub(super) fn access_revoke_confirmed(&mut self, request: String, what: String) {
        self.status = Some(format!("revoking: {what}…"));
        self.pending_access_revoke = Some(request);
    }

    pub fn take_pending_access_revoke(&mut self) -> Option<String> {
        self.pending_access_revoke.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::asks::PresenceAt;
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

    fn text(segments: &[(String, Shade)]) -> String {
        segments.iter().map(|(t, _)| t.as_str()).collect()
    }

    fn shade_of(segments: &[(String, Shade)], needle: &str) -> Shade {
        segments.iter().find(|(t, _)| t.trim() == needle).unwrap_or_else(|| panic!("{needle} in {segments:?}")).1
    }

    fn trees(app: &App) -> Vec<String> {
        app.credential_rows().into_iter().map(|r| text(&r.name)).collect()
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
                "    allowed  sandbox web  pr.read on o/r      always (rule)  R-AAAAAAAAAAAA",
                "    denied   web-1        pr.write on o/r[2J  until revoked  R-BBBBBBBBBBBB",
                "  @work",
                "    allowed  every sandbox  issues.read (profile work)  always (rule)  by hand",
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
        assert_eq!((gh.kind.as_str(), gh.source.as_str(), gh.instances.clone()), ("github", "file", ("2".into(), Shade::Ok)));
        assert_eq!(gh.token, ("2 secrets".into(), Shade::Warn), "the worst of its secrets");
        assert_eq!(gh.expires, ("in 3 days".into(), Shade::Warn), "within the warn window: yellow");
        assert_eq!((rows[1].token.clone(), rows[1].expires.clone()), (("static".into(), Shade::Plain), ("-".into(), Shade::Dim)));
        assert_eq!(rows[4].token, ("none stored".into(), Shade::Warn));
        let s = rows.last().unwrap();
        assert_eq!(
            (s.token.clone(), s.expires.clone(), s.instances.clone()),
            (("oauth".into(), Shade::Plain), ("expired".into(), Shade::Danger), ("0".into(), Shade::Dim))
        );
        let mut broken = fixture();
        broken[1].secrets[0].broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "refused".into() });
        broken[1].secrets[0].token = Token::Unreadable { error: "e".into() };
        app.set_credentials(Ok(broken));
        assert_eq!(app.credential_rows().last().unwrap().token, ("broken".into(), Shade::Danger));
    }

    #[test]
    fn detail_describes_the_selected_row_in_plain_text() {
        let mut app = shown(fixture());
        let labels = |lines: &[DetailLine]| lines.iter().map(|l| format!("{}: {}", l.label.trim_end(), text(&l.value))).collect::<Vec<_>>();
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
        assert!(app.credential_detail(0)[5].value.iter().all(|s| s.1 == Shade::Warn), "a pending version stands out");
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        let shared = labels(&app.credential_detail(0));
        assert_eq!(shared[..3], ["secret: gh", "reach: every profile but work", "token: static"]);
        assert_eq!(shared[3], "instances: web-1  0123456789ab  approved");
        app.on_key(key(KeyCode::Down));
        let rule = labels(&app.credential_detail(0));
        assert_eq!(
            rule,
            [
                "answer: allowed for every instance of sandbox web",
                "how: you picked \"Always\" on R-AAAAAAAAAAAA",
                "scope: pr.read on o/r",
                "credential: gh",
                ": d revokes it: its calls are asked again",
            ]
        );
        app.on_key(key(KeyCode::Down));
        let answer = labels(&app.credential_detail(0));
        assert_eq!(
            answer,
            [
                "answer: denied for web-1 until revoked",
                "how: you picked \"Deny\" on R-BBBBBBBBBBBB",
                "scope: pr.write on o/r[2J",
                "secret: gh",
                "since: 2026-11-23T10:00:00Z",
                ": d revokes it: its calls are asked again",
            ]
        );
        app.on_key(key(KeyCode::Down));
        let work = app.credential_detail(0);
        assert_eq!(labels(&work)[1], "token: none stored: `devsandbox login gh@work`");
        assert_eq!(work[1].value[0].1, Shade::Warn);
        assert_eq!(work[2].value, [("in 3 days (2030-03-17T17:46:40Z)".to_string(), Shade::Warn)]);
        assert_eq!(labels(&work)[3], "instances: api  fedcba987654  not approved  (may take another credential: cannot read its config)");
        app.on_key(key(KeyCode::Down));
        let by_hand = labels(&app.credential_detail(0));
        assert_eq!(
            by_hand,
            [
                "answer: allowed for every instance of every sandbox",
                "how: written by hand in credentials.toml (edit it there)",
                "scope: issues.read",
                "profile: work",
                "credential: gh",
            ]
        );
        let mut yes = kept("R-CCCCCCCCCCCC", "gh", "web-1\u{7}", Kind::Instance);
        yes.presence = Some(PresenceAt { target: "t\u{1b}[2J".into(), route: "GET /x".into() });
        let yes = labels(&aligned(answer_detail(&yes)));
        assert_eq!(yes[..4], ["answer: allowed for web-1 until it is removed", "how: you picked \"This instance (this target)\" on R-CCCCCCCCCCCC", "scope: pr.write on o/r[2J", "target: t[2J"]);
        for l in [gh, shared, rule, answer, by_hand, yes].concat() {
            assert!(!l.chars().any(|c| c.is_control()), "{l:?}");
        }
    }

    #[test]
    fn rows_colour_names_secrets_rules_and_answers_as_the_instances_tab_and_the_cli() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Right));
        let rows = app.credential_rows();
        assert_eq!(rows[0].name, [("▾ gh".to_string(), Shade::Accent)]);
        assert_eq!(rows[1].name, [("  ".to_string(), Shade::Plain), ("shared".to_string(), Shade::Shared)]);
        assert_eq!(rows[1].instances, ("1".into(), Shade::Ok));
        let rule = &rows[2].name;
        assert_eq!((shade_of(rule, "allowed"), shade_of(rule, "sandbox web"), shade_of(rule, "pr.read on o/r")), (Shade::Ok, Shade::Plain, Shade::Plain));
        assert_eq!((shade_of(rule, "always (rule)"), shade_of(rule, "R-AAAAAAAAAAAA")), (Shade::Dim, Shade::Dim));
        let answer = &rows[3].name;
        assert_eq!((shade_of(answer, "denied"), shade_of(answer, "web-1"), shade_of(answer, "pr.write on o/r[2J")), (Shade::Danger, Shade::Name, Shade::Plain));
        assert_eq!((shade_of(answer, "until revoked"), shade_of(answer, "R-BBBBBBBBBBBB")), (Shade::Dim, Shade::Dim));
        assert_eq!(rows[4].name, [("  ".to_string(), Shade::Plain), ("@".to_string(), Shade::Dim), ("work".to_string(), Shade::Profile)]);
        assert_eq!((shade_of(&rows[5].name, "every sandbox"), shade_of(&rows[5].name, "by hand")), (Shade::Plain, Shade::Dim));
        let yes = kept("R-CCCCCCCCCCCC", "gh", "web-1", Kind::Instance);
        assert_eq!(answer_seg(&yes), ("allowed".into(), Shade::Ok));
        assert_eq!(answer_grant(&yes).until, "until web-1's rm");
    }

    #[test]
    fn detail_aligns_its_values_and_colours_them_as_the_cli() {
        let mut list = fixture();
        list[0].secrets[0].instances.push(Use { instance: "web-10".into(), version: V1.into(), approved: false, unknown: None });
        let mut app = shown(list);
        let gh = app.credential_detail(0);
        assert!(gh.iter().all(|l| l.label == format!("{:<11}  ", l.label.trim_end())), "padded to own secrets: {gh:?}");
        assert_eq!(gh[0].value[0], ("gh".to_string(), Shade::Accent));
        assert_eq!((shade_of(&gh[3].value, "@"), shade_of(&gh[3].value, "work")), (Shade::Dim, Shade::Profile));
        let approved = &gh[4].value;
        assert_eq!((shade_of(approved, "0123456789ab"), shade_of(approved, "(latest)"), shade_of(approved, "web-1")), (Shade::Dim, Shade::Ok, Shade::Name));
        assert_eq!(text(&gh[6].value), "api, web-1, web-10");
        assert_eq!((shade_of(&gh[6].value, "api"), shade_of(&gh[6].value, ",")), (Shade::Name, Shade::Plain));

        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        let shared = app.credential_detail(0);
        assert_eq!(shared[0].value, [("gh".to_string(), Shade::Shared)]);
        let (one, two) = (&shared[3], &shared[4]);
        assert_eq!((one.label.as_str(), two.label.as_str()), ("instances  ", "           "), "a continuation line: a blank label as wide");
        assert_eq!(text(&one.value), "web-1   0123456789ab  approved");
        assert_eq!(text(&two.value), "web-10  fedcba987654  not approved");
        assert_eq!((shade_of(&one.value, "web-1"), shade_of(&one.value, "0123456789ab"), shade_of(&one.value, "approved")), (Shade::Name, Shade::Dim, Shade::Ok));
        assert_eq!(shade_of(&two.value, "not approved"), Shade::Warn);

        app.on_key(key(KeyCode::Down));
        let rule = app.credential_detail(0);
        assert!(rule.iter().all(|l| l.label == format!("{:<10}  ", l.label.trim_end())), "padded to credential: {rule:?}");
        assert_eq!((shade_of(&rule[0].value, "allowed"), shade_of(&rule[1].value, "R-AAAAAAAAAAAA")), (Shade::Ok, Shade::Dim));
        assert_eq!(rule[3].value, [("gh".to_string(), Shade::Accent)], "the credential name");
        app.on_key(key(KeyCode::Down));
        let answer = app.credential_detail(0);
        assert_eq!((shade_of(&answer[0].value, "denied"), shade_of(&answer[0].value, "web-1")), (Shade::Danger, Shade::Name));
        assert_eq!(shade_of(&answer[1].value, "R-BBBBBBBBBBBB"), Shade::Dim);

        app.on_key(key(KeyCode::Down));
        let work = app.credential_detail(0);
        assert_eq!(work[0].value, [("gh".to_string(), Shade::Plain), ("@".to_string(), Shade::Dim), ("work".to_string(), Shade::Profile)]);
        assert_eq!(shade_of(&work[3].value, "(may take another credential: cannot read its config)"), Shade::Dim);
    }

    #[test]
    fn d_revokes_a_rule_or_kept_answer_after_a_confirm() {
        let mut app = shown(fixture());
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Stop allowing sandbox web pr.read on o/r?");
        assert_eq!(view.body, ["  on gh, request R-AAAAAAAAAAAA", "  its next matching call asks again"]);
        for no in [KeyCode::Char('n'), KeyCode::Esc] {
            app.on_key(key(no));
            assert!(matches!(app.modal, Modal::None));
            assert_eq!(app.take_pending_access_revoke(), None, "{no:?}: kept");
            app.on_key(key(KeyCode::Char('d')));
        }
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_access_revoke().as_deref(), Some("R-AAAAAAAAAAAA"));
        assert_eq!(app.status.as_deref(), Some("revoking: allowing sandbox web pr.read on o/r (R-AAAAAAAAAAAA)…"));

        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Stop denying web-1 pr.write on o/r[2J?", "sanitized");
        assert_eq!(view.body, ["  on gh, request R-BBBBBBBBBBBB", "  its next matching call asks again"]);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_access_revoke().as_deref(), Some("R-BBBBBBBBBBBB"));

        let mut list = fixture();
        list[0].rules[0].sandbox = None;
        list[0].secrets[0].answers = vec![kept("R-CCCCCCCCCCCC", "gh", "api", Kind::Instance)];
        let mut app = shown(list);
        app.on_key(key(KeyCode::Right));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Stop allowing every sandbox pr.read on o/r?");
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Stop allowing api pr.write on o/r[2J?");
    }

    #[test]
    fn a_secrets_rules_and_answers_line_up_in_columns() {
        let mut list = fixture();
        let mut long = kept("R-DDDDDDDDDDDD", "gh", "api-server-2", Kind::Instance);
        long.repo = None;
        list[0].secrets[0].answers.push(long);
        let mut app = shown(list);
        app.on_key(key(KeyCode::Right));
        let rows: Vec<String> = app.credential_rows()[2..5].iter().map(|r| text(&r.name)).collect();
        let col = |row: &str, needle: &str| row[..row.find(needle).unwrap_or_else(|| panic!("{needle} in {row}"))].chars().count();
        let starts = [("sandbox web", "pr.read on o/r", "always (rule)"), ("web-1", "pr.write on o/r[2J", "until revoked"), ("api-server-2", "pr.write", "until api-server-2's rm")]
            .iter()
            .zip(&rows)
            .map(|((who, scope, until), row)| (col(row, who), col(row, scope), col(row, until)))
            .collect::<Vec<_>>();
        assert_eq!(starts, [starts[0]; 3], "{rows:#?}");
        assert_eq!(starts[0], (13, 27, 47), "padded to the widest who and scope: {rows:#?}");
        assert_eq!(rows[2], "    allowed  api-server-2  pr.write            until api-server-2's rm  R-DDDDDDDDDDDD");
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
        assert_eq!(app.status.as_deref(), Some("allowing every sandbox issues.read (profile work) on gh is written by hand in credentials.toml: edit it there"));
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
