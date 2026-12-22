//! `devsandbox login <credential>` (docs/reference/credentials-cli.md): store
//! a credential's secret in the home's file store and approve the claim it
//! is for (docs/architecture/credentials/claims.md, *Versions*). Local
//! only: this host is its credentials' home.
//! The secret comes by paste, the device flow, the browser's OAuth login or
//! OpenAI's device login, per the claim's `login` (docs/architecture/credentials/login.md). The order
//! of the steps is in docs/architecture/credentials/decisions.md, *Login order*.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::ask::{Answer, Choice, Node, Style};
use crate::broker::head::Header;
use crate::credentials::claim::{self, Claim, Create, Level, Login, Pinned, Route, Scope, Slot};
use crate::credentials::SecretKey;
use crate::credentials::home::{self, Entry, Version};
use crate::credentials::oauth::{self, Clock, Http, browser, device, openai_device};
use crate::credentials::store::{Record, Secret};

pub struct Args {
    pub credential: String,
    pub feature: Option<String>,
    pub kind: Option<String>,
    pub profiles: Vec<String>,
    pub shared_secret: bool,
    pub dir: PathBuf,
    pub yes: bool,
    pub method: Option<String>,
    pub client_id: Option<String>,
    pub owner: Option<String>,
    pub broad: bool,
    pub orgs: Vec<String>,
}

pub(crate) struct Flows {
    pub http: Box<dyn Fn() -> Result<Http>>,
    pub clock: Box<dyn Clock>,
    pub browser: bool,
    pub open: Box<dyn FnMut(&str)>,
    pub browser_timeout: Duration,
    pub authority: Box<dyn Fn(&str) -> String>,
    pub for_profile: ForProfile,
}

pub(crate) type Opener = (bool, Box<dyn FnMut(&str)>);
pub(crate) type ForProfile = Box<dyn FnMut(Option<&str>, &mut dyn Term) -> Option<Opener>>;

impl Flows {
    fn host() -> Flows {
        let (browser, open) = host_opener(None, &mut Stdio);
        Flows {
            http: Box::new(Http::from_host),
            clock: Box::new(oauth::SystemClock::new()),
            browser,
            open,
            browser_timeout: browser::TIMEOUT,
            authority: Box::new(str::to_string),
            for_profile: Box::new(|profile, term| Some(host_opener(profile, term))),
        }
    }
}

fn host_opener(profile: Option<&str>, term: &mut dyn Term) -> Opener {
    let os = std::env::consts::OS;
    let profile = profile.map(str::to_string);
    let profiles = match &profile {
        Some(p) => crate::open::profiles_path().and_then(|path| crate::open::load_profiles(&path)).unwrap_or_else(|e| {
            let e = crate::open::printable(&format!("{e:#}"));
            term.show(&format!("warning: {e}; opening pages for profile `{p}` with the system opener\n"));
            crate::open::HostProfiles::new()
        }),
        None => crate::open::HostProfiles::new(),
    };
    let argv = move |url: &str| {
        crate::open::open_argv(os, profile.as_deref(), &profiles, url)
            .filter(|_| crate::open::has_display(os, |k| std::env::var_os(k)))
    };
    let browser = argv("").is_some();
    let open = Box::new(move |url: &str| {
        if let Some(argv) = argv(url) {
            let _ = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    });
    (browser, open)
}

struct TermUi<'a> {
    term: &'a mut dyn Term,
    open: &'a mut dyn FnMut(&str),
}

impl oauth::Ui for TermUi<'_> {
    fn show(&mut self, text: &str) {
        self.term.show(text);
    }

    fn open(&mut self, url: &str) {
        (self.open)(url);
    }
}

pub(crate) trait Term {
    fn tty(&self) -> bool;
    fn show(&mut self, text: &str);
    fn choose(&mut self, question: &str, choices: &[Choice], default: usize) -> Result<Answer>;
    fn review(&mut self, tree: Vec<Node>, question: &str, choices: &[Choice], default: usize) -> Result<Answer>;
    fn secret(&mut self, prompt: &str) -> Result<Secret>;
}

pub(crate) struct Stdio;

impl Term for Stdio {
    fn tty(&self) -> bool {
        std::io::stdin().is_terminal()
    }

    fn show(&mut self, text: &str) {
        eprint!("{}", styled(text, Style::stderr()));
    }

    fn choose(&mut self, question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
        crate::ask::select(question, choices, default)
    }

    fn review(&mut self, tree: Vec<Node>, question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
        crate::ask::review(tree, question, choices, default)
    }

    fn secret(&mut self, prompt: &str) -> Result<Secret> {
        let mut text = String::new();
        if self.tty() {
            let style = Style::stderr();
            eprint!("{} {}: ", style.accent("?"), style.heading(prompt));
            std::io::stderr().flush()?;
            let _echo = EchoOff::new()?;
            std::io::stdin().read_line(&mut text)?;
            eprintln!();
        } else {
            std::io::stdin().read_to_string(&mut text).context("cannot read the secret from stdin")?;
        }
        Ok(Secret::new(text))
    }
}

fn styled(text: &str, style: Style) -> String {
    const CREATE: &str = "Create the token at ";
    style
        .lines(text)
        .split_inclusive('\n')
        .map(|line| {
            if line.starts_with("approved claim version ") {
                let body = line.trim_end_matches('\n');
                format!("{}{}", style.ok(body), &line[body.len()..])
            } else if let Some(rest) = line.strip_prefix(CREATE) {
                let url = rest.trim_end_matches('\n');
                format!("{CREATE}{}{}", style.heading(url), &rest[url.len()..])
            } else {
                line.to_string()
            }
        })
        .collect()
}

struct EchoOff(libc::termios);

impl EchoOff {
    fn new() -> Result<EchoOff> {
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut term) } != 0 {
            return Err(std::io::Error::last_os_error()).context("cannot read the terminal's mode");
        }
        let saved = term;
        term.c_lflag &= !(libc::ECHO | libc::ECHONL);
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term) } != 0 {
            return Err(std::io::Error::last_os_error()).context("cannot turn the terminal's echo off");
        }
        Ok(EchoOff(saved))
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

pub(crate) fn data_dir() -> Result<std::path::PathBuf> {
    crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

pub fn login(args: Args) -> Result<()> {
    let claims = match &args.feature {
        Some(reference) => Some(feature_claims(reference)?),
        None => None,
    };
    let data = data_dir()?;
    let mut flows = Flows::host();
    let done = login_at(&data, &args, claims, &mut Stdio, &mut flows)?;
    println!("{}", crate::style::Style::stdout().ok(&done));
    Ok(())
}

fn login_profile(reach: Option<&[String]>) -> Option<String> {
    match reach? {
        [one] => Some(one.clone()),
        _ => None,
    }
}

pub(crate) fn known_at(data: &Path, state: &crate::state::State, dir: &Path) -> home::Known {
    let mut known = home::Known::of_host(data, state);
    if let Ok(config) = crate::config::Config::load(dir) {
        known.profiles.extend(config.profiles.into_keys());
    }
    known
}

fn known_profiles(host: &home::Known, entry: Option<&Entry>) -> Vec<String> {
    let mut known = host.profiles.clone();
    if let Some(e) = entry {
        known.extend(e.profiles.iter().flatten().cloned());
        known.extend(e.for_.keys().cloned());
    }
    known.into_iter().collect()
}

fn secret_profile(
    term: &mut dyn Term,
    args: &Args,
    key: &SecretKey,
    existing: Option<&Entry>,
    known: Vec<String>,
    path: &Path,
) -> Result<Option<String>> {
    let name = key.name.as_str();
    if !args.profiles.is_empty() {
        return legacy_profile(term, args, key, existing, path);
    }
    if let Some(p) = &key.profile {
        return Ok(Some(p.clone()));
    }
    if args.shared_secret {
        return Ok(None);
    }
    match known.as_slice() {
        [] => Ok(None),
        [one] => Ok(existing.filter(|e| e.for_.contains_key(one)).map(|_| one.clone())),
        many if term.tty() => {
            let mut choices: Vec<Choice> = many.iter().map(|p| Choice::new(p.as_str()).hint(format!("{name}@{p}"))).collect();
            choices.push(Choice::new("shared").hint(format!("{name}, for profiles without their own secret")));
            match term.choose(&format!("Log in `{name}` for"), &choices, 0)? {
                Answer::Picked(i) => Ok(many.get(i).cloned()),
                Answer::Cancelled => bail!("no profile picked: nothing changed"),
            }
        }
        many => Ok(unpicked_shared(term, name, many)),
    }
}

fn legacy_profile(term: &mut dyn Term, args: &Args, key: &SecretKey, existing: Option<&Entry>, path: &Path) -> Result<Option<String>> {
    let name = key.name.as_str();
    if key.profile.is_some() {
        bail!("--profile is the old spelling of `{name}@<profile>`: drop it");
    }
    if args.shared_secret {
        let when = if existing.is_some() { "" } else { " once this login makes it" };
        bail!(
            "--profile with --shared: drop --profile; the shared secret reaches the profiles in `profiles` of \
             [{}] in {}, set there{when}",
            crate::credentials::toml_key(name),
            path.display()
        );
    }
    match (args.profiles.as_slice(), existing) {
        ([one], Some(_)) => {
            term.show(&format!(
                "warning: --profile is going away: `devsandbox login {name}@{one}` logs in profile `{one}`'s secret\n"
            ));
            Ok(Some(one.clone()))
        }
        (_, Some(_)) => bail!(
            "credential `{name}` exists: its profiles are `profiles` in {}; log in one profile's secret with \
             `devsandbox login {name}@<profile>`",
            path.display()
        ),
        (list, None) => {
            let instead = match list {
                [one] => format!("`devsandbox login {name}@{one}` does the same"),
                _ => format!("log in with `devsandbox login {name} --shared`, then set `profiles` in credentials.toml"),
            };
            term.show(&format!("warning: --profile is going away: {instead}\n"));
            Ok(None)
        }
    }
}

fn unpicked_shared(term: &mut dyn Term, name: &str, known: &[String]) -> Option<String> {
    let each: Vec<String> = known.iter().map(|p| format!("`devsandbox login {name}@{p}`")).collect();
    term.show(&format!(
        "warning: several profiles here ({}) and no terminal to pick one on: logging in `{name}`'s shared secret, \
         which a future release will refuse; name the secret with {} or `devsandbox login {name} --shared`\n",
        known.join(", "),
        each.join(", ")
    ));
    None
}

fn kept_note(name: &str, entry: &Entry) -> Option<String> {
    let kept: Vec<&String> = entry.for_.keys().collect();
    let keys = kept.iter().map(|p| format!("`{name}@{p}`")).collect::<Vec<_>>().join(", ");
    let list = kept.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(", ");
    match kept.len() {
        0 => None,
        1 => Some(format!("profile {list} keeps its own secret ({keys})")),
        _ => Some(format!("profiles {list} keep their own secrets ({keys})")),
    }
}

fn feature_claims(reference: &str) -> Result<Vec<Claim>> {
    let source = crate::features::FeatureSource::parse(reference)?;
    let cwd = std::env::current_dir().context("cannot read the current dir")?;
    let feature = crate::features::resolve(&source, &cwd)?;
    if feature.metadata.credentials.is_empty() {
        bail!("feature `{reference}` claims no credential");
    }
    Ok(feature.metadata.credentials)
}

fn pick(claims: Vec<Claim>, name: &str, kind: Option<&str>) -> Result<Claim> {
    let kinds = || claims.iter().map(|c| format!("`{}`", c.kind)).collect::<Vec<_>>().join(", ");
    if let Some(kind) = kind {
        let found = kinds();
        return claims
            .into_iter()
            .find(|c| c.kind == kind)
            .with_context(|| format!("the feature claims no `{kind}` credential (it claims {found})"));
    }
    if claims.len() == 1 {
        return Ok(claims.into_iter().next().expect("one claim"));
    }
    let found = kinds();
    claims
        .into_iter()
        .find(|c| c.kind == name)
        .with_context(|| format!("the feature claims {found}: pass --kind to pick the one `{name}` is for"))
}

fn method_name(login: &Login) -> &'static str {
    match login {
        Login::Paste { .. } => "paste",
        Login::Device { .. } | Login::OpenaiDevice { .. } => "device",
        Login::Browser { .. } => "browser",
        Login::GithubAppManifest {} => "github-app-manifest",
    }
}

fn needs_client_id(login: &Login) -> bool {
    matches!(login, Login::Device { client_id: None, .. } | Login::Browser { client_id: None, register_url: None, .. })
}

fn client_id_required(login: &Login, kind: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "the `{kind}` claim's {} login names no OAuth app: pass --client-id <your app's client id>",
        method_name(login)
    )
}

fn fits(login: &Login, broad: bool) -> bool {
    login.broad() == broad || matches!(login, Login::Paste { .. })
}

const TTY_ORDER: [&str; 3] = ["device", "browser", "paste"];
const PIPED_ORDER: [&str; 3] = ["paste", "device", "browser"];

fn usable<'a>(logins: &'a [Login], order: &[&str], client_id: bool, broad: bool, browser: bool) -> Vec<&'a Login> {
    order
        .iter()
        .filter(|m| browser || **m != "browser")
        .filter_map(|m| logins.iter().find(|l| fits(l, broad) && method_name(l) == *m && takes(l, client_id)))
        .collect()
}

fn takes(login: &Login, client_id: bool) -> bool {
    match client_id {
        true => !takes_no_client_id(login),
        false => !needs_client_id(login),
    }
}

fn choose<'a>(
    logins: &'a [Login],
    wanted: Option<&str>,
    client_id: bool,
    broad: bool,
    tty: bool,
    browser: bool,
    kind: &str,
) -> Result<&'a Login> {
    if logins.is_empty() {
        bail!("the `{kind}` claim has no secret to log in (no `inject` slot)");
    }
    let fit = |l: &&Login| fits(l, broad);
    let listed = || {
        let mut names: Vec<&str> = logins.iter().filter(fit).map(method_name).collect();
        names.dedup();
        names.join(", ")
    };
    let find = |m: &str| logins.iter().filter(fit).find(|l| method_name(l) == m);
    if let Some(m) = wanted {
        let l = find(m).with_context(|| match logins.iter().any(|l| method_name(l) == m) {
            true if broad => format!("the `{kind}` claim's {m} login isn't broad: drop --broad, or log in by {}", listed()),
            true => format!(
                "the `{kind}` claim's {m} login is broad (its token reaches every repo your account can access): \
                 pass --broad for a new broad credential"
            ),
            false => format!("the `{kind}` claim logs in by {}, not {m}", listed()),
        })?;
        if needs_client_id(l) && !client_id {
            return Err(client_id_required(l, kind));
        }
        return Ok(l);
    }
    let order: &[&str] = if tty { &TTY_ORDER } else { &PIPED_ORDER };
    if let Some(l) = usable(logins, order, client_id, broad, browser).first() {
        return Ok(l);
    }
    if let Some(l) = order.iter().filter_map(|m| find(m)).find(|l| needs_client_id(l) && !client_id) {
        return Err(client_id_required(l, kind));
    }
    if find("browser").is_some() {
        bail!("the `{kind}` claim logs in by {}: no browser opens here (pass --method browser to try anyway)", listed());
    }
    if let Some(l) = order.iter().filter_map(|m| find(m)).find(|l| client_id && takes_no_client_id(l)) {
        return Ok(l);
    }
    if broad {
        bail!("the `{kind}` claim has no broad login");
    }
    if logins.iter().any(Login::broad) && listed().is_empty() {
        bail!("the `{kind}` claim's only logins are broad (their token reaches every repo your account can access): pass --broad");
    }
    bail!("the `{kind}` claim logs in by {}: {}", listed(), crate::NOT_SUPPORTED_YET)
}

fn offered(logins: &[Login], client_id: bool, broad: bool, browser: bool, owner: bool) -> Vec<&Login> {
    let page = |l: &Login| matches!(l, Login::Paste { create: Some(_), .. }) && !broad;
    let mut offered = usable(logins, &TTY_ORDER, client_id, broad, browser);
    offered.retain(|l| !owner || page(l));
    offered
}

fn method_choice(login: &Login) -> Choice {
    let hint = match login {
        Login::Device { .. } | Login::OpenaiDevice { .. } => "enter a code on the provider's page".to_string(),
        Login::Browser { .. } => "sign in in this host's browser".to_string(),
        Login::Paste { hint: Some(hint), .. } => format!("paste {hint}"),
        Login::Paste { hint: None, .. } => "paste a token".to_string(),
        Login::GithubAppManifest {} => unreachable!("never usable"),
    };
    let name = method_name(login);
    Choice::new(name).hint(crate::open::printable(&hint)).hotkey(name.chars().next().expect("a name"))
}

fn pick_method<'a>(term: &mut dyn Term, name: &str, offered: &[&'a Login], picked: &'a Login) -> Result<&'a Login> {
    if offered.len() < 2 {
        return Ok(picked);
    }
    let choices: Vec<Choice> = offered.iter().map(|l| method_choice(l)).collect();
    let default = offered.iter().position(|l| std::ptr::eq(*l, picked)).unwrap_or(0);
    match term.choose(&format!("Log in `{name}` by"), &choices, default)? {
        Answer::Picked(i) => Ok(offered[i]),
        Answer::Cancelled => bail!("no login method picked: nothing changed"),
    }
}

fn takes_no_client_id(login: &Login) -> bool {
    matches!(login, Login::Paste { .. } | Login::OpenaiDevice { .. })
}

fn check_client_id(id: &str) -> Result<()> {
    if id.is_empty() || id.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("--client-id must be non-empty, no whitespace");
    }
    Ok(())
}

fn check_owner(owner: &str) -> Result<()> {
    if owner.is_empty() || owner.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("--owner must be non-empty, no whitespace");
    }
    Ok(())
}

