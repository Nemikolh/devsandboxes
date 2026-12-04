//! Feature updates: a feature's `customizations.devsandbox.updates` (a
//! command baked in its image that refreshes a `${sharedVolumes}` dir its
//! sandboxes mount read-only, whatever the feature's mount says) and the
//! config's per-update intervals. The [`LABEL`] on the features image is what
//! `devsandbox update` runs from, whatever the features declare since.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{parse_shorthand, parse_shorthand_with_source_kind, Mount, INSTANCE_VARS};

pub const LABEL: &str = "devsandbox.updates";

pub const DEFAULT_EVERY: Duration = Duration::from_secs(7 * DAY);

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

const MAX_NAME: usize = 32;

const SHARED_VOLUMES: &str = "${sharedVolumes}/";

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code, reason = "`every` is read by the daemon, unix-only"))]
pub struct Update {
    pub name: String,
    pub mount: String,
    pub command: Vec<String>,
    pub every: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code, reason = "read by the daemon, unix-only"))]
pub enum Interval {
    Never,
    Every(Duration),
}

impl Interval {
    pub fn parse(s: &str) -> Result<Self> {
        if s == "never" {
            return Ok(Interval::Never);
        }
        parse_duration(s).map(Interval::Every)
    }
}

impl<'de> Deserialize<'de> for Interval {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Interval::parse(&s).map_err(|e| serde::de::Error::custom(format!("{e:#}")))
    }
}

