//! `devsandbox ls`: no docker. `--json` shares the snapshot's `SandboxRow`
//! (structured services and extends, config hash, issues) so a UI gets the
//! TUI's data: resolve failures become `?` rows, an empty config emits
//! `data: []`, and a state that won't load (or a root without a project id)
//! reads as no identity notes acked, not an error. [`render_json`],
//! [`none_defined`], [`Line::of_row`] and [`table`] are shared with the
//! re-run on a machine (`machines::cli::calls`). A sandbox's feature problems
//! (a missing local feature folder) are warned here, not only at `run`.

use std::path::Path;

use anyhow::{Context, Result};
use toml::Value;

use crate::commands::Envelope;
use crate::config::Config;
use crate::render::Cell;
use crate::style::{Role, Style};

const HEADERS: [&str; 5] = ["NAME", "SOURCE", "FOLDER", "SERVICES", "EXTENDS"];

pub fn ls(dir: &Path, json: bool) -> Result<()> {
    let config = Config::load(dir)?;

    if json {
        let acked = crate::commands::services::project_id(dir)
            .ok()
            .and_then(|p| crate::state::State::load().ok()?.identity_acks.remove(&p))
            .unwrap_or_default();
        let (rows, _errors) = crate::snapshot::sandbox_rows(dir, &config, &acked);
        println!("{}", render_json(&rows)?);
        return Ok(());
    }

    let sandboxes = config.resolve_all()?;
    if sandboxes.is_empty() {
        println!("{}", none_defined(&crate::config::display_path(dir)));
        return Ok(());
    }

    let mut lines = Vec::with_capacity(sandboxes.len());
    for sandbox in &sandboxes {
        for issue in crate::features::feature_issues(dir, sandbox.properties.features.as_ref()) {
            eprintln!("warning: sandbox `{}`: {issue}", sandbox.name);
        }
        lines.push(Line {
            name: sandbox.name.clone(),
            source: sandbox.source(),
            folder: sandbox.folder().map(str::to_string),
            services: sandbox
                .properties
                .services
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|s| s.join(", ")),
            extends: config
                .sandboxes
                .get(&sandbox.name)
                .and_then(|table| table.get("extends"))
                .and_then(extends_names),
        });
    }
    print!("{}", table(Style::stdout(), &lines));
    Ok(())
}

pub(crate) fn render_json(rows: &[crate::snapshot::SandboxRow]) -> Result<String> {
    serde_json::to_string_pretty(&Envelope::new(rows)).context("serialize sandboxes")
}

pub(crate) fn none_defined(dir: &Path) -> String {
    format!("no sandboxes defined in {}", dir.display())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub name: String,
    pub source: String,
    pub folder: Option<String>,
    pub services: Option<String>,
    pub extends: Option<String>,
}

impl Line {
    pub(crate) fn of_row(row: &crate::snapshot::SandboxRow) -> Line {
        let joined = |v: &[String]| (!v.is_empty()).then(|| v.join(", "));
        Line {
            name: row.name.clone(),
            source: row.source.clone(),
            folder: row.folder.clone(),
            services: joined(&row.services),
            extends: joined(&row.extends),
        }
    }
}

pub(crate) fn table(style: Style, lines: &[Line]) -> String {
    let opt = |v: &Option<String>| match v {
        Some(v) => Cell::from(v.as_str()),
        None => Cell::new("-", Role::Dim),
    };
    let rows: Vec<[Cell; 5]> = lines
        .iter()
        .map(|l| [Cell::new(l.name.as_str(), Role::Name), l.source.as_str().into(), opt(&l.folder), opt(&l.services), opt(&l.extends)])
        .collect();
    crate::render::table(style, &HEADERS, &rows)
}

fn extends_names(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let names: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            if names.is_empty() {
                None
            } else {
                Some(names.join(", "))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_dashes_missing_columns() {
        let line = Line { name: "a".into(), source: "image x".into(), folder: None, services: Some("db".into()), extends: None };
        assert_eq!(
            table(Style::plain(), &[line]),
            "NAME  SOURCE   FOLDER  SERVICES  EXTENDS\na     image x  -       db        -\n"
        );
    }

    #[test]
    fn extends_string_and_array() {
        assert_eq!(
            extends_names(&Value::String("base".into())),
            Some("base".to_string())
        );
        let arr = Value::Array(vec![Value::String("a".into()), Value::String("b".into())]);
        assert_eq!(extends_names(&arr), Some("a, b".to_string()));
        assert_eq!(extends_names(&Value::Array(vec![])), None);
        assert_eq!(extends_names(&Value::Integer(1)), None);
    }
}