fn org_slugs(flags: &[String]) -> Result<Vec<String>> {
    let mut slugs: Vec<String> = Vec::new();
    for slug in flags {
        let segment = !slug.is_empty() && slug.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if !segment {
            bail!("--org `{}`: a slug is one segment of letters, digits, `_` and `-`", crate::open::printable(slug));
        }
        if crate::broker::orgs::is_id(slug) {
            bail!("--org `{slug}`: that's an org id; name the org by its slug");
        }
        if !slugs.iter().any(|s| s.eq_ignore_ascii_case(slug)) {
            slugs.push(slug.clone());
        }
    }
    Ok(slugs)
}

const TOKEN_NAME_MAX: usize = 40;

fn create_url(
    create: &Create,
    scopes: &BTreeMap<String, Scope>,
    max: Option<&[String]>,
    name: &str,
    profiles: Option<&[String]>,
    owner: Option<&str>,
) -> String {
    let title: String = format!("devsandbox {name}").chars().take(TOKEN_NAME_MAX).collect();
    let description = match profiles {
        Some(p) => format!("devsandbox credential {name}, profiles: {}", p.join(", ")),
        None => format!("devsandbox credential {name}, every profile"),
    };
    let mut params = vec![("name", title.as_str()), ("description", description.as_str())];
    if let Some(owner) = owner {
        params.push(("target_name", owner));
    }
    let mut levels: BTreeMap<&str, Level> = BTreeMap::new();
    if create.permissions {
        let granted = scopes.iter().filter(|(s, _)| max.is_none_or(|m| m.contains(s)));
        for (p, l) in granted.flat_map(|(_, scope)| &scope.permissions) {
            let at = levels.entry(p.as_str()).or_insert(*l);
            *at = (*at).max(*l);
        }
    }
    params.extend(levels.iter().map(|(p, l)| (*p, l.as_str())));
    format!("{}?{}", create.url, oauth::form_encode(&params))
}

fn dial(url: &str, authority: &dyn Fn(&str) -> String) -> String {
    match url.strip_prefix("https://").and_then(|rest| rest.split_once('/')) {
        Some((host, path)) => format!("https://{}/{path}", authority(host)),
        None => url.to_string(),
    }
}

fn obtain(
    login: &Login,
    pinned: &Pinned,
    name: &str,
    page: Option<&str>,
    args: &Args,
    term: &mut dyn Term,
    flows: &mut Flows,
) -> Result<Record> {
    let client = |claims: &Option<String>| {
        args.client_id.clone().or_else(|| claims.clone()).expect("choose requires --client-id when the claim has none")
    };
    match login {
        Login::Paste { hint, .. } => {
            if let Some(url) = page
                && term.tty()
            {
                let mut text = format!("Create the token at {}\n  select the repositories it reaches", crate::open::printable(url));
                if let Some(owner) = &args.owner {
                    let owner = crate::open::printable(owner);
                    text.push_str(&format!("; check its resource owner is {owner} (the page may show {owner} yet create it under your user)"));
                }
                text.push('\n');
                term.show(&text);
                if oauth::openable(url) {
                    (flows.open)(url);
                }
            }
            let secret = term.secret(&match hint {
                Some(hint) => format!("Paste {hint} for `{name}`"),
                None => format!("Paste the `{name}` secret"),
            })?;
            let secret = Secret::new(secret.expose().trim().to_string());
            if secret.expose().is_empty() {
                bail!("no secret given: nothing changed");
            }
            Ok(Record::token(secret))
        }
        Login::Device { client_id, device_url, token_url, scope, .. } => {
            let http = (flows.http)()?;
            let client_id = client(client_id);
            let at = device::Endpoints { client_id: &client_id, device_url, token_url, scope: scope.as_deref() };
            let mut ui = TermUi { term, open: &mut *flows.open };
            Ok(Record::OAuth(device::login(&http, &at, &mut *flows.clock, &mut ui)?))
        }
        Login::Browser { client_id, authorize_url, token_url, register_url, scope, resource, metadata, .. } => {
            let http = (flows.http)()?;
            let client = match (args.client_id.as_ref().or(client_id.as_ref()), register_url) {
                (Some(id), _) => browser::Client::Fixed(id),
                (None, Some(url)) => browser::Client::Register(url),
                (None, None) => unreachable!("choose requires --client-id when the claim has none"),
            };
            let at = browser::Endpoints {
                client,
                authorize_url,
                token_url,
                scope: scope.as_deref(),
                resource: resource.as_deref(),
                metadata: metadata.as_deref(),
            };
            let mut ui = TermUi { term, open: &mut *flows.open };
            Ok(Record::OAuth(browser::login(&http, &at, flows.browser_timeout, &mut *flows.clock, &mut ui)?))
        }
        Login::OpenaiDevice { page } => {
            let (brokered, device) = pinned
                .brokered
                .as_ref()
                .and_then(|b| Some((b, b.device.as_ref()?)))
                .context("the claim's `openai-device` login has no `brokered.device` to run")?;
            let at = openai_device::Endpoints { brokered, device, page };
            let http = (flows.http)()?;
            let authority = &*flows.authority;
            let mut ui = TermUi { term, open: &mut *flows.open };
            Ok(Record::OAuth(openai_device::login(&http, &at, &|url| dial(url, authority), &mut *flows.clock, &mut ui)?))
        }
        Login::GithubAppManifest {} => unreachable!("choose never picks it"),
    }
}

#[derive(Debug, PartialEq)]
enum Checked {
    Refused,
    Valid { shows: Option<String>, expires_at: Option<u64> },
    Unknown(String),
}

fn check_request(pinned: &Pinned, token: &str, authority: &dyn Fn(&str) -> String) -> Option<(&'static str, String, Vec<Header>, bool)> {
    let Some(Route::Http { method, path }) = &pinned.check else { return None };
    let (url, headers, private) = credentialed(pinned, path, token, authority)?;
    Some((method.as_str(), url, headers, private))
}

fn credentialed(pinned: &Pinned, path: &str, token: &str, authority: &dyn Fn(&str) -> String) -> Option<(String, Vec<Header>, bool)> {
    let slot = pinned.inject.first()?;
    let upstream = pinned.upstreams.first()?;
    let mut path = path.to_string();
    let mut headers = Vec::new();
    match slot {
        Slot::Header { name, .. } => headers.push(Header { name: name.clone(), value: Vec::new() }),
        Slot::Basic { .. } => headers.push(Header { name: "Authorization".into(), value: Vec::new() }),
        Slot::Query { param } => {
            path.push(if path.contains('?') { '&' } else { '?' });
            path.push_str(param);
            path.push('=');
        }
    }
    crate::broker::policy::inject(&mut headers, &mut path, slot, token);
    let url = format!("https://{}{path}", authority(&upstream.host));
    Some((url, headers, upstream.private))
}

fn read_check(pinned: &Pinned, status: u16, headers: &[Header], body: &[u8]) -> Checked {
    match status {
        401 => Checked::Refused,
        200..=299 => {
            let shows = pinned.check_shows.as_deref().and_then(|field| {
                let doc: serde_json::Value = serde_json::from_slice(body).ok()?;
                doc.get(field)?.as_str().filter(|s| !s.is_empty()).map(String::from)
            });
            let headers = headers.iter().map(|h| (h.name.as_str(), h.value.as_slice()));
            let expires_at = crate::credentials::tokens::captured(pinned.tokens.as_ref(), headers, None);
            Checked::Valid { shows, expires_at }
        }
        _ => Checked::Unknown(format!("it answered {status}")),
    }
}

fn check_token(pinned: &Pinned, token: &str, flows: &Flows) -> Option<Checked> {
    let (method, url, headers, private) = check_request(pinned, token, &*flows.authority)?;
    let answer = (flows.http)().and_then(|http| http.fetch(method, &url, &headers, private));
    Some(match answer {
        Ok((status, headers, body)) => read_check(pinned, status, &headers, &body),
        Err(e) => Checked::Unknown(format!("{e:#}")),
    })
}

#[derive(Debug, PartialEq)]
enum OrgChecked {
    Reachable,
    Unreachable(u16),
    Refused,
    Unknown(String),
}

fn read_org(orgs: &claim::Orgs, status: u16, body: &[u8]) -> OrgChecked {
    match status {
        401 => OrgChecked::Refused,
        403 | 404 => OrgChecked::Unreachable(status),
        200..=299 if crate::broker::orgs::parse_id(body, &orgs.id).is_some() => OrgChecked::Reachable,
        200..=299 => OrgChecked::Unknown(format!("its answer names no `{}`", orgs.id)),
        _ => OrgChecked::Unknown(format!("it answered {status}")),
    }
}

fn check_org(pinned: &Pinned, orgs: &claim::Orgs, slug: &str, token: &str, flows: &Flows) -> OrgChecked {
    let Some(path) = crate::broker::orgs::resolve_path(orgs, slug) else {
        unreachable!("org_slugs keeps only one-segment slugs")
    };
    let Some((url, headers, private)) = credentialed(pinned, &path, token, &*flows.authority) else {
        return OrgChecked::Unknown("the claim has no upstream or `inject` slot".into());
    };
    match (flows.http)().and_then(|http| http.fetch("GET", &url, &headers, private)) {
        Ok((status, _, body)) => read_org(orgs, status, &body),
        Err(e) => OrgChecked::Unknown(format!("{e:#}")),
    }
}

pub(crate) fn login_at(
    data: &Path,
    args: &Args,
    claims: Option<Vec<Claim>>,
    term: &mut dyn Term,
    flows: &mut Flows,
) -> Result<String> {
    let key = SecretKey::parse(&args.credential)?;
    let name = key.name.as_str();
    if let Some(k) = &args.kind {
        crate::credentials::check_name_of(name, k)?;
    }
    if let Some(p) = &key.profile
        && args.shared_secret
    {
        bail!("`{key}` is profile `{p}`'s secret, --shared `{name}`'s shared one: pass one of them");
    }
    for p in &args.profiles {
        crate::config::check_profile_name(p)?;
    }
    let path = home::path(data);
    let home_now = home::load(&path)?;
    let existing = home_now.get(name).cloned();
    let orgs = org_slugs(&args.orgs)?;
    if let Some(id) = &args.client_id {
        check_client_id(id)?;
    }
    if let Some(owner) = &args.owner {
        check_owner(owner)?;
    }
    if existing.is_some() && !orgs.is_empty() {
        bail!("credential `{name}` exists: its orgs are `orgs` in {}", path.display());
    }
    match &existing {
        Some(e) if e.broad && !args.broad => bail!(
            "credential `{name}` is broad (`broad` in {}): its token reaches every repo your account can access; \
             log in to it with --broad",
            path.display()
        ),
        Some(e) if !e.broad && args.broad => bail!(
            "credential `{name}` exists and isn't broad: --broad makes a new credential (`broad` in {})",
            path.display()
        ),
        _ => {}
    }
    let builtin_kind = args.kind.as_deref().or(existing.as_ref().map(|e| e.kind.as_str())).unwrap_or(name);
    let mut heads = Vec::new();
    let (candidate, builtin) = match claims {
        Some(claims) => {
            let claim = pick(claims, name, args.kind.as_deref())?;
            heads.extend(claim.wiring.phantom.prefix.clone());
            (Some(Version::of(&claim)), crate::credentials::builtin::is_builtin(&claim.kind))
        }
        None => match crate::credentials::builtin::by_kind(builtin_kind).filter(|b| existing.as_ref().is_none_or(|e| e.kind == b.kind)) {
            Some(b) => (Some(Version::of(b)), true),
            None => (pending_one(name, existing.as_ref(), &path)?, false),
        },
    };
    let kind = match (&candidate, &existing) {
        (Some(c), _) => c.view()?.kind,
        (None, Some(e)) => e.kind.clone(),
        (None, None) => unreachable!("pending_one refuses a missing entry"),
    };
    if let Some(e) = &existing
        && e.kind != kind
    {
        bail!("credential `{name}` is a `{}` credential, not `{kind}`", e.kind);
    }
    if let Some(k) = &args.kind
        && *k != kind
    {
        bail!("credential `{name}` is a `{kind}` credential, not `{k}`");
    }
    crate::credentials::check_name_of(name, &kind)?;

    let deciding = match (&candidate, existing.as_ref().and_then(Entry::latest_approved)) {
        (Some(c), _) => c,
        (None, Some(v)) => v,
        (None, None) => unreachable!("pending_one refuses an entry with nothing approved"),
    };
    let shown = deciding.view()?;
    let (_, pinned) = claim::from_canonical(&deciding.claim)?;
    if args.broad && pinned.tokens.as_ref().is_none_or(|t| t.broad.is_empty()) {
        bail!("the `{kind}` claim takes no broad token (no `tokens.broad`): --broad changes nothing");
    }
    if !orgs.is_empty() && pinned.orgs.is_none() {
        bail!("the `{kind}` claim has no org fence: --org changes nothing");
    }
    if args.method.is_some() {
        let named = choose(&pinned.login, args.method.as_deref(), args.client_id.is_some(), args.broad, term.tty(), false, &kind)?;
        check_flags_fit(named, args, &kind)?;
    }

    let state = crate::state::State::load_at(&data.join("state.toml")).unwrap_or_default();
    let host = known_at(data, &state, &args.dir);
    let known = known_profiles(&host, existing.as_ref());
    let in_use = home::Known { profiles: known.iter().cloned().collect(), profileless: host.profileless };
    let target = match secret_profile(term, args, &key, existing.as_ref(), known, &path)? {
        Some(p) => home::login_target(&home_now, &kind, Some(name), Some(&p), &in_use)?,
        None => home::Target {
            key: SecretKey::shared(name),
            expect: if existing.is_some() { home::Expect::Replace } else { home::Expect::New },
            profiles: (!args.profiles.is_empty()).then(|| args.profiles.clone()),
        },
    };
    if target.key.profile.is_none()
        && let Some(note) = existing.as_ref().and_then(|e| kept_note(name, e))
    {
        term.show(&format!("note: {note}\n"));
    }
    let reach: Option<Vec<String>> = match (&target.key.profile, &existing) {
        (Some(p), _) => Some(vec![p.clone()]),
        (None, Some(e)) => e.profiles.clone().map(|mut list| {
            list.retain(|p| !e.for_.contains_key(p));
            list
        }),
        (None, None) => target.profiles.clone(),
    };
    if let Some((browser, open)) = (flows.for_profile)(login_profile(reach.as_deref()).as_deref(), term) {
        flows.browser = browser;
        flows.open = open;
    }
    let secret = target.key.to_string();
    let login =
        choose(&pinned.login, args.method.as_deref(), args.client_id.is_some(), args.broad, term.tty(), flows.browser, &kind)?;
    check_flags_fit(login, args, &kind)?;
    let page_of = |login: &Login| match login {
        Login::Paste { create: Some(create), .. } if !args.broad => {
            let max = existing.as_ref().and_then(|e| e.max.as_deref());
            Some(create_url(create, &pinned.scopes, max, name, reach.as_deref(), args.owner.as_deref()))
        }
        _ => None,
    };
    let approving = candidate
        .as_ref()
        .filter(|c| existing.as_ref().and_then(|e| e.approved_claim(&c.version)).is_none());
    if let Some(c) = approving.filter(|_| !builtin) {
        approve_or_refuse(term, args.yes, shown.fold(c.short()), &format!("Approve this claim for `{name}`?"))?;
    }
    if args.broad && existing.is_none() {
        term.show(&format!(
            "warning: `{name}` is broad: its token reaches every repo your account can access. The broker refuses writes \
             outside an instance's repo fence and hides private repos outside it from GraphQL and search reads; \
             counts still include hidden ones, and secret gists are read by id.\n"
        ));
        approve_or_refuse(term, args.yes, Vec::new(), &format!("Make `{name}` a broad credential?"))?;
    }
    let login = match &args.method {
        None if term.tty() => {
            let offered = offered(&pinned.login, args.client_id.is_some(), args.broad, flows.browser, args.owner.is_some());
            pick_method(term, &secret, &offered, login)?
        }
        _ => login,
    };
    let page = page_of(login);
    let note = crate::credentials::builtin::by_kind(&kind).filter(|_| builtin).and_then(|b| b.pinned.note.as_ref());
    if let Some(note) = note {
        term.show(&format!("note: {}\n", crate::open::printable(note)));
    }

    let record = obtain(login, &pinned, &secret, page.as_deref(), args, term, flows)?;
    let known: Vec<String> = state.instances.values().flat_map(|i| &i.claims).flat_map(|c| c.phantoms().map(String::from)).collect();
    if crate::credentials::instance::looks_like_phantom(record.access_token().expose(), &heads, &known) {
        bail!("that's a sandbox's placeholder (a phantom), not a token: log in with the real one; nothing changed");
    }
    crate::credentials::tokens::check_accepted(pinned.tokens.as_ref(), record.access_token().expose(), &kind, args.broad)?;
    let host = pinned.upstreams.first().map_or("", |u| u.host.as_str());
    let (whose, expires_at) = match check_token(&pinned, record.access_token().expose(), flows) {
        None => (None, None),
        Some(Checked::Refused) => bail!("the token was refused by {host} (401): nothing changed"),
        Some(Checked::Unknown(why)) => {
            term.show(&format!("warning: cannot check the token, stored unchecked: {}\n", crate::open::printable(&why)));
            (None, None)
        }
        Some(Checked::Valid { shows, expires_at }) => (shows, expires_at.filter(|_| matches!(record, Record::Static { .. }))),
    };
    if let Some(fence) = &pinned.orgs {
        for slug in &orgs {
            match check_org(&pinned, fence, slug, record.access_token().expose(), flows) {
                OrgChecked::Reachable => {}
                OrgChecked::Unreachable(status) => bail!("org `{slug}` isn't reachable with this token ({status}): nothing changed"),
                OrgChecked::Refused => bail!("the token was refused by {host} (401): nothing changed"),
                OrgChecked::Unknown(why) => term.show(&format!(
                    "warning: cannot check org `{slug}`, stored unchecked: {}\n",
                    crate::open::printable(&why)
                )),
            }
        }
    }
    let approve = match approving {
        Some(c) if builtin => home::Approve::Builtin(&c.claim),
        Some(c) => home::Approve::Version(c),
        None => home::Approve::Nothing,
    };
    let fresh = Entry { broad: args.broad, orgs: orgs.clone(), ..Entry::new(&kind, target.profiles.clone()) };
    let login = home::Login { kind: &kind, fresh, expect: target.expect, expires_at, approve, confirmed: None };
    let approved = home::store_login(data, &target.key, &record, login)?;
    if existing.as_ref().is_none_or(|e| e.orgs.is_empty()) && orgs.is_empty() && pinned.orgs.is_some() {
        term.show(&format!("note: {}\n", no_orgs_note(name, &path)));
    }
    let whose = whose.map(|w| format!(" as {}", crate::open::printable(&w))).unwrap_or_default();
    let done = format!("logged in `{}` ({kind}){whose}", target.key);
    let added = match (target.expect, target.profiles.as_deref()) {
        (home::Expect::Add, _) => ": profile secret added".to_string(),
        (home::Expect::New, Some([only])) => format!(", for profile `{only}` only"),
        _ => String::new(),
    };
    Ok(match (approved, approving) {
        (true, Some(c)) if builtin => format!("{done}{added}; built-in claim version {} recorded", c.short()),
        (true, Some(c)) => format!("{done}{added}; claim version {} approved", c.short()),
        _ if target.expect == home::Expect::Add => format!("{done}{added}"),
        _ => format!("{done}: secret replaced"),
    })
}