pub fn parse_duration(s: &str) -> Result<Duration> {
    let bad = || anyhow::anyhow!("`{}` isn't a duration (`<n>h`, `<n>d` or `<n>w`, e.g. `7d`)", s.escape_debug());
    let unit = match s.chars().last() {
        Some('h') => HOUR,
        Some('d') => DAY,
        Some('w') => WEEK,
        _ => return Err(bad()),
    };
    let digits = &s[..s.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    if n == 0 {
        return Err(bad());
    }
    n.checked_mul(unit).map(Duration::from_secs).ok_or_else(bad)
}

pub fn check_name(name: &str) -> Result<()> {
    let lower_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let ok = name.len() <= MAX_NAME
        && name.bytes().next().is_some_and(lower_alnum)
        && name.bytes().all(|b| lower_alnum(b) || b == b'-');
    if !ok {
        bail!(
            "update name `{}`: lowercase letters, digits and `-`, starting with a letter or digit, at most {MAX_NAME}",
            name.escape_debug()
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpdate {
    name: String,
    mount: String,
    command: Vec<String>,
    every: Option<String>,
}

pub fn from_customizations(feature: &str, customizations: Option<&Value>, mounts: &[Mount]) -> Result<Vec<Update>> {
    let updates = match customizations.and_then(|c| c.pointer("/devsandbox/updates")) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(updates) => updates,
    };
    let Some(list) = updates.as_array() else {
        bail!("feature `{feature}`: `customizations.devsandbox.updates` must be a list");
    };
    let mut parsed: Vec<Update> = Vec::new();
    for (i, value) in list.iter().enumerate() {
        let label = match value.get("name").and_then(Value::as_str) {
            Some(name) => format!("update `{name}`"),
            None => format!("update #{}", i + 1),
        };
        let update = parse(value, mounts).with_context(|| format!("feature `{feature}`: {label}"))?;
        if parsed.iter().any(|u| u.name == update.name) {
            bail!("feature `{feature}`: update `{}` is declared twice", update.name);
        }
        parsed.push(update);
    }
    Ok(parsed)
}

fn parse(value: &Value, mounts: &[Mount]) -> Result<Update> {
    let raw: RawUpdate = serde_json::from_value(value.clone())?;
    check_name(&raw.name)?;
    check_mount(&raw.mount, mounts).context("`mount`")?;
    check_command(&raw.command)?;
    let every = match &raw.every {
        None => DEFAULT_EVERY,
        Some(s) => parse_duration(s).context("`every`")?,
    };
    Ok(Update { name: raw.name, mount: raw.mount, command: raw.command, every })
}

fn check_command(command: &[String]) -> Result<()> {
    match command.first() {
        None => bail!("`command` is empty"),
        Some(program) if !program.starts_with('/') => {
            bail!("`command`: `{}` must be an absolute path", program.escape_debug())
        }
        Some(_) => Ok(()),
    }
}

fn under_shared_volumes(source: &str) -> bool {
    source
        .strip_prefix(SHARED_VOLUMES)
        .is_some_and(|rest| !rest.is_empty() && rest.split('/').all(|seg| seg != ".."))
}

fn mount_source(target: &str, mounts: &[Mount]) -> Option<String> {
    mounts.iter().find_map(|m| {
        let (source, t) = match m {
            Mount::Shorthand(s) => parse_shorthand(s).map(|(_, source, t, _)| (source, t)).ok()?,
            Mount::Object(o) => (o.source.clone(), o.target.clone()),
        };
        if t == target { source } else { None }
    })
}

fn check_mount(target: &str, mounts: &[Mount]) -> Result<()> {
    let found = mounts.iter().find_map(|m| {
        let (kind, source, t, file) = match m {
            Mount::Shorthand(s) => parse_shorthand_with_source_kind(s)
                .map(|((kind, source, t, _), source_kind)| (kind, source, t, source_kind == Some(true)))
                .ok()?,
            Mount::Object(o) => {
                (o.kind.clone(), o.source.clone(), o.target.clone(), o.source_kind.as_deref() == Some("file"))
            }
        };
        (t == target).then_some((kind, source, file))
    });
    let Some((kind, source, file)) = found else {
        bail!("`{}` isn't the target of one of the feature's `mounts`", target.escape_debug());
    };
    let shared = source
        .as_deref()
        .is_some_and(|s| under_shared_volumes(s) && !INSTANCE_VARS.iter().any(|v| s.contains(v)));
    if kind.as_deref().unwrap_or("bind") != "bind" || !shared || file {
        bail!("`{}` must be a bind of a dir under `${{sharedVolumes}}` every instance shares", target.escape_debug());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baked {
    pub feature: String,
    pub update: Update,
    pub source: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelEntry {
    feature: String,
    name: String,
    mount: String,
    source: String,
    command: Vec<String>,
    every: String,
}

pub fn baked(feature: &str, updates: &[Update], mounts: &[Mount]) -> Vec<Baked> {
    updates
        .iter()
        .filter_map(|u| {
            let source = mount_source(&u.mount, mounts)?;
            Some(Baked { feature: feature.to_string(), update: u.clone(), source })
        })
        .collect()
}

pub fn to_label(baked: &[Baked]) -> String {
    let mut entries: Vec<LabelEntry> = baked
        .iter()
        .map(|b| LabelEntry {
            feature: b.feature.clone(),
            name: b.update.name.clone(),
            mount: b.update.mount.clone(),
            source: b.source.clone(),
            command: b.update.command.clone(),
            every: format!("{}h", (b.update.every.as_secs() / HOUR).max(1)),
        })
        .collect();
    entries.sort_by(|a, b| (&a.name, &a.feature).cmp(&(&b.name, &b.feature)));
    escape_dollars(&serde_json::to_string(&entries).expect("strings serialize"))
}

fn escape_dollars(json: &str) -> String {
    json.replace('$', "\\u0024")
}

pub fn from_label(json: &str) -> Result<Vec<Baked>> {
    let entries: Vec<LabelEntry> = serde_json::from_str(json).context("label `devsandbox.updates`")?;
    let mut parsed: Vec<Baked> = Vec::new();
    for entry in entries {
        let name = entry.name.clone();
        let baked = check_entry(entry).with_context(|| format!("label `devsandbox.updates`: update `{name}`"))?;
        if parsed.iter().any(|b| b.update.name == baked.update.name) {
            bail!("label `devsandbox.updates`: update `{}` is declared twice", baked.update.name);
        }
        parsed.push(baked);
    }
    Ok(parsed)
}

fn check_entry(entry: LabelEntry) -> Result<Baked> {
    check_name(&entry.name)?;
    if !entry.mount.starts_with('/') {
        bail!("`mount`: `{}` must be an absolute path", entry.mount.escape_debug());
    }
    if !under_shared_volumes(&entry.source) || INSTANCE_VARS.iter().any(|v| entry.source.contains(v)) {
        bail!("`source`: `{}` must be a dir under `${{sharedVolumes}}` every instance shares", entry.source.escape_debug());
    }
    check_command(&entry.command)?;
    let every = parse_duration(&entry.every).context("`every`")?;
    Ok(Baked {
        feature: entry.feature,
        update: Update { name: entry.name, mount: entry.mount, command: entry.command, every },
        source: entry.source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mounts() -> Vec<Mount> {
        serde_json::from_value(json!([
            {"type": "bind", "source": "${sharedVolumes}/gh-bin", "target": "/var/lib/gh/bin"},
            "type=bind,source=${sharedVolumes}/tool,target=/opt/tool",
            {"type": "bind", "source": "${sharedVolumes}/ro", "target": "/ro", "readonly": true},
            {"type": "bind", "source": "/etc/hosts", "target": "/host"},
            {"type": "volume", "source": "${sharedVolumes}/v", "target": "/vol"},
            {"type": "bind", "source": "${sharedVolumes}/../x", "target": "/up"},
            {"type": "bind", "source": "${sharedVolumes}/x/${instance}", "target": "/each"},
            {"source": "${sharedVolumes}/f", "target": "/file", "sourceKind": "file"},
            "source=${sharedVolumes}/g,target=/file2,source-kind=file",
            "source=${sharedVolumes}/tool.d,target=/dotted,source-kind=dir",
        ]))
        .unwrap()
    }

    fn custom(updates: Value) -> Value {
        json!({"devsandbox": {"updates": updates}})
    }

    fn parse_one(update: Value) -> Result<Vec<Update>> {
        from_customizations("gh", Some(&custom(json!([update]))), &mounts())
    }

    fn err(update: Value) -> String {
        format!("{:#}", parse_one(update).unwrap_err())
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("2d").unwrap(), Duration::from_secs(2 * 86400));
        assert_eq!(parse_duration("1w").unwrap(), Duration::from_secs(7 * 86400));
        for bad in ["", "h", "0d", "1", "1m", "1.5d", "+1d", "-1d", " 1d", "1d ", "99999999999999999999w", "1H"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Interval::parse("never").unwrap(), Interval::Never);
        assert_eq!(Interval::parse("3h").unwrap(), Interval::Every(Duration::from_secs(3 * 3600)));
        assert!(Interval::parse("Never").is_err());
    }

    #[test]
    fn names() {
        for ok in ["gh", "0", "a-b-1", &"a".repeat(32)] {
            check_name(ok).unwrap();
        }
        for bad in ["", "-a", "A", "a_b", "a.b", &"a".repeat(33)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_with_default_every() {
        let updates = from_customizations(
            "gh",
            Some(&custom(json!([
                {"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/usr/local/lib/gh/gh-update", "/var/lib/gh/bin"]},
                {"name": "tool", "mount": "/opt/tool", "command": ["/bin/up"], "every": "1d"},
            ]))),
            &mounts(),
        )
        .unwrap();
        assert_eq!(
            updates,
            [
                Update {
                    name: "gh".into(),
                    mount: "/var/lib/gh/bin".into(),
                    command: vec!["/usr/local/lib/gh/gh-update".into(), "/var/lib/gh/bin".into()],
                    every: DEFAULT_EVERY,
                },
                Update {
                    name: "tool".into(),
                    mount: "/opt/tool".into(),
                    command: vec!["/bin/up".into()],
                    every: Duration::from_secs(86400),
                },
            ]
        );
    }

    #[test]
    fn absent_is_empty() {
        assert!(from_customizations("x", None, &[]).unwrap().is_empty());
        assert!(from_customizations("x", Some(&json!({"vscode": {}})), &[]).unwrap().is_empty());
        assert!(from_customizations("x", Some(&json!({"devsandbox": {"updates": null}})), &[]).unwrap().is_empty());
    }

    #[test]
    fn refusals() {
        let e = format!("{:#}", from_customizations("gh", Some(&custom(json!({}))), &[]).unwrap_err());
        assert!(e.contains("must be a list"), "{e}");

        let ok = |extra: Value| {
            let mut v = json!({"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/bin/up"]});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        let cases = [
            (ok(json!({"extra": 1})), "unknown field `extra`"),
            (ok(json!({"name": "Gh"})), "update name `Gh`"),
            (json!({"mount": "/var/lib/gh/bin", "command": ["/bin/up"]}), "update #1: missing field `name`"),
            (ok(json!({"command": []})), "`command` is empty"),
            (ok(json!({"command": ["up"]})), "must be an absolute path"),
            (ok(json!({"every": "0d"})), "`every`"),
            (ok(json!({"every": "never"})), "`every`"),
            (ok(json!({"mount": "/nope"})), "isn't the target of one of the feature's `mounts`"),
            (ok(json!({"mount": "/host"})), "must be a bind of a dir under `${sharedVolumes}`"),
            (ok(json!({"mount": "/vol"})), "must be a bind of a dir under `${sharedVolumes}`"),
            (ok(json!({"mount": "/up"})), "must be a bind of a dir under `${sharedVolumes}`"),
            (ok(json!({"mount": "/each"})), "every instance shares"),
            (ok(json!({"mount": "/file"})), "must be a bind of a dir under `${sharedVolumes}`"),
            (ok(json!({"mount": "/file2"})), "must be a bind of a dir under `${sharedVolumes}`"),
        ];
        for (update, want) in cases {
            let e = err(update.clone());
            assert!(e.starts_with("feature `gh`: update"), "{e}");
            assert!(e.contains(want), "{update}: {e}");
        }

        let twice = json!([
            {"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/bin/up"]},
            {"name": "gh", "mount": "/opt/tool", "command": ["/bin/up"]},
        ]);
        let e = format!("{:#}", from_customizations("gh", Some(&custom(twice)), &mounts()).unwrap_err());
        assert!(e.contains("update `gh` is declared twice"), "{e}");
        parse_one(json!({"name": "gh", "mount": "/dotted", "command": ["/bin/up"]})).unwrap();
    }

    #[test]
    fn label_has_no_dollar_because_podman_expands_them_in_label_values() {
        let updates = parse_one(json!({"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/bin/up", "$HOME"]})).unwrap();
        let label = to_label(&baked("gh", &updates, &mounts()));
        assert!(!label.contains('$'), "{label}");
        assert_eq!(from_label(&label).unwrap()[0].update.command, ["/bin/up", "$HOME"]);
    }

    #[test]
    fn label_is_the_same_whatever_the_declaration_order() {
        let both = parse_one(json!({"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/bin/up"]})).unwrap();
        let tool = parse_one(json!({"name": "tool", "mount": "/opt/tool", "command": ["/bin/up"]})).unwrap();
        let mut forward = baked("a", &both, &mounts());
        forward.extend(baked("b", &tool, &mounts()));
        let backward: Vec<Baked> = forward.iter().rev().cloned().collect();
        assert_eq!(to_label(&forward), to_label(&backward));
    }

    #[test]
    fn readonly_flag_on_the_feature_mount_is_irrelevant() {
        parse_one(json!({"name": "ro", "mount": "/ro", "command": ["/bin/up"]})).unwrap();
    }

    #[test]
    fn label_round_trip() {
        let updates = from_customizations(
            "gh",
            Some(&custom(json!([
                {"name": "tool", "mount": "/opt/tool", "command": ["/bin/up", "x"], "every": "2d"},
                {"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/usr/local/lib/gh/gh-update", "/var/lib/gh/bin"]},
            ]))),
            &mounts(),
        )
        .unwrap();
        let baked = baked("ghcr.io/x/gh:1", &updates, &mounts());
        assert_eq!(baked.iter().map(|b| b.source.as_str()).collect::<Vec<_>>(), ["${sharedVolumes}/tool", "${sharedVolumes}/gh-bin"]);
        let label = to_label(&baked);
        assert!(!label.contains('$'), "{label}");
        assert!(label.starts_with(r#"[{"feature":"ghcr.io/x/gh:1","name":"gh","mount":"/var/lib/gh/bin","source":"\u0024{sharedVolumes}/gh-bin","#), "{label}");
        let mut back = from_label(&label).unwrap();
        back.sort_by(|a, b| b.update.name.cmp(&a.update.name));
        assert_eq!(back, baked);
        assert_eq!(to_label(&[]), "[]");
        assert!(from_label("[]").unwrap().is_empty());
    }

    #[test]
    fn label_refusals() {
        let ok = |extra: Value| {
            let mut v = json!({"feature": "f", "name": "gh", "mount": "/m", "source": "${sharedVolumes}/gh", "command": ["/bin/up"], "every": "7d"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!([v]).to_string()
        };
        from_label(&ok(json!({}))).unwrap();
        let cases = [
            (ok(json!({"extra": 1})), "unknown field `extra`"),
            (ok(json!({"name": "Gh"})), "update name `Gh`"),
            (ok(json!({"mount": "m"})), "`mount`: `m` must be an absolute path"),
            (ok(json!({"source": "/etc"})), "`source`"),
            (ok(json!({"source": "${sharedVolumes}/"})), "`source`"),
            (ok(json!({"source": "${sharedVolumes}/../x"})), "`source`"),
            (ok(json!({"source": "${sharedVolumes}/a/${instance}"})), "`source`"),
            (ok(json!({"source": "${sharedVolumes}/${devcontainerId}"})), "`source`"),
            (ok(json!({"command": []})), "`command` is empty"),
            (ok(json!({"command": ["up"]})), "must be an absolute path"),
            (ok(json!({"every": "0h"})), "`every`"),
            ("{}".to_string(), "label `devsandbox.updates`"),
        ];
        for (label, want) in cases {
            let e = format!("{:#}", from_label(&label).unwrap_err());
            assert!(e.contains(want), "{label}: {e}");
        }
        let one = json!({"feature": "f", "name": "gh", "mount": "/m", "source": "${sharedVolumes}/gh", "command": ["/bin/up"], "every": "7d"});
        let e = format!("{:#}", from_label(&json!([one, one]).to_string()).unwrap_err());
        assert!(e.contains("update `gh` is declared twice"), "{e}");
    }
}