fn check_flags_fit(login: &Login, args: &Args, kind: &str) -> Result<()> {
    if args.client_id.is_some() {
        match login {
            Login::Paste { .. } => bail!("--client-id is for the device and browser logins, not paste"),
            Login::OpenaiDevice { .. } => {
                bail!("--client-id is for the device and browser logins naming no app: the `{kind}` claim's device login is OpenAI's, with the claim's client")
            }
            _ => {}
        }
    }
    let page = matches!(login, Login::Paste { create: Some(_), .. }) && !args.broad;
    if args.owner.is_some() && !page {
        bail!("--owner is for a paste login that opens a token page; the `{kind}` claim's {} login has none", method_name(login));
    }
    Ok(())
}

pub(crate) fn no_orgs_note(name: &str, path: &Path) -> String {
    format!(
        "`{name}` names no orgs, so the broker refuses its org routes until `orgs` is set in {} \
         (or log in again as a new credential with --org)",
        path.display()
    )
}

fn pending_one(name: &str, entry: Option<&Entry>, path: &Path) -> Result<Option<Version>> {
    let Some(entry) = entry else {
        bail!(
            "no credential `{name}` in {}: name the feature whose claim it is for \
             (`devsandbox login {name} --feature <ref>`)",
            path.display()
        );
    };
    match entry.pending.as_slice() {
        [] if entry.approved.is_empty() => bail!(
            "credential `{name}` has no claim version, approved or pending: name the feature whose claim it is for \
             (`devsandbox login {name} --feature <ref>`)"
        ),
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        many => bail!(
            "credential `{name}` has {} pending claim versions ({}): pass --feature, or approve one with \
             `devsandbox access approve {name} --version <v>`",
            many.len(),
            many.iter().map(Version::short).collect::<Vec<_>>().join(", ")
        ),
    }
}

pub(crate) fn approve_or_refuse(term: &mut dyn Term, yes: bool, tree: Vec<Node>, question: &str) -> Result<()> {
    if yes || !term.tty() {
        term.show(&plain_review(tree));
        if yes {
            return Ok(());
        }
        bail!("no terminal to confirm on: pass --yes to approve");
    }
    if !approved(term, tree, question)? {
        bail!("not approved: nothing changed");
    }
    Ok(())
}

pub(crate) fn plain_review(tree: Vec<Node>) -> String {
    crate::ask::fold::Fold::new(tree).plain_lines(Style::plain()).iter().map(|l| format!("{l}\n")).collect()
}

pub(crate) fn approved(term: &mut dyn Term, tree: Vec<Node>, question: &str) -> Result<bool> {
    let choices = [Choice::new("Approve").hotkey('a'), Choice::new("Refuse").hotkey('r')];
    let answer = if tree.is_empty() { term.choose(question, &choices, 1)? } else { term.review(tree, question, &choices, 1)? };
    Ok(answer == Answer::Picked(0))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::credentials::home::Home;
    use crate::credentials::home::tests::sentry;
    use crate::credentials::store::Store;
    use std::path::PathBuf;

    pub(crate) const ESC: &str = "<esc>";

    pub(crate) struct Script {
        pub tty: bool,
        pub answers: Vec<String>,
        pub secret: Option<String>,
        pub shown: String,
        pub asked: Vec<(Vec<Choice>, usize)>,
        pub prompts: Vec<String>,
    }

    impl Script {
        pub(crate) fn new(tty: bool, answers: &[&str], secret: Option<&str>) -> Script {
            Script {
                tty,
                answers: answers.iter().map(|a| a.to_string()).collect(),
                secret: secret.map(String::from),
                shown: String::new(),
                asked: Vec::new(),
                prompts: Vec::new(),
            }
        }
    }

    impl Term for Script {
        fn tty(&self) -> bool {
            self.tty
        }
        fn show(&mut self, text: &str) {
            self.shown.push_str(text);
        }
        fn choose(&mut self, question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
            assert!(default < choices.len(), "the default is a choice");
            self.shown.push_str(question);
            self.asked.push((choices.to_vec(), default));
            let answer = self.answers.remove(0);
            if answer == ESC {
                return Ok(Answer::Cancelled);
            }
            let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
            let i = labels.iter().position(|l| *l == answer);
            Ok(Answer::Picked(i.unwrap_or_else(|| panic!("`{answer}` isn't one of {labels:?}"))))
        }
        fn review(&mut self, tree: Vec<Node>, question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
            for line in crate::ask::fold::Fold::new(tree).plain_lines(Style::plain()) {
                self.shown.push_str(&line);
                self.shown.push('\n');
            }
            self.choose(question, choices, default)
        }
        fn secret(&mut self, prompt: &str) -> Result<Secret> {
            self.prompts.push(prompt.to_string());
            Ok(Secret::new(self.secret.take().expect("one secret read")))
        }
    }

    pub(crate) fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-login-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    pub(crate) fn offline() -> Flows {
        Flows {
            http: Box::new(|| bail!("no network in this test")),
            clock: Box::new(oauth::SystemClock::new()),
            browser: false,
            open: Box::new(|_| {}),
            browser_timeout: Duration::from_secs(1),
            authority: Box::new(str::to_string),
            for_profile: Box::new(|_, _| None),
        }
    }

    fn login_at(data: &Path, args: &Args, claims: Option<Vec<Claim>>, term: &mut dyn Term) -> Result<String> {
        super::login_at(data, args, claims, term, &mut offline())
    }

    pub(crate) fn no_config() -> PathBuf {
        std::env::temp_dir().join("dsv-login-no-config")
    }

    fn args(name: &str) -> Args {
        Args {
            credential: name.into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: no_config(),
            yes: false,
            method: None,
            client_id: None,
            owner: None,
            broad: false,
            orgs: Vec::new(),
        }
    }

    fn other(kind: &str) -> Claim {
        let mut c = sentry();
        c.kind = kind.into();
        c
    }

    #[test]
    fn pages_open_in_the_credentials_only_profile() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(login_profile(Some(&names(&["work"]))), Some("work".into()));
        assert_eq!(login_profile(Some(&names(&["work", "oss"]))), None, "several");
        assert_eq!(login_profile(None), None, "every profile");
    }

    #[test]
    fn picks_by_kind_then_the_only_one_then_the_name() {
        assert_eq!(pick(vec![sentry()], "sentry-work", None).unwrap().kind, "sentry");
        let two = || vec![sentry(), other("github")];
        assert_eq!(pick(two(), "x", Some("github")).unwrap().kind, "github");
        assert_eq!(pick(two(), "github", None).unwrap().kind, "github");
        let err = pick(two(), "x", None).unwrap_err().to_string();
        assert!(err.contains("claims `sentry`, `github`: pass --kind"), "{err}");
        let err = pick(two(), "x", Some("npm")).unwrap_err().to_string();
        assert!(err.contains("no `npm` credential"), "{err}");
    }

    #[test]
    fn first_login_approves_the_feature_claim_and_stores_the_secret() {
        let data = temp("first");
        let mut a = args("sentry-work");
        a.profiles = vec!["work".into()];
        a.method = Some("paste".into());
        let mut term = Script::new(true, &["Approve"], Some("tok-1\n"));
        let done = login_at(&data, &a, Some(vec![sentry()]), &mut term).unwrap();
        assert!(done.contains("claim version") && done.contains("approved"), "{done}");
        assert!(term.shown.contains("claim `sentry` (intercept)"), "{}", term.shown);
        assert_eq!(Store::in_data(&data).token_now("sentry-work").unwrap().unwrap().expose(), "tok-1");
        let h = home::load(&home::path(&data)).unwrap();
        let e = &h["sentry-work"];
        assert_eq!(e.kind, "sentry");
        assert_eq!(e.profiles.as_deref(), Some(&["work".to_string()][..]));
        assert_eq!(e.approved_claim(&sentry().version()), Some(sentry().canonical().as_str()));

        let mut term = Script::new(false, &[], Some("tok-2"));
        let done = login_at(&data, &args("sentry-work"), Some(vec![sentry()]), &mut term).unwrap();
        assert!(done.ends_with("secret replaced"), "{done}");
        assert!(term.shown.starts_with("warning: cannot check the token, stored unchecked: no network in this test\nnote: `sentry-work` names no orgs"), "{}", term.shown);
        let at = home::Broken { at: "2026-11-21T10:00:00Z".into(), reason: "refused".into() };
        home::mark_broken(&home::path(&data), &crate::credentials::SecretKey::shared("sentry-work"), at).unwrap();
        let mut term = Script::new(false, &[], Some("tok-3"));
        login_at(&data, &args("sentry-work"), None, &mut term).unwrap();
        assert_eq!(Store::in_data(&data).token_now("sentry-work").unwrap().unwrap().expose(), "tok-3");
        assert_eq!(home::load(&home::path(&data)).unwrap(), h, "the entry untouched");
        a.profiles.push("oss".into());
        let err = login_at(&data, &a, None, &mut Script::new(false, &[], Some("x"))).unwrap_err().to_string();
        assert!(err.contains("its profiles are `profiles` in") && err.ends_with("`devsandbox login sentry-work@<profile>`"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    const OAT: &str = "sk-ant-oat01-real-token";

    fn anthropic() -> &'static Claim {
        crate::credentials::builtin::by_kind("anthropic").unwrap()
    }

    #[track_caller]
    fn logged_in_builtin(data: &Path, name: &str, term: &Script) {
        assert!(!term.shown.contains("claim `anthropic`") && !term.shown.contains("Approve"), "no review, no question: {}", term.shown);
        assert!(term.shown.contains("note: pasted, only the token `claude setup-token` prints lasts (a year, inference only)"), "{}", term.shown);
        assert!(term.shown.contains("terms allow it only in Claude Code"), "{}", term.shown);
        let e = &home::load(&home::path(data)).unwrap()[name];
        assert_eq!(e.kind, "anthropic");
        assert_eq!(e.approved_claim(&anthropic().version()), Some(anthropic().canonical().as_str()));
        assert!(e.pending.is_empty());
        assert_eq!(Store::in_data(data).token_now(name).unwrap().unwrap().expose(), OAT);
    }

    #[test]
    fn a_builtin_is_logged_in_by_its_kind_without_an_approval() {
        let data = temp("builtin");
        let mut term = Script::new(false, &[], Some(OAT));
        let done = login_at(&data, &args("anthropic"), None, &mut term).unwrap();
        assert!(done.contains("logged in `anthropic` (anthropic); built-in claim version") && done.ends_with("recorded"), "{done}");
        logged_in_builtin(&data, "anthropic", &term);
        let mut term = Script::new(true, &[], Some(OAT));
        assert!(login_at(&data, &args("anthropic"), None, &mut term).unwrap().ends_with("secret replaced"));

        let mut work = args("anthropic-work");
        work.kind = Some("anthropic".into());
        let mut term = Script::new(true, &[], Some(OAT));
        login_at(&data, &work, None, &mut term).unwrap();
        logged_in_builtin(&data, "anthropic-work", &term);
        let mut term = Script::new(false, &[], Some(OAT));
        login_at(&data, &args("anthropic-work"), None, &mut term).unwrap();
        assert!(!term.shown.contains("Approve"), "{}", term.shown);

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/claude-code");
        let claims = feature_claims(fixture.to_str().unwrap()).unwrap();
        let mut term = Script::new(false, &[], Some(OAT));
        login_at(&data, &args("claude"), Some(claims), &mut term).unwrap();
        logged_in_builtin(&data, "claude", &term);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_builtin_paste_takes_only_an_oauth_token_and_never_a_phantom() {
        let data = temp("builtin-paste");
        let phantom = crate::credentials::instance::mint_phantom(anthropic()).unwrap();
        let default = crate::credentials::instance::mint_phantom(&sentry()).unwrap();
        for (paste, want) in [
            ("sk-ant-api03-abc", "sk-ant-oat"),
            (phantom.as_str(), "that's a sandbox's placeholder (a phantom), not a token"),
            ("sk-ant-oat01-dsbx_anything", "a sandbox's placeholder"),
            (default.as_str(), "a sandbox's placeholder"),
        ] {
            let err = login_at(&data, &args("anthropic"), None, &mut Script::new(false, &[], Some(paste))).unwrap_err().to_string();
            assert!(err.contains(want), "{paste}: {err}");
        }
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists(), "nothing changed");
        let mut sentry_like = sentry();
        sentry_like.pinned.tokens = None;
        let mut term = Script::new(false, &[], Some("dsbx_sentry_short"));
        let mut yes = args("sentry-work");
        yes.yes = true;
        login_at(&data, &yes, Some(vec![sentry_like]), &mut term).unwrap();
        let _ = std::fs::remove_dir_all(&data);
    }

    const CODEX: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

    struct OpenAi {
        user_code: (u16, &'static str),
        pending: usize,
        poll: (u16, &'static str),
        exchange: (u16, String),
    }

    fn openai_access(exp: u64) -> String {
        crate::credentials::jwt::tests::token(serde_json::json!({ "exp": exp, "https://api.openai.com/auth": { "chatgpt_plan_type": "plus" } }), "c2lnbmF0dXJl")
    }

    fn openai_tokens(access: &str, refresh: &str) -> String {
        let id = crate::credentials::jwt::tests::token(
            serde_json::json!({ "email": "alice@example.com", "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1" } }),
            "aWRzaWc",
        );
        serde_json::json!({ "id_token": id, "access_token": access, "refresh_token": refresh, "expires_in": 864000 }).to_string()
    }

    fn signed_in() -> OpenAi {
        OpenAi {
            user_code: (200, r#"{"device_auth_id":"REAL-handle","user_code":"ABCD-1234","interval":"5"}"#),
            pending: 1,
            poll: (200, r#"{"authorization_code":"REAL-code","code_challenge":"REAL-challenge","code_verifier":"REAL-verifier"}"#),
            exchange: (200, openai_tokens(&openai_access(crate::credentials::oauth::tests::UNIX + 3600), "REAL-refresh")),
        }
    }

    fn openai_provider(answers: OpenAi) -> (u16, crate::broker::serve::tests::Seen) {
        use crate::credentials::oauth::tests::{form, json, path};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = AtomicUsize::new(0);
        crate::broker::serve::tests::upstream_server(move |head, body| {
            let sent = || serde_json::from_slice::<serde_json::Value>(body).unwrap();
            match path(head) {
                "/api/accounts/deviceauth/usercode" => {
                    assert_eq!(sent(), serde_json::json!({ "client_id": CODEX }));
                    json(answers.user_code.0, answers.user_code.1)
                }
                "/api/accounts/deviceauth/token" => {
                    assert_eq!(sent(), serde_json::json!({ "device_auth_id": "REAL-handle", "user_code": "ABCD-1234" }));
                    match polls.fetch_add(1, Ordering::SeqCst) < answers.pending {
                        true => json(403, r#"{"error":{"message":"pending for REAL-handle","code":"deviceauth_authorization_unknown"}}"#),
                        false => json(answers.poll.0, answers.poll.1),
                    }
                }
                "/oauth/token" if body.starts_with(b"{") => {
                    assert_eq!(sent(), serde_json::json!({ "grant_type": "refresh_token", "refresh_token": "REAL-refresh", "client_id": CODEX }));
                    json(200, &openai_tokens(&openai_access(crate::credentials::oauth::tests::UNIX + 7200), "REAL-refresh-2"))
                }
                "/oauth/token" => {
                    let f = form(body);
                    let want = [
                        ("grant_type", "authorization_code"),
                        ("client_id", CODEX),
                        ("code", "REAL-code"),
                        ("redirect_uri", "https://auth.openai.com/deviceauth/callback"),
                        ("code_verifier", "REAL-verifier"),
                    ];
                    assert_eq!(f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect::<Vec<_>>(), want, "Codex's exchange");
                    json(answers.exchange.0, &answers.exchange.1)
                }
                _ => json(404, "{}"),
            }
        })
    }

    fn openai_flows(port: u16) -> (Flows, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = opened.clone();
        let mut f = flows(move |url| seen.borrow_mut().push(url.to_string()), Box::new(crate::credentials::oauth::tests::FakeClock::new()));
        f.authority = Box::new(move |host| {
            assert_eq!(host, "auth.openai.com");
            format!("127.0.0.1:{port}")
        });
        (f, opened)
    }

    fn content_type(head: &str) -> Option<String> {
        head.to_ascii_lowercase().lines().find_map(|l| l.strip_prefix("content-type: ").map(str::to_owned))
    }

    #[test]
    fn chatgpt_logs_in_on_the_home_by_openais_device_login_and_renews_in_json() {
        use crate::credentials::oauth::refresh::{self, Refreshed, Renewer};
        use crate::credentials::oauth::tests::UNIX;
        let (port, seen) = openai_provider(signed_in());
        let data = temp("chatgpt-device");
        let chatgpt = crate::credentials::builtin::by_kind("chatgpt").unwrap();
        let (mut f, opened) = openai_flows(port);
        let mut term = Script::new(true, &[], None);
        let done = super::login_at(&data, &args("chatgpt"), None, &mut term, &mut f).unwrap();
        assert_eq!(done, format!("logged in `chatgpt` (chatgpt); built-in claim version {} recorded", Version::of(chatgpt).short()));
        let note = chatgpt.pinned.note.as_deref().unwrap();
        assert_eq!(
            term.shown,
            format!("note: {note}\nOpen https://auth.openai.com/codex/device and enter the code ABCD-1234 (it expires in 15 min); waiting…\n")
        );
        assert!(term.asked.is_empty(), "one method: nothing asked");
        assert_eq!(*opened.borrow(), ["https://auth.openai.com/codex/device"]);

        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("chatgpt").unwrap() else { panic!("an OAuth record") };
        assert_eq!(rec.access_token.expose(), openai_access(UNIX + 3600));
        assert_eq!(rec.refresh_token.as_ref().map(Secret::expose), Some("REAL-refresh"));
        assert_eq!((rec.expires_at, rec.refresh_expires_at), (Some(UNIX + 3600), None), "the access token's `exp`, before `expires_in`");
        assert_eq!((rec.token_url.as_str(), rec.client_id.as_str()), ("https://auth.openai.com/oauth/token", CODEX));
        assert_eq!(rec.body, claim::Body::Json, "renewed as Codex refreshes");
        let id = rec.id_claims.as_ref().expect("the id token's claims");
        assert!(id.claims.contains("acct-1") && id.claims.contains("alice@example.com"), "{id:?}");
        let e = &home::load(&home::path(&data)).unwrap()["chatgpt"];
        assert_eq!((e.kind.as_str(), e.approved_claim(&chatgpt.version())), ("chatgpt", Some(chatgpt.canonical().as_str())));

        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.clone()).collect();
        let paths: Vec<&str> = heads.iter().map(|h| crate::credentials::oauth::tests::path(h)).collect();
        assert_eq!(
            paths,
            ["/api/accounts/deviceauth/usercode", "/api/accounts/deviceauth/token", "/api/accounts/deviceauth/token", "/oauth/token"]
        );
        let types: Vec<Option<String>> = heads.iter().map(|h| content_type(h)).collect();
        let (json, form) = (Some("application/json".to_string()), Some("application/x-www-form-urlencoded".to_string()));
        assert_eq!(types, [json.clone(), json.clone(), json.clone(), form], "JSON calls, a form exchange");

        let local = format!("https://127.0.0.1:{port}/oauth/token");
        let http = crate::credentials::oauth::tests::http();
        let renew = |t: &crate::credentials::store::OAuthToken| {
            let via = crate::credentials::store::OAuthToken { token_url: local.clone(), ..t.clone() };
            match refresh::refresh(&http, &via, UNIX + 3600) {
                Refreshed::Token(new) => Refreshed::Token(crate::credentials::store::OAuthToken { token_url: t.token_url.clone(), ..new }),
                other => other,
            }
        };
        let fresh = Renewer::new(data.clone()).token("chatgpt", UNIX + 3600, &renew).unwrap();
        assert!(fresh.refreshed && fresh.token.expose() == openai_access(UNIX + 7200), "renewed when due");
        let (head, _) = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(content_type(&head), json, "the refresh is JSON");
        let Some(Record::OAuth(renewed)) = Store::in_data(&data).get("chatgpt").unwrap() else { panic!() };
        assert_eq!((renewed.refresh_token.as_ref().map(Secret::expose), renewed.body), (Some("REAL-refresh-2"), claim::Body::Json));

        let (port, _) = openai_provider(signed_in());
        let (mut f, _) = openai_flows(port);
        let done = super::login_at(&data, &args("chatgpt"), None, &mut Script::new(false, &[], None), &mut f).unwrap();
        assert!(done.ends_with("secret replaced"), "{done}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_failed_openai_device_login_stores_nothing() {
        let data = temp("chatgpt-device-fails");
        let nothing = |data: &Path| !home::path(data).exists() && !Store::in_data(data).path().exists();
        let login = |answers: OpenAi| {
            let (port, seen) = openai_provider(answers);
            let (mut f, _) = openai_flows(port);
            let mut term = Script::new(false, &[], None);
            let err = format!("{:#}", super::login_at(&data, &args("chatgpt"), None, &mut term, &mut f).unwrap_err());
            let access = openai_access(crate::credentials::oauth::tests::UNIX + 3600);
            for text in [&err, &term.shown] {
                assert!(!text.contains("REAL") && !text.contains(&access), "no real handle, code, verifier or token: {text}");
            }
            assert!(nothing(&data));
            (err, seen.lock().unwrap().len())
        };
        let (err, calls) = login(OpenAi { user_code: (200, r#"{"device_auth_id":"REAL-handle","user_code":"ABCD-1234","interval":"60"}"#), pending: usize::MAX, ..signed_in() });
        assert!(err.ends_with("the login wasn't approved within 15 minutes: run `devsandbox login` again"), "{err}");
        assert_eq!(calls, 1 + 16, "a poll at once, then each minute up to the 15th");

        let (err, calls) = login(OpenAi { user_code: (404, r#"{"device_auth_id":"REAL-handle"}"#), ..signed_in() });
        assert!(err.contains("calling https://auth.openai.com/api/accounts/deviceauth/usercode: the user-code endpoint answered 404"), "{err}");
        assert_eq!(calls, 1);
        let (err, _) = login(OpenAi { user_code: (200, r#"{"device_auth_id":"REAL-handle"}"#), ..signed_in() });
        assert!(err.contains("no `user_code`"), "{err}");

        let (err, calls) = login(OpenAi { poll: (503, r#"{"error":"REAL-handle is busy"}"#), ..signed_in() });
        assert!(err.ends_with("calling https://auth.openai.com/api/accounts/deviceauth/token: the poll endpoint answered 503"), "{err}");
        assert_eq!(calls, 1 + 2, "pending, then the 503 ends it");

        let refused = r#"{"error":"invalid_grant","error_description":"REAL-code with REAL-verifier for REAL-handle is invalid"}"#;
        let (err, calls) = login(OpenAi { exchange: (400, refused.into()), ..signed_in() });
        assert_eq!(err, "the token endpoint refused the code: invalid_grant (********* with ************* for *********** is invalid)");
        assert_eq!(calls, 4);

        let mine = Args { client_id: Some("app_mine".into()), ..args("chatgpt") };
        let err = login_at(&data, &mine, None, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert!(err.contains("--client-id is for the device and browser logins naming no app: the `chatgpt` claim's device login is OpenAI's"), "{err}");
        assert!(nothing(&data));
    }

    #[test]
    fn a_builtin_credential_under_another_name_logs_in_to_the_shipped_claim() {
        let data = temp("builtin-renamed");
        let mut older = anthropic().clone();
        older.pinned.scopes.remove("client.read");
        let mut entry = Entry::new("anthropic", None);
        entry.approve(Version::of(&older));
        home::update(&home::path(&data), |h: &mut Home| Ok(h.insert("claude".into(), entry))).unwrap();
        let mut term = Script::new(false, &[], Some(OAT));
        let done = login_at(&data, &args("claude"), None, &mut term).unwrap();
        assert!(done.contains("built-in claim version") && done.ends_with("recorded"), "{done}");
        logged_in_builtin(&data, "claude", &term);
        let e = &home::load(&home::path(&data)).unwrap()["claude"];
        assert_eq!(e.approved.len(), 2, "the older version stays for the instances pinned to it");
        assert_eq!(e.latest_approved().unwrap().version, anthropic().version());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_phantom_is_refused_by_its_minted_shape_or_exactly_and_a_real_token_with_its_prefix_isnt() {
        let data = temp("own-phantom");
        let mut yes = args("sentry-cli");
        yes.yes = true;
        let cli = crate::credentials::home::tests::sentry_cli();
        assert_eq!(cli.wiring.phantom.prefix.as_deref(), Some("sntrys_"));
        let login = |a: &Args, claims: Option<Vec<Claim>>, paste: &str| {
            login_at(&data, a, claims, &mut Script::new(false, &[], Some(paste))).map_err(|e| e.to_string())
        };
        let minted = crate::credentials::instance::mint_phantom(&cli).unwrap();
        assert!(login(&yes, Some(vec![cli.clone()]), &minted).unwrap_err().contains("a sandbox's placeholder"), "{minted}");
        let org_token = "sntrys_eyJpYXQiOjE3NjQ3MjAwMDAuMTIzNDU2LCJ1cmwiOiJodHRwczovL3NlbnRyeS5pbyIsInJlZ2lvbl91cmwiOiJodHRwczovL3VzLnNlbnRyeS5pbyIsIm9yZyI6ImFjbWUifQ==_Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZmdoaWprbG1ub3A";
        login(&yes, Some(vec![cli.clone()]), org_token).expect("a real org token, with the prefix the phantom mimics");
        assert_eq!(Store::in_data(&data).token_now("sentry-cli").unwrap().unwrap().expose(), org_token);
        login(&yes, Some(vec![cli.clone()]), "sntrys_0123456789ABCDEFGHIJKLMN_").expect("not the minted shape: one character more");

        let stored = "ghtok_0123456789ABCDEFGHIJKLMN";
        std::fs::write(
            data.join("state.toml"),
            format!(
                "[instance.web]\nsandbox = \"web\"\ninstance_id = \"web-id\"\ncontainer = \"devsandbox-web\"\nfolder = \"/src/web\"\n\
                 workspace = \"/workspaces/web\"\ncreated_unix = 1\n\n[[instance.web.claims]]\nkind = \"github\"\n\
                 features = [\"./gh\"]\nversion = \"v\"\nclaim = \"{{}}\"\nphantom = \"{stored}\"\n\n\
                 [instance.web.claims.minted]\nrefresh_token = \"ghref_0123456789ABCDEFGHIJKLMN\"\n"
            ),
        )
        .unwrap();
        let err = login(&args("sentry-cli"), None, stored).unwrap_err();
        assert!(err.contains("a sandbox's placeholder"), "another kind's stored phantom, exactly: {err}");
        let err = login(&args("sentry-cli"), None, "ghref_0123456789ABCDEFGHIJKLMN").unwrap_err();
        assert!(err.contains("a sandbox's placeholder"), "a stored refresh phantom, exactly: {err}");
        login(&args("sentry-cli"), None, "ghtok_0123456789ABCDEFGHIJKLMNO").expect("only an exact match");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_name_like_a_builtin_kind_keeps_its_own_kind() {
        let data = temp("builtin-name");
        let mut yes = args("anthropic");
        yes.yes = true;
        login_at(&data, &yes, Some(vec![sentry()]), &mut Script::new(false, &[], Some("tok"))).unwrap();
        let mut term = Script::new(false, &[], Some("tok-2"));
        assert!(login_at(&data, &args("anthropic"), None, &mut term).unwrap().ends_with("secret replaced"));
        assert_eq!(home::load(&home::path(&data)).unwrap()["anthropic"].kind, "sentry");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_mcp_name_is_refused_for_another_kind() {
        let data = temp("mcp-name");
        let want = "credential `mcp:work`: a name in the `mcp:` namespace is for an `mcp:` kind, not `sentry`";
        let sentry_kind = Args { kind: Some("sentry".into()), yes: true, ..args("mcp:work") };
        let err = format!("{:#}", login_at(&data, &sentry_kind, None, &mut Script::new(false, &[], Some("tok"))).unwrap_err());
        assert!(err.contains(want), "{err}");
        let from_feature = Args { yes: true, ..args("mcp:work") };
        let err = format!("{:#}", login_at(&data, &from_feature, Some(vec![sentry()]), &mut Script::new(false, &[], Some("tok"))).unwrap_err());
        assert!(err.contains(want), "{err}");
        assert!(home::load(&home::path(&data)).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn shown_lines_are_styled_by_what_they_start_with() {
        let on = Style { on: true };
        let text = "warning: cannot check\nnote: x\nCreate the token at https://h/new\n  select\napproved claim version v\nplain";
        assert_eq!(
            styled(text, on),
            "\x1b[33mwarning:\x1b[0m cannot check\n\x1b[36mnote:\x1b[0m x\nCreate the token at \x1b[1mhttps://h/new\x1b[0m\n  select\n\
             \x1b[32mapproved claim version v\x1b[0m\nplain"
        );
        assert_eq!(styled(text, Style::plain()), text);
    }

    #[test]
    fn approval_picks_between_approve_and_refuse() {
        let mut term = Script::new(true, &["Approve", "Refuse", ESC], None);
        assert!(approved(&mut term, Vec::new(), "Q1?").unwrap());
        assert!(!approved(&mut term, vec![Node::new("detail")], "Q2?").unwrap());
        assert!(!approved(&mut term, Vec::new(), "Q3?").unwrap(), "a cancel refuses");
        assert_eq!(term.shown, "Q1?detail\nQ2?Q3?");
    }

    #[test]
    fn refusals_change_nothing() {
        let data = temp("refuse");
        let err = login_at(&data, &args("sentry-work"), None, &mut Script::new(true, &[], None)).unwrap_err();
        assert!(err.to_string().contains("--feature <ref>"), "{err}");
        let mut term = Script::new(false, &[], Some("t"));
        let err = login_at(&data, &args("s"), Some(vec![sentry()]), &mut term).unwrap_err();
        assert!(err.to_string().contains("pass --yes"), "{err}");
        assert!(term.shown.starts_with("claim `sentry` (intercept) (version "), "what --yes would approve: {}", term.shown);
        let err = login_at(&data, &args("s"), Some(vec![sentry()]), &mut Script::new(true, &["Refuse"], Some("t"))).unwrap_err();
        assert!(err.to_string().contains("not approved"), "{err}");
        let mut yes = args("s");
        yes.yes = true;
        let err = login_at(&data, &yes, Some(vec![sentry()]), &mut Script::new(false, &[], Some(" \n"))).unwrap_err();
        assert!(err.to_string().contains("no secret"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());

        let mut device = sentry();
        device.pinned.login = vec![crate::credentials::claim::Login::Device {
            client_id: Some("c".into()),
            device_url: "https://x/d".into(),
            token_url: "https://x/t".into(),
            scope: None,
            broad: false,
        }];
        let paste = Args { method: Some("paste".into()), ..args("s") };
        let err = login_at(&data, &paste, Some(vec![device.clone()]), &mut Script::new(false, &[], None)).unwrap_err();
        assert!(err.to_string().contains("logs in by device, not paste"), "{err}");
        let err = login_at(&data, &yes, Some(vec![device]), &mut Script::new(false, &[], None)).unwrap_err();
        assert!(err.to_string().contains("no network in this test"), "picked device off a terminal: {err}");
        let client = Args { client_id: Some("mine".into()), yes: true, ..args("s") };
        let err = login_at(&data, &client, Some(vec![sentry()]), &mut Script::new(false, &[], None)).unwrap_err();
        assert!(err.to_string().contains("no network in this test"), "--client-id picks the device login over paste: {err}");
        let mut pasted = sentry();
        pasted.pinned.login.retain(|l| matches!(l, Login::Paste { .. }));
        let err = login_at(&data, &client, Some(vec![pasted]), &mut Script::new(false, &[], None)).unwrap_err();
        assert!(err.to_string().contains("--client-id is for the device and browser logins, not paste"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());

        login_at(&data, &yes, Some(vec![sentry()]), &mut Script::new(false, &[], Some("t"))).unwrap();
        let gh = Args { kind: Some("github".into()), yes: true, ..args("s") };
        let err = login_at(&data, &gh, Some(vec![other("github")]), &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert!(err.to_string().contains("is a `sentry` credential, not `github`"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn without_a_feature_the_pending_version_is_approved() {
        let data = temp("pending");
        let path = home::path(&data);
        home::update(&path, |h| {
            h.insert("s".into(), Entry::new("sentry", None));
            home::record_pending(h, "s", &sentry().canonical())
        })
        .unwrap();
        let mut term = Script::new(true, &["Approve"], Some("t"));
        let paste = Args { method: Some("paste".into()), ..args("s") };
        let done = login_at(&data, &paste, None, &mut term).unwrap();
        assert!(done.contains("approved"), "{done}");
        let e = &home::load(&path).unwrap()["s"];
        assert!(e.pending.is_empty() && e.approved.len() == 1);

        let mut c2 = sentry();
        c2.pinned.never.pop();
        let mut c3 = sentry();
        c3.pinned.hold = Some(5);
        home::update(&path, |h| {
            home::record_pending(h, "s", &c2.canonical())?;
            home::record_pending(h, "s", &c3.canonical())
        })
        .unwrap();
        let err = login_at(&data, &args("s"), None, &mut Script::new(true, &[], Some("t"))).unwrap_err().to_string();
        assert!(err.contains("2 pending claim versions") && err.contains("--version"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    fn device(port: u16) -> Login {
        Login::Device {
            client_id: Some("Iv1.claims".into()),
            device_url: format!("https://127.0.0.1:{port}/device"),
            token_url: format!("https://127.0.0.1:{port}/token"),
            scope: None,
            broad: false,
        }
    }

    fn browser(port: u16) -> Login {
        Login::Browser {
            client_id: Some("Iv1.claims".into()),
            authorize_url: "https://github.example/login/oauth/authorize".into(),
            token_url: format!("https://127.0.0.1:{port}/token"),
            register_url: None,
            scope: None,
            resource: None,
            metadata: None,
            broad: false,
        }
    }

    fn broad_device(port: u16) -> Login {
        let Login::Device { device_url, token_url, .. } = device(port) else { unreachable!() };
        Login::Device { client_id: Some("178c6fc778ccc68e1d6a".into()), device_url, token_url, scope: Some("repo read:org".into()), broad: true }
    }

    fn home_device(port: u16) -> Login {
        let Login::Device { device_url, token_url, .. } = device(port) else { unreachable!() };
        Login::Device { client_id: None, device_url, token_url, scope: None, broad: false }
    }

    #[test]
    fn the_method_is_asked_for_else_the_first_that_works_here() {
        let paste = Login::Paste { hint: None, create: None };
        let all = [paste.clone(), device(1), browser(1)];
        let name = |l: Result<&Login>| method_name(l.unwrap());
        assert_eq!(name(choose(&all, None, false, false, false, true, "k")), "paste");
        assert_eq!(name(choose(&all, None, false, false, true, true, "k")), "device");
        assert_eq!(name(choose(&[paste.clone(), browser(1)], None, false, false, true, true, "k")), "browser");
        assert_eq!(name(choose(&[paste.clone(), browser(1)], None, false, false, true, false, "k")), "paste");
        assert_eq!(name(choose(&[device(1)], None, false, false, false, false, "k")), "device");
        assert_eq!(name(choose(&all, Some("browser"), false, false, false, false, "k")), "browser");
        let err = choose(&[browser(1)], None, false, false, true, false, "k").unwrap_err().to_string();
        assert!(err.contains("no browser opens here"), "{err}");
        assert_eq!(name(choose(&[browser(1)], None, false, false, false, true, "k")), "browser");
        let err = choose(&[Login::GithubAppManifest {}], None, false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("by github-app-manifest: not supported yet! open an issue in"), "{err}");
        let err = choose(&[], None, false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("no `inject` slot"), "{err}");
    }

    #[test]
    fn a_login_naming_no_app_needs_a_client_id() {
        let paste = Login::Paste { hint: None, create: None };
        let gh = [paste.clone(), home_device(1)];
        let name = |l: Result<&Login>| method_name(l.unwrap());
        assert_eq!(name(choose(&gh, None, false, false, true, true, "k")), "paste", "skipped by default without one");
        assert_eq!(name(choose(&gh, None, true, false, true, true, "k")), "device");
        assert_eq!(name(choose(&gh, Some("device"), true, false, false, false, "k")), "device");
        let err = choose(&gh, Some("device"), false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("device login names no OAuth app: pass --client-id"), "{err}");
        let err = choose(&[home_device(1)], None, false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("pass --client-id"), "{err}");

        let data = temp("no-client-id");
        let mut c = other("github");
        c.pinned.login = gh.to_vec();
        let a = Args { yes: true, method: Some("device".into()), ..args("gh") };
        let err = login_at(&data, &a, Some(vec![c]), &mut Script::new(true, &[], None)).unwrap_err().to_string();
        assert!(err.contains("pass --client-id"), "refused before any network: {err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
    }

    #[test]
    fn broad_logins_only_with_broad_which_takes_them_and_paste() {
        let paste = Login::Paste { hint: None, create: None };
        let gh = [paste.clone(), home_device(1), broad_device(1)];
        let name = |l: Result<&Login>| l.unwrap().clone();
        assert_eq!(name(choose(&gh, None, false, false, true, true, "k")), paste, "the narrow device needs a client id");
        assert_eq!(name(choose(&gh, None, true, false, true, true, "k")), home_device(1));
        assert_eq!(name(choose(&gh, None, false, true, true, true, "k")), broad_device(1));
        assert_eq!(name(choose(&gh, None, true, true, true, true, "k")), broad_device(1));
        assert_eq!(name(choose(&gh, None, false, true, false, true, "k")), paste, "off a terminal");
        assert_eq!(name(choose(&gh, Some("device"), false, true, false, true, "k")), broad_device(1));
        assert_eq!(name(choose(&gh, Some("paste"), false, true, true, true, "k")), paste);

        let err = choose(&[paste.clone(), broad_device(1)], Some("device"), false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("the `k` claim's device login is broad") && err.contains("pass --broad"), "{err}");
        let err = choose(&[paste.clone(), device(1)], Some("device"), false, true, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("device login isn't broad: drop --broad, or log in by paste"), "{err}");
        let err = choose(&[device(1)], None, false, true, true, true, "k").unwrap_err().to_string();
        assert_eq!(err, "the `k` claim has no broad login");
        let err = choose(&[broad_device(1)], None, false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.starts_with("the `k` claim's only logins are broad") && err.ends_with("pass --broad"), "{err}");
    }

    #[test]
    fn a_client_id_picks_a_login_that_takes_one_as_the_terminal_offers() {
        let openai = Login::OpenaiDevice { page: "https://auth.example.com/codex/device".into() };
        let paste = Login::Paste { hint: None, create: None };
        let logins = [paste.clone(), openai.clone(), browser(1)];
        for tty in [true, false] {
            assert_eq!(choose(&logins, None, true, false, tty, true, "k").unwrap(), &browser(1), "tty {tty}");
            assert_eq!(choose(&logins, None, false, false, tty, true, "k").unwrap(), if tty { &openai } else { &paste });
        }
        assert_eq!(offered(&logins, true, false, true, false), [&browser(1)], "what choose picks, the one offered");
        assert_eq!(offered(&logins, false, false, true, false), [&openai, &browser(1), &paste]);
        let err = choose(&logins, None, true, false, true, false, "k").unwrap_err().to_string();
        assert!(err.contains("no browser opens here"), "{err}");
        assert_eq!(choose(&[paste.clone(), openai.clone()], None, true, false, true, true, "k").unwrap(), &openai, "none takes one: refused at login");
        assert_eq!(choose(std::slice::from_ref(&paste), None, true, false, false, true, "k").unwrap(), &paste);
        assert_eq!(choose(&logins, Some("device"), true, false, true, true, "k").unwrap(), &openai, "named, it is refused at login");
    }

    #[test]
    fn a_terminal_offers_each_usable_method_the_flags_allow() {
        let paste = Login::Paste { hint: None, create: None };
        let page = Login::Paste { hint: None, create: Some(Create { url: "https://h/new".into(), permissions: false }) };
        let all = [paste.clone(), device(1), browser(1), home_device(1), broad_device(1)];
        let names = |v: Vec<&Login>| v.into_iter().map(method_name).collect::<Vec<_>>();
        assert_eq!(names(offered(&all, false, false, true, false)), ["device", "browser", "paste"]);
        assert_eq!(names(offered(&all, false, false, false, false)), ["device", "paste"], "no browser opens");
        assert_eq!(names(offered(&all, true, false, true, false)), ["device", "browser"], "--client-id takes no paste");
        assert_eq!(names(offered(&[paste.clone(), home_device(1)], false, false, true, false)), ["paste"], "no app");
        assert_eq!(offered(&all, false, true, true, false), [&broad_device(1), &paste], "--broad");
        assert_eq!(names(offered(&all, false, false, true, true)), Vec::<&str>::new(), "--owner needs a token page");
        assert_eq!(offered(&[page.clone(), device(1)], false, false, true, true), [&page]);
        assert!(offered(&[page, device(1)], false, true, true, true).is_empty(), "a broad paste has no page");

        let hinted = Login::Paste { hint: Some("a PAT".into()), create: None };
        let hints: Vec<_> = [device(1), browser(1), paste, hinted].iter().map(method_choice).collect();
        let want = [
            ("device", "enter a code on the provider's page", 'd'),
            ("browser", "sign in in this host's browser", 'b'),
            ("paste", "paste a token", 'p'),
            ("paste", "paste a PAT", 'p'),
        ];
        let got: Vec<_> = hints.iter().map(|c| (c.label.as_str(), c.hint.as_deref().unwrap(), c.key.unwrap())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn a_terminal_asks_the_method_among_several() {
        let data = temp("ask-method");
        let a = args("s");
        let mut term = Script::new(true, &["Approve", "paste"], Some("sntryu_1"));
        let done = login_at(&data, &a, Some(vec![sentry()]), &mut term).unwrap();
        assert!(done.contains("approved"), "{done}");
        assert_eq!(Store::in_data(&data).token_now("s").unwrap().unwrap().expose(), "sntryu_1");
        let (choices, default) = &term.asked[1];
        let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!((labels, *default), (vec!["device", "paste"], 0));
        assert!(choices[1].hint.as_deref().unwrap().starts_with("paste a user auth token"), "{choices:?}");
        assert!(term.shown.contains("Approve this claim for `s`?Log in `s` by"), "{}", term.shown);

        let yes = Args { yes: true, ..args("s") };
        let err = login_at(&data, &yes, None, &mut Script::new(true, &["device"], None)).unwrap_err();
        assert!(err.to_string().contains("no network in this test"), "the device login: {err}");
        let paste = Args { method: Some("paste".into()), ..args("s") };
        let mut term = Script::new(true, &[], Some("sntryu_2"));
        login_at(&data, &paste, None, &mut term).unwrap();
        assert!(term.asked.is_empty());
        let mut term = Script::new(false, &[], Some("sntryu_3"));
        login_at(&data, &args("s"), None, &mut term).unwrap();
        assert!(term.asked.is_empty());
        assert_eq!(Store::in_data(&data).token_now("s").unwrap().unwrap().expose(), "sntryu_3");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn one_usable_method_is_not_asked_and_a_cancel_changes_nothing() {
        let data = temp("ask-one");
        let mut c = sentry();
        c.pinned.login.retain(|l| matches!(l, Login::Paste { .. }));
        let mut term = Script::new(true, &["Approve"], Some("sntryu_1"));
        login_at(&data, &args("s"), Some(vec![c]), &mut term).unwrap();
        assert_eq!(term.asked.len(), 1, "the approval only");

        let fresh = temp("ask-cancel");
        let mut term = Script::new(true, &["Approve", ESC], Some("sntryu_1"));
        let err = login_at(&fresh, &args("s"), Some(vec![sentry()]), &mut term).unwrap_err();
        assert_eq!(err.to_string(), "no login method picked: nothing changed");
        assert!(!home::path(&fresh).exists() && !Store::in_data(&fresh).path().exists());
        let mut term = Script::new(true, &["Refuse"], None);
        login_at(&fresh, &args("s"), Some(vec![sentry()]), &mut term).unwrap_err();
        assert_eq!(term.asked.len(), 1);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn flows(open: impl FnMut(&str) + 'static, clock: Box<dyn Clock>) -> Flows {
        Flows {
            http: Box::new(|| Ok(crate::credentials::oauth::tests::http())),
            clock,
            browser: true,
            open: Box::new(open),
            browser_timeout: Duration::from_secs(20),
            authority: Box::new(|_| "127.0.0.1:1".into()),
            for_profile: Box::new(|_, _| None),
        }
    }

    #[test]
    fn device_login_stores_the_token_set_under_the_home_client_id() {
        use crate::credentials::oauth::tests::{FakeClock, UNIX, device_provider, field, form};
        let (port, seen) = device_provider();
        let data = temp("device");
        let mut gh = other("github");
        gh.pinned.login = vec![Login::Paste { hint: None, create: None }, home_device(port)];
        let a = Args { yes: true, client_id: Some("Iv1.mine".into()), ..args("gh") };
        let mut term = Script::new(true, &[], None);
        let mut f = flows(|_| {}, Box::new(FakeClock::new()));
        let done = super::login_at(&data, &a, Some(vec![gh.clone()]), &mut term, &mut f).unwrap();
        assert!(done.contains("approved"), "{done}");
        assert!(term.shown.contains("enter the code WDJB-MJHT"), "{}", term.shown);
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("gh").unwrap() else { panic!("an OAuth record") };
        assert_eq!((rec.access_token.expose(), rec.client_id.as_str()), ("ghu_live", "Iv1.mine"));
        assert_eq!(rec.expires_at, Some(UNIX + 28800));
        assert_eq!(rec.token_url, format!("https://127.0.0.1:{port}/token"));
        assert_eq!(field(&form(&seen.lock().unwrap()[0].1), "client_id"), Some("Iv1.mine"));
        let entry = home::load(&home::path(&data)).unwrap()["gh"].clone();
        assert!(!format!("{entry:?}").contains("Iv1.mine"), "the client id is the record's, not the claim's");

        let pasted = Args { method: Some("paste".into()), ..args("gh") };
        let done = login_at(&data, &pasted, None, &mut Script::new(false, &[], Some("pat"))).unwrap();
        assert!(done.ends_with("secret replaced"), "{done}");
        assert_eq!(Store::in_data(&data).get("gh").unwrap(), Some(Record::token(Secret::new("pat".into()))));
        assert_eq!(home::load(&home::path(&data)).unwrap()["gh"], entry);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn only_accepted_tokens_are_stored_and_a_login_clears_the_expiry() {
        use crate::credentials::home::tests::github;
        let data = temp("accept");
        let yes = Args { yes: true, ..args("gh") };
        let err = login_at(&data, &yes, Some(vec![github()]), &mut Script::new(false, &[], Some("ghp_classic"))).unwrap_err();
        assert!(err.to_string().contains("not `ghp_…`"), "{err}");
        let err = login_at(&data, &yes, Some(vec![github()]), &mut Script::new(false, &[], Some("gho_oauth"))).unwrap_err();
        assert!(err.to_string().contains("a `gho_…` token reaches every repo") && err.to_string().contains("--broad"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
        login_at(&data, &yes, Some(vec![github()]), &mut Script::new(false, &[], Some("github_pat_11A\n"))).unwrap();
        home::set_expires_at(&home::path(&data), &crate::credentials::SecretKey::shared("gh"), 1_800_000_000).unwrap();
        login_at(&data, &args("gh"), None, &mut Script::new(false, &[], Some("ghu_x"))).unwrap();
        assert_eq!(home::load(&home::path(&data)).unwrap()["gh"].expires_at, None);
        assert_eq!(Store::in_data(&data).token_now("gh").unwrap().unwrap().expose(), "ghu_x");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_oauth_token_of_another_kind_is_refused() {
        use crate::credentials::oauth::tests::{FakeClock, device_provider};
        let (port, _) = device_provider();
        let data = temp("accept-oauth");
        let mut gh = other("github");
        gh.pinned.login = vec![device(port)];
        gh.pinned.tokens = Some(claim::Tokens { as_: vec![], accept: vec!["github_pat_".into()], broad: vec![], expiry: None });
        let mut f = flows(|_| {}, Box::new(FakeClock::new()));
        let a = Args { yes: true, ..args("gh") };
        let err = super::login_at(&data, &a, Some(vec![gh]), &mut Script::new(true, &[], None), &mut f).unwrap_err();
        assert!(err.to_string().contains("takes only `github_pat_…` tokens, not `ghu_…`"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_broad_login_asks_then_takes_a_broad_token() {
        use crate::credentials::home::tests::github;
        use crate::credentials::oauth::tests::{FakeClock, GH_OAUTH_TOKEN, device_provider_issuing, field, form};
        let (port, seen) = device_provider_issuing(GH_OAUTH_TOKEN);
        let data = temp("broad");
        let mut gh = github();
        gh.pinned.login = vec![Login::Paste { hint: None, create: None }, home_device(port), broad_device(port)];
        let a = Args { broad: true, ..args("gh") };
        let mut term = Script::new(true, &["Approve", "Approve", "device"], None);
        let mut f = flows(|_| {}, Box::new(FakeClock::new()));
        let done = super::login_at(&data, &a, Some(vec![gh.clone()]), &mut term, &mut f).unwrap();
        assert!(done.contains("approved"), "{done}");
        let methods: Vec<&str> = term.asked[2].0.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(methods, ["device", "paste"], "the broad device and paste");
        assert!(term.shown.contains("`gh` is broad: its token reaches every repo your account can access."), "{}", term.shown);
        assert!(term.shown.contains("Make `gh` a broad credential?"), "{}", term.shown);
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("gh").unwrap() else { panic!("an OAuth record") };
        assert_eq!((rec.access_token.expose(), rec.client_id.as_str()), ("gho_x", "178c6fc778ccc68e1d6a"));
        assert_eq!((rec.expires_at, rec.refresh_token.is_none()), (None, true));
        assert_eq!(field(&form(&seen.lock().unwrap()[0].1), "scope"), Some("repo read:org"));
        assert!(home::load(&home::path(&data)).unwrap()["gh"].broad);

        let piped = Args { broad: true, method: Some("paste".into()), ..args("gh") };
        let done = login_at(&data, &piped, None, &mut Script::new(false, &[], Some("gho_y"))).unwrap();
        assert!(done.ends_with("secret replaced"), "{done}");
        let pat = login_at(&data, &piped, None, &mut Script::new(false, &[], Some("github_pat_1")));
        assert!(pat.is_ok(), "a broad credential takes `accept`'s too: {pat:?}");
        let err = login_at(&data, &args("gh"), None, &mut Script::new(false, &[], Some("github_pat_2"))).unwrap_err();
        assert!(err.to_string().contains("credential `gh` is broad") && err.to_string().contains("--broad"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn broad_refusals_change_nothing() {
        use crate::credentials::home::tests::github;
        let data = temp("broad-refuse");
        let broad = Args { broad: true, yes: true, ..args("gh") };
        let err = login_at(&data, &broad, Some(vec![sentry()]), &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert!(err.to_string().contains("the `sentry` claim takes no broad token"), "{err}");
        let unconfirmed = Args { broad: true, ..args("gh") };
        let err = login_at(&data, &unconfirmed, Some(vec![github()]), &mut Script::new(true, &["Approve", "Refuse"], Some("gho_x"))).unwrap_err();
        assert!(err.to_string().contains("not approved"), "{err}");
        let piped = Args { method: Some("paste".into()), ..args("gh") };
        let err = login_at(&data, &Args { broad: true, ..piped }, Some(vec![github()]), &mut Script::new(false, &[], Some("gho_x")))
            .unwrap_err();
        assert!(err.to_string().contains("pass --yes"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());

        login_at(&data, &Args { yes: true, ..args("gh") }, Some(vec![github()]), &mut Script::new(false, &[], Some("github_pat_1"))).unwrap();
        let err = login_at(&data, &broad, None, &mut Script::new(false, &[], Some("gho_x"))).unwrap_err();
        assert!(err.to_string().contains("exists and isn't broad: --broad makes a new credential"), "{err}");
        assert_eq!(Store::in_data(&data).token_now("gh").unwrap().unwrap().expose(), "github_pat_1");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_token_page_prefills_the_granted_permissions_at_their_highest_level() {
        let scope = |p: &[(&str, Level)]| Scope {
            routes: vec![],
            permissions: p.iter().map(|(k, l)| (k.to_string(), *l)).collect(),
        };
        let scopes: BTreeMap<String, Scope> = [
            ("a", scope(&[("contents", Level::Read), ("issues", Level::Write)])),
            ("b", scope(&[("contents", Level::Write), ("metadata", Level::Read)])),
            ("c", scope(&[("administration", Level::Admin), ("issues", Level::Read)])),
            ("d", scope(&[])),
        ]
        .into_iter()
        .map(|(k, s)| (k.to_string(), s))
        .collect();
        let create = Create { url: "https://github.com/settings/personal-access-tokens/new".into(), permissions: true };
        let url = create_url(&create, &scopes, None, "gh-work", Some(&["work".into(), "oss".into()]), Some("acme"));
        assert_eq!(
            url,
            "https://github.com/settings/personal-access-tokens/new?name=devsandbox%20gh-work\
             &description=devsandbox%20credential%20gh-work%2C%20profiles%3A%20work%2C%20oss&target_name=acme\
             &administration=admin&contents=write&issues=write&metadata=read"
        );
        let max = ["a".to_string(), "d".into()];
        let url = create_url(&create, &scopes, Some(&max), "gh", None, None);
        assert!(url.ends_with("?name=devsandbox%20gh&description=devsandbox%20credential%20gh%2C%20every%20profile&contents=read&issues=write"), "{url}");
        let bare = Create { permissions: false, ..create };
        let url = create_url(&bare, &scopes, None, "gh", None, None);
        assert!(url.ends_with("%20every%20profile"), "{url}");
        let long = "x".repeat(64);
        let url = create_url(&bare, &scopes, None, &long, None, None);
        assert!(url.contains(&format!("?name=devsandbox%20{}&", "x".repeat(29))), "40 chars: {url}");
    }

    #[test]
    fn a_paste_login_opens_its_token_page_on_a_terminal() {
        use crate::credentials::home::tests::github;
        use std::cell::RefCell;
        use std::rc::Rc;
        let data = temp("create");
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let mut f = offline();
        let seen = opened.clone();
        f.open = Box::new(move |url| seen.borrow_mut().push(url.to_string()));
        let a = Args { yes: true, owner: Some("acme".into()), method: Some("paste".into()), ..args("gh") };
        let mut term = Script::new(true, &[], Some("github_pat_1"));
        super::login_at(&data, &a, Some(vec![github()]), &mut term, &mut f).unwrap();
        let url = opened.borrow_mut().pop().expect("the page opened");
        assert!(url.starts_with("https://github.com/settings/personal-access-tokens/new?name=devsandbox%20gh&"), "{url}");
        assert!(url.contains("&target_name=acme&") && url.contains("&contents=write"), "{url}");
        assert!(term.shown.contains(&format!("Create the token at {url}\n")), "{}", term.shown);
        assert!(term.shown.contains("check its resource owner is acme"), "{}", term.shown);

        home::update(&home::path(&data), |h| {
            h.get_mut("gh").unwrap().max = Some(vec!["user.read".into()]);
            Ok(())
        })
        .unwrap();
        let a = Args { method: Some("paste".into()), ..args("gh") };
        let mut term = Script::new(true, &[], Some("github_pat_2"));
        super::login_at(&data, &a, None, &mut term, &mut f).unwrap();
        let url = opened.borrow_mut().pop().expect("the page opened");
        assert!(url.ends_with("%20every%20profile"), "no permission asked: {url}");
        let mut term = Script::new(false, &[], Some("github_pat_3"));
        super::login_at(&data, &a, None, &mut term, &mut f).unwrap();
        assert!(opened.borrow().is_empty() && term.shown.starts_with("warning: cannot check"), "{}", term.shown);

        let owner = Args { yes: true, owner: Some("acme".into()), ..args("s") };
        let mut pageless = sentry();
        pageless.pinned.login = vec![Login::Paste { hint: None, create: None }];
        let err = login_at(&data, &owner, Some(vec![pageless]), &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert!(err.to_string().contains("--owner is for a paste login that opens a token page"), "{err}");
        let blank = Args { owner: Some(" ".into()), ..a };
        let err = login_at(&data, &blank, None, &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert!(err.to_string().contains("--owner must be non-empty"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    const EXPIRY: &str = "2026-12-01 10:00:00 UTC";

    fn checked_by(answer: Vec<u8>) -> (Flows, crate::broker::serve::tests::Seen) {
        let (port, seen) = crate::broker::serve::tests::upstream_server(move |_, _| answer.clone());
        let mut f = offline();
        f.http = Box::new(|| Ok(crate::credentials::oauth::tests::http()));
        f.authority = Box::new(move |_| format!("127.0.0.1:{port}"));
        (f, seen)
    }

    fn user(status: u16, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\ngithub-authentication-token-expiration: {EXPIRY}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn login_checks_the_token_and_says_whose_it_is() {
        use crate::credentials::home::tests::github;
        let data = temp("check-ok");
        let (mut f, seen) = checked_by(user(200, r#"{"login":"alice","id":1}"#));
        let a = Args { yes: true, ..args("gh") };
        let mut term = Script::new(false, &[], Some("github_pat_1"));
        let done = super::login_at(&data, &a, Some(vec![github()]), &mut term, &mut f).unwrap();
        assert!(done.starts_with("logged in `gh` (github) as alice; claim version"), "{done}");
        assert!(!term.shown.contains("warning"), "{}", term.shown);
        let (head, _) = seen.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET /user HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("\r\nauthorization: token github_pat_1\r\n"), "{head}");
        let e = &home::load(&home::path(&data)).unwrap()["gh"];
        assert_eq!(e.expires(), crate::credentials::tokens::parse_expiry(EXPIRY));
        assert!(e.expires().is_some());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_refused_token_is_not_stored() {
        use crate::credentials::home::tests::github;
        let data = temp("check-refused");
        let a = Args { yes: true, ..args("gh") };
        let (mut f, _) = checked_by(user(401, r#"{"message":"Bad credentials"}"#));
        let mut term = Script::new(false, &[], Some("github_pat_1"));
        let err = super::login_at(&data, &a, Some(vec![github()]), &mut term, &mut f).unwrap_err().to_string();
        assert_eq!(err, "the token was refused by api.github.com (401): nothing changed");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
    }

    #[test]
    fn the_check_goes_to_the_first_upstream_declared() {
        let data = temp("check-host");
        let (port, seen) = crate::broker::serve::tests::upstream_server(|_, _| user(200, "{}"));
        let mut f = offline();
        f.http = Box::new(|| Ok(crate::credentials::oauth::tests::http()));
        let hosts = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let asked = hosts.clone();
        f.authority = Box::new(move |h| {
            asked.borrow_mut().push(h.to_string());
            format!("127.0.0.1:{port}")
        });
        let a = Args { yes: true, ..args("s") };
        let mut term = Script::new(false, &[], Some("sntryu_1"));
        super::login_at(&data, &a, Some(vec![sentry()]), &mut term, &mut f).unwrap();
        assert_eq!(*hosts.borrow(), ["sentry.io"]);
        let (head, _) = seen.lock().unwrap()[0].clone();
        assert!(head.starts_with("GET /api/0/users/me/ HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("\r\nauthorization: Bearer sntryu_1\r\n"), "{head}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_unchecked_token_is_stored_with_a_warning() {
        use crate::credentials::home::tests::github;
        let data = temp("check-unknown");
        let (mut f, _) = checked_by(user(403, r#"{"message":"API rate limit exceeded"}"#));
        let a = Args { yes: true, ..args("gh") };
        let mut term = Script::new(false, &[], Some("github_pat_1"));
        let done = super::login_at(&data, &a, Some(vec![github()]), &mut term, &mut f).unwrap();
        assert!(done.starts_with("logged in `gh` (github); claim version"), "{done}");
        assert!(term.shown.ends_with("\nwarning: cannot check the token, stored unchecked: it answered 403\n"), "{}", term.shown);
        assert_eq!(Store::in_data(&data).token_now("gh").unwrap().unwrap().expose(), "github_pat_1");
        assert_eq!(home::load(&home::path(&data)).unwrap()["gh"].expires_at, None);

        let mut term = Script::new(false, &[], Some("github_pat_2"));
        let done = super::login_at(&data, &args("gh"), None, &mut term, &mut offline()).unwrap();
        assert!(done.ends_with("secret replaced"), "{done}");
        assert!(term.shown.contains("stored unchecked: no network in this test"), "{}", term.shown);
        assert_eq!(Store::in_data(&data).token_now("gh").unwrap().unwrap().expose(), "github_pat_2");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_check_puts_the_token_in_the_claim_s_slot() {
        let mut p = sentry().pinned;
        let host = |h: &str| format!("{h}:8443");
        let (method, url, headers, private) = check_request(&p, "t", &host).unwrap();
        assert_eq!((method, url.as_str(), private), ("GET", "https://sentry.io:8443/api/0/users/me/", false));
        assert_eq!(headers, [Header { name: "authorization".into(), value: b"Bearer t".to_vec() }]);
        p.inject = vec![Slot::Query { param: "key".into() }];
        p.upstreams[0].private = true;
        let (_, url, headers, private) = check_request(&p, "a b", &host).unwrap();
        assert_eq!((url.as_str(), private), ("https://sentry.io:8443/api/0/users/me/?key=a%20b", true));
        assert!(headers.is_empty());
        p.check = None;
        assert!(check_request(&p, "t", &host).is_none());
    }

    #[test]
    fn the_check_s_answer_reads_whose_and_until_when() {
        use crate::credentials::home::tests::github;
        let p = github().pinned;
        let expiry = [Header { name: "GitHub-Authentication-Token-Expiration".into(), value: EXPIRY.into() }];
        let valid = |shows: Option<&str>, expires_at| Checked::Valid { shows: shows.map(String::from), expires_at };
        let at = crate::credentials::tokens::parse_expiry(EXPIRY);
        assert_eq!(read_check(&p, 200, &expiry, br#"{"login":"alice"}"#), valid(Some("alice"), at));
        assert_eq!(read_check(&p, 204, &[], b""), valid(None, None));
        assert_eq!(read_check(&p, 200, &[], br#"{"login":7}"#), valid(None, None));
        assert_eq!(read_check(&p, 200, &[], b"not json"), valid(None, None));
        assert_eq!(read_check(&p, 401, &expiry, b""), Checked::Refused);
        assert_eq!(read_check(&p, 403, &[], b""), Checked::Unknown("it answered 403".into()));
        assert_eq!(read_check(&p, 500, &[], b""), Checked::Unknown("it answered 500".into()));
        assert_eq!(read_check(&p, 404, &[], b""), Checked::Unknown("it answered 404".into()));
        let mut quiet = p.clone();
        quiet.check_shows = None;
        assert_eq!(read_check(&quiet, 200, &[], br#"{"login":"alice"}"#), valid(None, None));
    }

    fn orgs_answered(orgs: &'static [(&'static str, u16, &'static str)]) -> (Flows, crate::broker::serve::tests::Seen) {
        let (port, seen) = crate::broker::serve::tests::upstream_server(move |head, _| {
            let org = orgs.iter().find(|(slug, ..)| head.starts_with(&format!("GET /api/0/organizations/{slug}/ ")));
            match org {
                Some((_, status, body)) => user(*status, body),
                None => user(200, "{}"),
            }
        });
        let mut f = offline();
        f.http = Box::new(|| Ok(crate::credentials::oauth::tests::http()));
        f.authority = Box::new(move |_| format!("127.0.0.1:{port}"));
        (f, seen)
    }

    fn unfenced() -> Claim {
        let mut c = sentry();
        c.pinned.orgs = None;
        c
    }

    fn with_orgs(name: &str, orgs: &[&str]) -> Args {
        Args { yes: true, orgs: orgs.iter().map(|s| s.to_string()).collect(), ..args(name) }
    }

    #[test]
    fn org_slugs_are_one_segment_not_an_id_and_deduped() {
        let flags = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(org_slugs(&flags(&["acme", "Beta-2", "ACME", "b_c"])).unwrap(), ["acme", "Beta-2", "b_c"]);
        assert_eq!(org_slugs(&[]).unwrap(), Vec::<String>::new());
        assert_eq!(org_slugs(&flags(&["1a"])).unwrap(), ["1a"], "digits and a letter: a slug");
        for bad in ["", "a/b", "a b", "a.b", "é"] {
            let err = org_slugs(&flags(&[bad])).unwrap_err().to_string();
            assert!(err.ends_with("a slug is one segment of letters, digits, `_` and `-`"), "{bad}: {err}");
        }
        let err = org_slugs(&flags(&["acme", "12"])).unwrap_err().to_string();
        assert_eq!(err, "--org `12`: that's an org id; name the org by its slug");
    }

    #[test]
    fn login_stores_the_orgs_each_checked_with_the_token() {
        use crate::broker::policy::tests::org_fenced;
        let data = temp("orgs");
        let (mut f, seen) = orgs_answered(&[("acme", 200, r#"{"id":"7","slug":"acme"}"#), ("beta", 200, r#"{"id":8}"#)]);
        let mut term = Script::new(false, &[], Some("sntryu_1"));
        let a = with_orgs("s", &["acme", "beta", "Acme"]);
        let done = super::login_at(&data, &a, Some(vec![org_fenced()]), &mut term, &mut f).unwrap();
        assert!(done.contains("approved"), "{done}");
        assert!(!term.shown.contains("warning") && !term.shown.contains("note"), "{}", term.shown);
        assert_eq!(home::load(&home::path(&data)).unwrap()["s"].orgs, ["acme", "beta"]);
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.clone()).collect();
        assert_eq!(heads.len(), 3, "the check, then one per org: {heads:?}");
        assert!(heads[1].starts_with("GET /api/0/organizations/acme/ HTTP/1.1\r\n"), "{}", heads[1]);
        assert!(heads[1].contains("\r\nauthorization: Bearer sntryu_1\r\n"), "{}", heads[1]);
        assert!(heads[2].starts_with("GET /api/0/organizations/beta/ "), "{}", heads[2]);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_org_the_token_cant_reach_changes_nothing() {
        use crate::broker::policy::tests::org_fenced;
        let data = temp("orgs-out");
        for (status, err) in [
            (404, "org `beta` isn't reachable with this token (404): nothing changed"),
            (403, "org `beta` isn't reachable with this token (403): nothing changed"),
            (401, "the token was refused by sentry.io (401): nothing changed"),
        ] {
            let answers: &'static [(&str, u16, &str)] = match status {
                404 => &[("acme", 200, r#"{"id":"7"}"#), ("beta", 404, "{}")],
                403 => &[("acme", 200, r#"{"id":"7"}"#), ("beta", 403, "{}")],
                _ => &[("acme", 200, r#"{"id":"7"}"#), ("beta", 401, "{}")],
            };
            let (mut f, _) = orgs_answered(answers);
            let mut term = Script::new(false, &[], Some("sntryu_1"));
            let a = with_orgs("s", &["acme", "beta"]);
            let got = super::login_at(&data, &a, Some(vec![org_fenced()]), &mut term, &mut f).unwrap_err().to_string();
            assert_eq!(got, err);
            assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
        }
    }

    #[test]
    fn an_unchecked_org_is_stored_with_a_warning() {
        use crate::broker::policy::tests::org_fenced;
        let data = temp("orgs-unknown");
        let mut term = Script::new(false, &[], Some("sntryu_1"));
        let a = with_orgs("s", &["acme"]);
        login_at(&data, &a, Some(vec![org_fenced()]), &mut term).unwrap();
        assert!(term.shown.ends_with("warning: cannot check org `acme`, stored unchecked: no network in this test\n"), "{}", term.shown);
        assert_eq!(home::load(&home::path(&data)).unwrap()["s"].orgs, ["acme"]);
        let _ = std::fs::remove_dir_all(&data);

        let (mut f, _) = orgs_answered(&[("acme", 200, r#"{"slug":"acme"}"#)]);
        let mut term = Script::new(false, &[], Some("sntryu_1"));
        super::login_at(&data, &a, Some(vec![org_fenced()]), &mut term, &mut f).unwrap();
        assert!(term.shown.ends_with("cannot check org `acme`, stored unchecked: its answer names no `id`\n"), "{}", term.shown);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn org_refusals_change_nothing() {
        use crate::broker::policy::tests::org_fenced;
        let data = temp("orgs-refuse");
        let err = login_at(&data, &with_orgs("s", &["acme"]), Some(vec![unfenced()]), &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert_eq!(err.to_string(), "the `sentry` claim has no org fence: --org changes nothing");
        let err = login_at(&data, &with_orgs("s", &["a/b"]), Some(vec![org_fenced()]), &mut Script::new(false, &[], Some("t"))).unwrap_err();
        assert!(err.to_string().starts_with("--org `a/b`"), "{err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());

        login_at(&data, &with_orgs("s", &["acme"]), Some(vec![org_fenced()]), &mut Script::new(false, &[], Some("t"))).unwrap();
        let err = login_at(&data, &with_orgs("s", &["beta"]), None, &mut Script::new(false, &[], Some("t2"))).unwrap_err();
        let want = format!("credential `s` exists: its orgs are `orgs` in {}", home::path(&data).display());
        assert_eq!(err.to_string(), want);
        assert_eq!(Store::in_data(&data).token_now("s").unwrap().unwrap().expose(), "t");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_credential_naming_no_org_gets_a_note() {
        use crate::broker::policy::tests::org_fenced;
        let data = temp("orgs-note");
        let yes = Args { yes: true, ..args("s") };
        let mut term = Script::new(false, &[], Some("t"));
        login_at(&data, &yes, Some(vec![org_fenced()]), &mut term).unwrap();
        let note = format!(
            "note: `s` names no orgs, so the broker refuses its org routes until `orgs` is set in {} \
             (or log in again as a new credential with --org)\n",
            home::path(&data).display()
        );
        assert!(term.shown.ends_with(&note), "{}", term.shown);
        assert!(home::load(&home::path(&data)).unwrap()["s"].orgs.is_empty());

        let mut term = Script::new(false, &[], Some("t2"));
        login_at(&data, &args("s"), None, &mut term).unwrap();
        assert!(term.shown.ends_with(&note), "a re-login, still none: {}", term.shown);
        home::update(&home::path(&data), |h| {
            h.get_mut("s").unwrap().orgs = vec!["acme".into()];
            Ok(())
        })
        .unwrap();
        let mut term = Script::new(false, &[], Some("t3"));
        login_at(&data, &args("s"), None, &mut term).unwrap();
        assert!(!term.shown.contains("note"), "orgs set by hand: {}", term.shown);
        let mut term = Script::new(false, &[], Some("t"));
        login_at(&data, &Args { yes: true, ..args("plain") }, Some(vec![unfenced()]), &mut term).unwrap();
        assert!(!term.shown.contains("note"), "no org fence: {}", term.shown);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn browser_login_stores_the_token_set() {
        use crate::credentials::oauth::tests::{browser_opener, code_provider};
        let challenge = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (port, _) = code_provider(challenge.clone());
        let data = temp("browser");
        let mut gh = other("github");
        gh.pinned.login = vec![browser(port)];
        let a = Args { yes: true, ..args("gh") };
        let mut f = flows(browser_opener(challenge), Box::new(oauth::SystemClock::new()));
        super::login_at(&data, &a, Some(vec![gh]), &mut Script::new(true, &[], None), &mut f).unwrap();
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("gh").unwrap() else { panic!("an OAuth record") };
        assert_eq!((rec.access_token.expose(), rec.client_id.as_str()), ("ghu_live", "Iv1.claims"));
        assert_eq!(rec.refresh_token.unwrap().expose(), "ghr_live");
        assert_eq!(rec.resource, None);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_browser_logins_resource_reaches_the_provider_and_the_record() {
        use crate::credentials::oauth::tests::{browser_opener, code_provider, field, form};
        const RESOURCE: &str = "https://mcp.example.com/mcp";
        let challenge = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (port, seen) = code_provider(challenge.clone());
        let data = temp("browser-resource");
        let mut mcp = other("github");
        let Login::Browser { client_id, authorize_url, token_url, scope, broad, .. } = browser(port) else { unreachable!() };
        mcp.pinned.login = vec![Login::Browser { client_id, authorize_url, token_url, register_url: None, scope, resource: Some(RESOURCE.into()), metadata: None, broad }];
        let a = Args { yes: true, ..args("mcp") };
        let opened = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut open = browser_opener(challenge);
        let log = opened.clone();
        let mut f = flows(
            move |url: &str| {
                log.lock().unwrap().push(url.to_string());
                open(url)
            },
            Box::new(oauth::SystemClock::new()),
        );
        super::login_at(&data, &a, Some(vec![mcp]), &mut Script::new(true, &[], None), &mut f).unwrap();

        let opened = opened.lock().unwrap();
        let query = oauth::form_decode(opened[0].split_once('?').unwrap().1);
        assert_eq!(query.iter().find(|(k, _)| k == "resource").map(|(_, v)| v.as_str()), Some(RESOURCE), "{}", opened[0]);
        let seen = seen.lock().unwrap();
        assert_eq!(field(&form(&seen[0].1), "resource"), Some(RESOURCE));
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("mcp").unwrap() else { panic!("an OAuth record") };
        assert_eq!(rec.resource.as_deref(), Some(RESOURCE));
        let _ = std::fs::remove_dir_all(&data);
    }

    fn registering(port: u16) -> Login {
        let Login::Browser { authorize_url, token_url, scope, broad, .. } = browser(port) else { unreachable!() };
        let register_url = Some(format!("https://127.0.0.1:{port}/register"));
        Login::Browser { client_id: None, authorize_url, token_url, register_url, scope, resource: None, metadata: None, broad }
    }

    #[test]
    fn a_browser_login_with_a_register_url_needs_no_client_id() {
        let paste = Login::Paste { hint: None, create: None };
        let logins = [paste, registering(1)];
        assert_eq!(method_name(choose(&logins, None, false, false, true, true, "k").unwrap()), "browser");
        assert_eq!(method_name(choose(&logins, Some("browser"), false, false, true, true, "k").unwrap()), "browser");
        assert_eq!(method_name(choose(&logins, None, true, false, true, true, "k").unwrap()), "browser", "--client-id still taken");
        assert_eq!(offered(&logins, false, false, true, false).len(), 2);
    }

    #[test]
    fn a_browser_login_naming_no_app_and_no_register_url_needs_a_client_id() {
        let Login::Browser { authorize_url, token_url, scope, broad, .. } = browser(1) else { unreachable!() };
        let home_browser = Login::Browser { client_id: None, authorize_url, token_url, register_url: None, scope, resource: None, metadata: None, broad };
        let paste = Login::Paste { hint: None, create: None };
        let logins = [paste, home_browser.clone()];
        assert_eq!(method_name(choose(&logins, None, false, false, true, true, "k").unwrap()), "paste", "skipped without one");
        assert_eq!(offered(&logins, false, false, true, false).len(), 1);
        let err = choose(&logins, Some("browser"), false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("browser login names no OAuth app: pass --client-id"), "{err}");
        let err = choose(std::slice::from_ref(&home_browser), None, false, false, true, true, "k").unwrap_err().to_string();
        assert!(err.contains("pass --client-id"), "{err}");

        let data = temp("browser-no-client-id");
        let mut c = other("github");
        c.pinned.login = vec![home_browser];
        let a = Args { yes: true, ..args("gh") };
        let err = login_at(&data, &a, Some(vec![c]), &mut Script::new(true, &[], None)).unwrap_err().to_string();
        assert!(err.contains("pass --client-id"), "refused before any network: {err}");
        assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_browser_login_registers_its_client_and_keeps_it() {
        use crate::credentials::oauth::tests::{ISSUED, browser_opener, field, form, registering_provider};
        let challenge = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (port, seen) = registering_provider(challenge.clone(), 201, ISSUED);
        let data = temp("browser-register");
        let mut mcp = other("github");
        mcp.pinned.login = vec![registering(port)];
        let a = Args { yes: true, ..args("mcp") };
        let mut f = flows(browser_opener(challenge), Box::new(oauth::SystemClock::new()));
        super::login_at(&data, &a, Some(vec![mcp]), &mut Script::new(true, &[], None), &mut f).unwrap();
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("mcp").unwrap() else { panic!("an OAuth record") };
        assert_eq!((rec.client_id.as_str(), rec.client_secret.as_ref().map(Secret::expose)), ("dyn-client", Some("REALclientsecret")));
        let seen = seen.lock().unwrap();
        let paths: Vec<&str> = seen.iter().map(|(head, _)| oauth::tests::path(head)).collect();
        assert_eq!(paths, ["/register", "/token"]);
        let exchange = form(&seen[1].1);
        assert_eq!((field(&exchange, "client_id"), field(&exchange, "client_secret")), (Some("dyn-client"), Some("REALclientsecret")));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_client_id_flag_skips_the_registration() {
        use crate::credentials::oauth::tests::{ISSUED, browser_opener, field, form, registering_provider};
        let challenge = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (port, seen) = registering_provider(challenge.clone(), 201, ISSUED);
        let data = temp("browser-register-flag");
        let mut mcp = other("github");
        mcp.pinned.login = vec![registering(port)];
        let a = Args { yes: true, client_id: Some("mine".into()), ..args("mcp") };
        let mut f = flows(browser_opener(challenge), Box::new(oauth::SystemClock::new()));
        super::login_at(&data, &a, Some(vec![mcp]), &mut Script::new(true, &[], None), &mut f).unwrap();
        let Some(Record::OAuth(rec)) = Store::in_data(&data).get("mcp").unwrap() else { panic!("an OAuth record") };
        assert_eq!((rec.client_id.as_str(), rec.client_secret.as_ref()), ("mine", None));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().map(|(head, _)| oauth::tests::path(head)).collect::<Vec<_>>(), ["/token"], "no registration");
        assert_eq!((field(&form(&seen[0].1), "client_id"), field(&form(&seen[0].1), "client_secret")), (Some("mine"), None));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_refused_registration_stores_nothing() {
        use crate::credentials::oauth::tests::{browser_opener, registering_provider};
        let refusal = r#"{"error":"invalid_redirect_uri","error_description":"Redirect URI not allowed"}"#;
        for (status, issued, wants) in [
            (400, refusal, "invalid_redirect_uri (Redirect URI not allowed)"),
            (500, "{}", "the registration endpoint answered 500"),
        ] {
            let challenge = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (port, _) = registering_provider(challenge.clone(), status, issued);
            let data = temp("browser-register-refused");
            let mut mcp = other("github");
            mcp.pinned.login = vec![registering(port)];
            let a = Args { yes: true, ..args("mcp") };
            let mut f = flows(browser_opener(challenge), Box::new(oauth::SystemClock::new()));
            let err = super::login_at(&data, &a, Some(vec![mcp]), &mut Script::new(true, &[], None), &mut f).unwrap_err();
            assert!(format!("{err:#}").contains(wants), "{err:#}");
            assert!(!home::path(&data).exists() && !Store::in_data(&data).path().exists());
            let _ = std::fs::remove_dir_all(&data);
        }
    }

    fn profiled(tag: &str, profiles: &[&str]) -> PathBuf {
        let dir = temp(&format!("{tag}-config"));
        std::fs::create_dir_all(&dir).unwrap();
        let tables: String = profiles.iter().map(|p| format!("[profiles.{p}]\n")).collect();
        std::fs::write(dir.join(crate::config::CONFIG_FILE), tables).unwrap();
        dir
    }

    fn entry(data: &Path, name: &str) -> Option<Entry> {
        home::load(&home::path(data)).unwrap().remove(name)
    }

    fn token(data: &Path, key: &str) -> Option<String> {
        Store::in_data(data).token_now(key).unwrap().map(|t| t.expose().to_string())
    }

    fn strings(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn a_login_for_a_profile_makes_adds_or_replaces_the_secret_only_it_uses() {
        let data = temp("at-profile");
        let login = |name: &str, paste: &str| {
            let mut term = Script::new(false, &[], Some(paste));
            let done = login_at(&data, &args(name), None, &mut term).unwrap();
            (done, term.shown)
        };
        let (done, shown) = login("anthropic@work", "sk-ant-oat01-work");
        assert!(done.starts_with("logged in `anthropic` (anthropic), for profile `work` only; built-in claim version "), "{done}");
        assert!(!shown.contains("profile:") && !shown.contains("warning: several"), "nothing asked: {shown}");
        let e = entry(&data, "anthropic").unwrap();
        assert_eq!((e.profiles, e.for_.is_empty()), (strings(&["work"]), true), "a new credential for `work`, its shared secret");
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work"));

        let (done, _) = login("anthropic@work", "sk-ant-oat01-work-2");
        assert_eq!(done, "logged in `anthropic` (anthropic): secret replaced", "`profiles = [\"work\"]`: replaced in place");
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work-2"));
        assert!(entry(&data, "anthropic").unwrap().for_.is_empty());

        let (done, _) = login("anthropic@personal", "sk-ant-oat01-personal");
        assert_eq!(done, "logged in `anthropic@personal` (anthropic): profile secret added");
        let e = entry(&data, "anthropic").unwrap();
        assert_eq!((e.profiles, e.for_.keys().map(String::as_str).collect::<Vec<_>>()), (strings(&["work"]), vec!["personal"]));
        assert_eq!(token(&data, "anthropic@personal").as_deref(), Some("sk-ant-oat01-personal"));
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work-2"), "`work`'s token kept");

        let (done, _) = login("anthropic@personal", "sk-ant-oat01-personal-2");
        assert_eq!(done, "logged in `anthropic@personal` (anthropic): secret replaced");
        assert_eq!(token(&data, "anthropic@personal").as_deref(), Some("sk-ant-oat01-personal-2"));

        let both = Args { shared_secret: true, ..args("anthropic@work") };
        let err = login_at(&data, &both, None, &mut Script::new(false, &[], Some(OAT))).unwrap_err().to_string();
        assert_eq!(err, "`anthropic@work` is profile `work`'s secret, --shared `anthropic`'s shared one: pass one of them");
        let err = login_at(&data, &args("anthropic@Work"), None, &mut Script::new(false, &[], Some(OAT))).unwrap_err().to_string();
        assert!(err.contains("profile name `Work`"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_login_for_the_only_known_profile_replaces_the_shared_secret_in_place() {
        let data = temp("at-alone");
        login_at(&data, &args("anthropic"), None, &mut Script::new(false, &[], Some(OAT))).unwrap();
        assert_eq!(entry(&data, "anthropic").unwrap().profiles, None);
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-work"));
        let done = login_at(&data, &args("anthropic@work"), None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic` (anthropic): secret replaced", "no other profile uses the shared secret");
        assert!(entry(&data, "anthropic").unwrap().for_.is_empty());
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work"));

        let dir = profiled("at-alone", &["work", "personal"]);
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-work-2"));
        let done = login_at(&data, &Args { dir: dir.clone(), ..args("anthropic@work") }, None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic@work` (anthropic): profile secret added", "`personal` is declared: it may use the shared one");
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work"), "kept");
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_writes_the_shared_secret_and_names_the_profiles_keeping_their_own() {
        let data = temp("shared-secret");
        let dir = profiled("shared-secret", &["work", "personal"]);
        let all = Args { shared_secret: true, dir: dir.clone(), ..args("anthropic") };
        let mut term = Script::new(true, &[], Some(OAT));
        login_at(&data, &all, None, &mut term).unwrap();
        assert!(term.asked.is_empty(), "nothing asked");
        assert_eq!(entry(&data, "anthropic").unwrap().profiles, None, "a new credential: every profile");

        let personal = Args { dir: dir.clone(), ..args("anthropic@personal") };
        login_at(&data, &personal, None, &mut Script::new(false, &[], Some("sk-ant-oat01-personal"))).unwrap();
        let mut term = Script::new(true, &[], Some("sk-ant-oat01-shared"));
        let done = login_at(&data, &all, None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic` (anthropic): secret replaced");
        assert!(term.shown.contains("note: profile personal keeps its own secret (`anthropic@personal`)\n"), "{}", term.shown);
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-shared"));
        assert_eq!(token(&data, "anthropic@personal").as_deref(), Some("sk-ant-oat01-personal"));
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn instance_on(data: &Path, profile: Option<&str>) {
        std::fs::create_dir_all(data).unwrap();
        let profile = profile.map(|p| format!("profile = \"{p}\"\n")).unwrap_or_default();
        std::fs::write(
            data.join("state.toml"),
            format!(
                "[instance.web]\nsandbox = \"web\"\ninstance_id = \"web-id\"\ncontainer = \"devsandbox-web\"\nfolder = \"/src/web\"\n\
                 workspace = \"/workspaces/web\"\ncreated_unix = 1\n{profile}"
            ),
        )
        .unwrap();
    }

    fn placed_on(data: &Path, placed: &[(&str, &str, bool)]) {
        let claim = r#"{"kind":"anthropic","features":[],"version":"v","claim":"","phantom":"p"}"#;
        let entries: Vec<String> = placed
            .iter()
            .map(|(instance, profile, claims)| {
                let claims = if *claims { claim } else { "" };
                format!(
                    r#"{{"id":"P-{instance}","machine":"box","instance":"{instance}","sandbox":"web","root":"/w","profile":{profile},"claims":[{claims}]}}"#
                )
            })
            .collect();
        let text = format!(r#"{{"version":{},"placements":[{}]}}"#, crate::serve::fleet::placements::VERSION, entries.join(","));
        std::fs::write(data.join("placements.json"), text).unwrap();
    }

    #[test]
    fn the_known_profiles_are_the_configs_the_instances_the_placed_ones_the_ones_picked_before_and_the_credentials() {
        let data = temp("known");
        instance_on(&data, Some("oss"));
        let state = crate::state::State::load_at(&data.join("state.toml")).unwrap();
        let dir = profiled("known", &["work", "oss"]);
        let mut e = Entry::new("anthropic", strings(&["team"]));
        e.for_.insert("personal".into(), home::ProfileSecret::default());
        assert_eq!(known_profiles(&known_at(&data, &state, &dir), Some(&e)), ["oss", "personal", "team", "work"]);
        assert_eq!(known_profiles(&home::Known::default(), None), Vec::<String>::new());
        let mut picked = crate::state::State::default();
        picked.last_profile.insert("proj".into(), std::collections::BTreeMap::from([("api".to_string(), "client".to_string())]));
        assert_eq!(known_profiles(&known_at(&data, &picked, &data), None), ["client"], "a profile picked for a sandbox before");

        placed_on(&data, &[("web-2", "\"box-work\"", true), ("idle", "\"box-idle\"", false), ("bare", "null", true)]);
        let host = known_at(&data, &crate::state::State::default(), &data);
        assert_eq!(known_profiles(&host, None), ["box-work"], "a placement holding claims, never one without");
        assert!(host.profileless, "a profile-less placement holding claims");
        std::fs::write(data.join("placements.json"), "not json").unwrap();
        assert_eq!(known_at(&data, &crate::state::State::default(), &data), home::Known::default(), "unreadable: nothing");
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_less_instance_keeps_the_shared_secret_from_a_profiles_login() {
        let data = temp("at-profileless");
        login_at(&data, &args("anthropic"), None, &mut Script::new(false, &[], Some(OAT))).unwrap();
        instance_on(&data, None);
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-work"));
        let done = login_at(&data, &args("anthropic@work"), None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic@work` (anthropic): profile secret added", "the profile-less instance uses the shared one");
        assert_eq!(token(&data, "anthropic").as_deref(), Some(OAT), "kept");
        assert_eq!(token(&data, "anthropic@work").as_deref(), Some("sk-ant-oat01-work"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_placed_instance_keeps_the_shared_secret_from_another_profiles_login() {
        let data = temp("at-placed");
        login_at(&data, &args("anthropic"), None, &mut Script::new(false, &[], Some(OAT))).unwrap();
        placed_on(&data, &[("web-2", "\"work\"", true)]);
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-personal"));
        let done = login_at(&data, &args("anthropic@personal"), None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic@personal` (anthropic): profile secret added", "`work`'s placed instance uses the shared one");
        assert_eq!(token(&data, "anthropic").as_deref(), Some(OAT), "kept");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_bare_name_with_one_known_profile_logs_in_as_before_and_asks_among_several() {
        let none = temp("pick-none");
        let mut term = Script::new(true, &[], Some(OAT));
        login_at(&none, &args("anthropic"), None, &mut term).unwrap();
        assert!(term.asked.is_empty() && !term.shown.contains("profile:"), "{}", term.shown);
        assert_eq!(entry(&none, "anthropic").unwrap().profiles, None, "no profile known: the shared secret");

        let one = temp("pick-one");
        let one_dir = profiled("pick-one", &["work"]);
        let only = Args { dir: one_dir.clone(), ..args("anthropic") };
        let mut term = Script::new(true, &[], Some(OAT));
        login_at(&one, &only, None, &mut term).unwrap();
        assert!(term.asked.is_empty() && !term.shown.contains("profile") && !term.shown.contains("warning: several"), "{}", term.shown);
        assert_eq!(entry(&one, "anthropic").unwrap().profiles, None, "one profile known: the shared secret, as before");
        let mut term = Script::new(true, &[], Some("sk-ant-oat01-again"));
        assert_eq!(login_at(&one, &only, None, &mut term).unwrap(), "logged in `anthropic` (anthropic): secret replaced");
        assert!(entry(&one, "anthropic").unwrap().for_.is_empty(), "replaced in place, no `@` secret");
        assert_eq!(token(&one, "anthropic").as_deref(), Some("sk-ant-oat01-again"));
        let two_dir = profiled("pick-one-two", &["work", "personal"]);
        let at_work = Args { dir: two_dir.clone(), ..args("anthropic@work") };
        login_at(&one, &at_work, None, &mut Script::new(false, &[], Some("sk-ant-oat01-work"))).unwrap();
        let _ = std::fs::remove_dir_all(&two_dir);
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-work-2"));
        assert_eq!(login_at(&one, &only, None, &mut term).unwrap(), "logged in `anthropic@work` (anthropic): secret replaced");
        assert_eq!(token(&one, "anthropic@work").as_deref(), Some("sk-ant-oat01-work-2"), "the profile's own secret");
        assert_eq!(token(&one, "anthropic").as_deref(), Some("sk-ant-oat01-again"), "the shared one kept");

        let dir = profiled("pick-several", &["work", "personal"]);
        let bare = Args { dir: dir.clone(), yes: true, ..args("anthropic") };
        let picked = temp("pick-picked");
        let mut term = Script::new(true, &["personal"], Some(OAT));
        login_at(&picked, &bare, None, &mut term).unwrap();
        assert!(term.shown.starts_with("Log in `anthropic` for"), "{}", term.shown);
        let (choices, default) = &term.asked[0];
        let labels: Vec<(&str, Option<&str>)> = choices.iter().map(|c| (c.label.as_str(), c.hint.as_deref())).collect();
        assert_eq!(
            (labels, *default),
            (
                vec![
                    ("personal", Some("anthropic@personal")),
                    ("work", Some("anthropic@work")),
                    ("shared", Some("anthropic, for profiles without their own secret"))
                ],
                0
            ),
            "--yes doesn't pick"
        );
        assert_eq!(entry(&picked, "anthropic").unwrap().profiles, strings(&["personal"]));
        let mut term = Script::new(true, &["work"], Some("sk-ant-oat01-work"));
        assert_eq!(login_at(&picked, &bare, None, &mut term).unwrap(), "logged in `anthropic@work` (anthropic): profile secret added");
        assert!(term.prompts[0].starts_with("Paste ") && term.prompts[0].ends_with(" for `anthropic@work`"), "{:?}", term.prompts);

        let all = temp("pick-all");
        login_at(&all, &bare, None, &mut Script::new(true, &["shared"], Some(OAT))).unwrap();
        assert_eq!(entry(&all, "anthropic").unwrap().profiles, None);

        let esc = temp("pick-esc");
        let err = login_at(&esc, &bare, None, &mut Script::new(true, &[ESC], Some(OAT))).unwrap_err().to_string();
        assert_eq!(err, "no profile picked: nothing changed");
        assert!(!home::path(&esc).exists() && !Store::in_data(&esc).path().exists());

        let piped = temp("pick-piped");
        let mut term = Script::new(false, &[], Some(OAT));
        login_at(&piped, &bare, None, &mut term).unwrap();
        assert!(term.asked.is_empty());
        assert!(
            term.shown.starts_with(
                "warning: several profiles here (personal, work) and no terminal to pick one on: logging in `anthropic`'s \
                 shared secret, which a future release will refuse; name the secret with `devsandbox login anthropic@personal`, \
                 `devsandbox login anthropic@work` or `devsandbox login anthropic --shared`\n"
            ),
            "{}",
            term.shown
        );
        assert_eq!(entry(&piped, "anthropic").unwrap().profiles, None, "a new credential's `profiles` unset, as before");
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-again"));
        assert_eq!(login_at(&piped, &bare, None, &mut term).unwrap(), "logged in `anthropic` (anthropic): secret replaced");
        assert_eq!(token(&piped, "anthropic").as_deref(), Some("sk-ant-oat01-again"));
        home::update(&home::path(&piped), |h: &mut Home| {
            h.get_mut("anthropic").unwrap().profiles = strings(&["work", "personal"]);
            Ok(())
        })
        .unwrap();
        let mut term = Script::new(false, &[], Some("sk-ant-oat01-third"));
        assert_eq!(login_at(&piped, &bare, None, &mut term).unwrap(), "logged in `anthropic` (anthropic): secret replaced");
        assert!(term.shown.starts_with("warning: several profiles here"), "{}", term.shown);
        assert_eq!(entry(&piped, "anthropic").unwrap().profiles, strings(&["work", "personal"]), "an existing `profiles` untouched");
        for d in [none, one, one_dir, picked, all, esc, piped, dir] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn the_profile_flag_still_grants_a_new_credential_and_names_one_secret_of_an_existing_one() {
        let data = temp("profile-flag");
        let flag = |name: &str, profiles: &[&str]| Args { profiles: strings(profiles).unwrap(), ..args(name) };
        let mut term = Script::new(false, &[], Some(OAT));
        login_at(&data, &flag("anthropic", &["work"]), None, &mut term).unwrap();
        assert!(term.shown.starts_with("warning: --profile is going away: `devsandbox login anthropic@work` does the same\n"), "{}", term.shown);
        assert_eq!(entry(&data, "anthropic").unwrap().profiles, strings(&["work"]));

        let mut term = Script::new(false, &[], Some(OAT));
        let claude = Args { kind: Some("anthropic".into()), ..flag("claude", &["work", "oss"]) };
        login_at(&data, &claude, None, &mut term).unwrap();
        assert!(
            term.shown.starts_with(
                "warning: --profile is going away: log in with `devsandbox login claude --shared`, then set \
                 `profiles` in credentials.toml\n"
            ),
            "{}",
            term.shown
        );
        assert_eq!(entry(&data, "claude").unwrap().profiles, strings(&["work", "oss"]), "the list kept");

        let mut term = Script::new(false, &[], Some("sk-ant-oat01-personal"));
        let done = login_at(&data, &flag("anthropic", &["personal"]), None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic@personal` (anthropic): profile secret added", "read as `anthropic@personal`");
        assert!(
            term.shown.starts_with("warning: --profile is going away: `devsandbox login anthropic@personal` logs in profile `personal`'s secret\n"),
            "{}",
            term.shown
        );
        assert_eq!(entry(&data, "anthropic").unwrap().profiles, strings(&["work"]), "`profiles` untouched");

        let mut term = Script::new(false, &[], Some("sk-ant-oat01-work-2"));
        let done = login_at(&data, &flag("anthropic", &["work"]), None, &mut term).unwrap();
        assert_eq!(done, "logged in `anthropic` (anthropic): secret replaced", "read as `anthropic@work`: `profiles = [\"work\"]`, in place");
        assert_eq!(token(&data, "anthropic").as_deref(), Some("sk-ant-oat01-work-2"));
        assert_eq!(entry(&data, "anthropic").unwrap().for_.keys().map(String::as_str).collect::<Vec<_>>(), ["personal"]);

        let refused = |a: &Args| login_at(&data, a, None, &mut Script::new(false, &[], Some(OAT))).unwrap_err().to_string();
        let err = refused(&flag("anthropic", &["personal", "oss"]));
        assert!(err.starts_with("credential `anthropic` exists: its profiles are `profiles` in"), "{err}");
        assert_eq!(refused(&flag("anthropic@work", &["work"])), "--profile is the old spelling of `anthropic@<profile>`: drop it");
        let file = home::path(&data);
        assert_eq!(
            refused(&Args { shared_secret: true, ..flag("anthropic", &["work"]) }),
            format!(
                "--profile with --shared: drop --profile; the shared secret reaches the profiles in `profiles` of \
                 [anthropic] in {}, set there",
                file.display()
            )
        );
        let new = Args { shared_secret: true, kind: Some("anthropic".into()), ..flag("codex", &["work", "oss"]) };
        assert!(refused(&new).ends_with("set there once this login makes it"));
        assert!(entry(&data, "codex").is_none());
        assert_eq!(token(&data, "anthropic@personal").as_deref(), Some("sk-ant-oat01-personal"), "nothing changed");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn pages_open_in_the_browser_of_the_profile_the_secret_reaches() {
        let data = temp("opener");
        let opened_for = |a: &Args| {
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let mut f = offline();
            let record = seen.clone();
            f.for_profile = Box::new(move |p, _| {
                record.borrow_mut().push(p.map(String::from));
                None
            });
            super::login_at(&data, a, None, &mut Script::new(false, &[], Some(OAT)), &mut f).unwrap();
            seen.borrow().clone()
        };
        let all = Args { shared_secret: true, ..args("anthropic") };
        assert_eq!(opened_for(&all), [None], "a new credential for every profile");
        let dir = profiled("opener", &["work", "personal"]);
        let personal = Args { dir: dir.clone(), ..args("anthropic@personal") };
        assert_eq!(opened_for(&personal), [Some("personal".to_string())], "the profile's own secret");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(opened_for(&all), [None], "the shared secret, `profiles` unset");
        home::update(&home::path(&data), |h: &mut Home| {
            h.get_mut("anthropic").unwrap().profiles = strings(&["work"]);
            Ok(())
        })
        .unwrap();
        assert_eq!(opened_for(&all), [Some("work".to_string())], "the shared secret's only profile");
        assert_eq!(opened_for(&args("anthropic@work")), [Some("work".to_string())], "replaced in place");
        home::update(&home::path(&data), |h: &mut Home| {
            h.get_mut("anthropic").unwrap().profiles = strings(&["personal", "work"]);
            Ok(())
        })
        .unwrap();
        assert_eq!(opened_for(&all), [Some("work".to_string())], "`personal` uses its own secret, not the shared one");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_token_page_names_the_profiles_the_secret_reaches() {
        use crate::credentials::home::tests::github;
        let data = temp("page-reach");
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let mut f = offline();
        let seen = opened.clone();
        f.open = Box::new(move |url| seen.borrow_mut().push(url.to_string()));
        let paste = |name: &str| Args { yes: true, method: Some("paste".into()), ..args(name) };
        let mut login = |a: &Args, claims: Option<Vec<Claim>>, token: &str| {
            super::login_at(&data, a, claims, &mut Script::new(true, &[], Some(token)), &mut f).unwrap();
            opened.borrow_mut().pop().expect("the page opened")
        };
        login(&paste("gh"), Some(vec![github()]), "github_pat_1");
        home::update(&home::path(&data), |h: &mut Home| {
            h.get_mut("gh").unwrap().profiles = strings(&["personal", "work"]);
            Ok(())
        })
        .unwrap();
        let url = login(&paste("gh@personal"), None, "github_pat_2");
        assert!(url.contains("description=devsandbox%20credential%20gh%2C%20profiles%3A%20personal&"), "{url}");
        let url = login(&Args { shared_secret: true, ..paste("gh") }, None, "github_pat_3");
        assert!(url.contains("description=devsandbox%20credential%20gh%2C%20profiles%3A%20work&"), "`personal` has its own: {url}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_method_question_and_the_paste_prompt_name_the_secret() {
        let data = temp("names-secret");
        let mut two = sentry();
        two.pinned.login = vec![
            Login::Paste { hint: None, create: None },
            Login::Device { client_id: Some("c".into()), device_url: "https://x/d".into(), token_url: "https://x/t".into(), scope: None, broad: false },
        ];
        let mut term = Script::new(true, &["Approve", "paste"], Some("tok"));
        let done = login_at(&data, &args("s@work"), Some(vec![two.clone()]), &mut term).unwrap();
        assert!(term.shown.contains("Approve this claim for `s`?") && term.shown.contains("Log in `s` by"), "{}", term.shown);
        assert_eq!(term.prompts, ["Paste the `s` secret"], "a new credential's shared secret");
        assert!(done.starts_with("logged in `s` (sentry), for profile `work` only; claim version "), "{done}");
        let mut term = Script::new(true, &["paste"], Some("tok-2"));
        let done = login_at(&data, &args("s@personal"), Some(vec![two]), &mut term).unwrap();
        assert!(term.shown.contains("Log in `s@personal` by"), "{}", term.shown);
        assert_eq!(term.prompts, ["Paste the `s@personal` secret"]);
        assert_eq!(done, "logged in `s@personal` (sentry): profile secret added");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_profile_is_picked_before_the_claim_is_approved_and_bad_flags_are_refused_before_both() {
        let dir = profiled("pick-order", &["work", "personal"]);
        let bare = Args { dir: dir.clone(), method: Some("paste".into()), ..args("sentry-work") };
        let data = temp("pick-order");
        let mut term = Script::new(true, &["work", "Approve"], Some("tok"));
        login_at(&data, &bare, Some(vec![sentry()]), &mut term).unwrap();
        let pick = term.shown.find("Log in `sentry-work` for").expect("the pick");
        let approve = term.shown.find("Approve this claim for `sentry-work`?").expect("the approval");
        assert!(pick < approve, "{}", term.shown);
        assert_eq!(entry(&data, "sentry-work").unwrap().profiles, strings(&["work"]));

        let esc = temp("pick-order-esc");
        let mut term = Script::new(true, &[ESC], Some("tok"));
        let err = login_at(&esc, &bare, Some(vec![sentry()]), &mut term).unwrap_err().to_string();
        assert_eq!(err, "no profile picked: nothing changed");
        assert!(term.asked.len() == 1 && !term.shown.contains("Approve"), "{}", term.shown);

        for (a, want) in [
            (Args { broad: true, ..args("sentry-work") }, "the `sentry` claim takes no broad token"),
            (Args { orgs: vec!["acme".into()], ..args("sentry-work") }, "the `sentry` claim has no org fence"),
            (Args { method: Some("browser".into()), ..args("sentry-work") }, "logs in by"),
            (Args { client_id: Some("c".into()), method: Some("paste".into()), ..args("sentry-work") }, "--client-id is for the device"),
            (Args { owner: Some("acme".into()), method: Some("device".into()), ..args("sentry-work") }, "--owner is for a paste login"),
        ] {
            let mut term = Script::new(true, &[], Some("tok"));
            let err = login_at(&esc, &Args { dir: dir.clone(), ..a }, Some(vec![unfenced()]), &mut term).unwrap_err().to_string();
            assert!(err.contains(want), "{want}: {err}");
            assert!(term.asked.is_empty(), "refused before the pick: {}", term.shown);
        }
        assert!(!home::path(&esc).exists() && !Store::in_data(&esc).path().exists());
        for d in [data, esc, dir] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn a_broad_login_for_a_profile_makes_a_broad_credential_for_it() {
        use crate::credentials::home::tests::github;
        let data = temp("broad-profile");
        let a = Args { broad: true, yes: true, method: Some("paste".into()), ..args("gh@work") };
        let done = login_at(&data, &a, Some(vec![github()]), &mut Script::new(false, &[], Some("gho_x"))).unwrap();
        assert!(done.starts_with("logged in `gh` (github), for profile `work` only; claim version "), "{done}");
        let e = entry(&data, "gh").unwrap();
        assert_eq!((e.broad, e.profiles, e.for_.is_empty()), (true, strings(&["work"]), true));
        assert_eq!(token(&data, "gh").as_deref(), Some("gho_x"));
        let _ = std::fs::remove_dir_all(&data);
    }
}
