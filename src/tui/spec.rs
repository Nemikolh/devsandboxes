//! Declarative table of the prompt's command grammar. Both the parser and the
//! tab completer read this one table, so a new flag or command cannot drift
//! between the two. I/O-free.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgValue {
    Instance,
    InstanceOrService,
    Service,
    Sandbox,
    Branch,
    Profile,
    Free,
}

#[derive(Debug)]
pub struct FlagSpec {
    pub name: &'static str,
    pub value: Option<ArgValue>,
}

#[derive(Debug)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub flags: &'static [FlagSpec],
    pub positionals: &'static [ArgValue],
    pub trailing: bool,
}

pub const SPECS: &[CommandSpec] = &[
    CommandSpec {
        name: "run",
        aliases: &[],
        usage: "run <sandbox> [--name n] [--branch b] [--base ref] [--place]",
        flags: &[
            FlagSpec { name: "--name", value: Some(ArgValue::Free) },
            FlagSpec { name: "--branch", value: Some(ArgValue::Branch) },
            FlagSpec { name: "--base", value: Some(ArgValue::Free) },
            FlagSpec { name: "--place", value: None },
        ],
        positionals: &[ArgValue::Sandbox],
        trailing: false,
    },
    CommandSpec {
        name: "exec",
        aliases: &[],
        usage: "exec <instance> <cmd…>",
        flags: &[],
        positionals: &[ArgValue::Instance],
        trailing: true,
    },
    CommandSpec {
        name: "code",
        aliases: &[],
        usage: "code <instance> [--goto path[:line[:col]]] [--allow-credential-leak]",
        flags: &[
            FlagSpec { name: "--goto", value: Some(ArgValue::Free) },
            FlagSpec { name: "--allow-credential-leak", value: None },
        ],
        positionals: &[ArgValue::Instance],
        trailing: false,
    },
    CommandSpec {
        name: "rm",
        aliases: &[],
        usage: "rm [--force] <instance>",
        flags: &[FlagSpec { name: "--force", value: None }],
        positionals: &[ArgValue::Instance],
        trailing: false,
    },
    CommandSpec {
        name: "rename",
        aliases: &[],
        usage: "rename <instance> <new-name>",
        flags: &[],
        positionals: &[ArgValue::Instance, ArgValue::Free],
        trailing: false,
    },
    CommandSpec {
        name: "profile",
        aliases: &[],
        usage: "profile <instance> <profile>",
        flags: &[],
        positionals: &[ArgValue::Instance, ArgValue::Profile],
        trailing: false,
    },
    CommandSpec {
        name: "stop",
        aliases: &[],
        usage: "stop <instance>",
        flags: &[],
        positionals: &[ArgValue::Instance],
        trailing: false,
    },
    CommandSpec {
        name: "start",
        aliases: &[],
        usage: "start <instance>",
        flags: &[],
        positionals: &[ArgValue::Instance],
        trailing: false,
    },
    CommandSpec {
        name: "rebuild",
        aliases: &["recreate"],
        usage: "rebuild [--force] <instance>",
        flags: &[FlagSpec { name: "--force", value: None }],
        positionals: &[ArgValue::InstanceOrService],
        trailing: false,
    },
    CommandSpec {
        name: "port",
        aliases: &[],
        usage: "port <instance> [--service s] [--address a] <[host:]port>",
        flags: &[
            FlagSpec { name: "--service", value: Some(ArgValue::Service) },
            FlagSpec { name: "--address", value: Some(ArgValue::Free) },
        ],
        positionals: &[ArgValue::Instance, ArgValue::Free],
        trailing: false,
    },
    CommandSpec { name: "access", aliases: &[], usage: "access", flags: &[], positionals: &[], trailing: false },
    CommandSpec { name: "pair", aliases: &[], usage: "pair", flags: &[], positionals: &[], trailing: false },
    CommandSpec {
        name: "device-rename",
        aliases: &[],
        usage: "device-rename <device> <name…>",
        flags: &[],
        positionals: &[ArgValue::Free],
        trailing: true,
    },
];

pub fn find(cmd: &str) -> Option<&'static CommandSpec> {
    SPECS.iter().find(|s| s.name == cmd || s.aliases.contains(&cmd))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedArgs {
    pub flags: Vec<&'static str>,
    pub values: Vec<(&'static str, String)>,
    pub positionals: Vec<String>,
    pub trailing: Vec<String>,
}

impl ParsedArgs {
    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.iter().rev().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }
}

pub fn parse_args(spec: &CommandSpec, tokens: &[&str]) -> Result<ParsedArgs, String> {
    let mut out = ParsedArgs::default();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if spec.trailing && out.positionals.len() == spec.positionals.len() {
            out.trailing.extend(tokens[i..].iter().map(|s| (*s).to_string()));
            break;
        }
        if tok.starts_with("--") {
            let Some(flag) = spec.flags.iter().find(|f| f.name == tok) else {
                return Err(format!("unknown flag `{tok}`"));
            };
            match flag.value {
                Some(_) => {
                    let val = tokens
                        .get(i + 1)
                        .ok_or_else(|| format!("`{}` needs a value", flag.name))?;
                    out.values.push((flag.name, (*val).to_string()));
                    i += 2;
                    continue;
                }
                None => out.flags.push(flag.name),
            }
        } else {
            if out.positionals.len() == spec.positionals.len() {
                return Err(format!("unexpected argument `{tok}`"));
            }
            out.positionals.push(tok.to_string());
        }
        i += 1;
    }
    if out.positionals.len() < spec.positionals.len() || (spec.trailing && out.trailing.is_empty())
    {
        return Err(format!("usage: {}", spec.usage));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<ParsedArgs, String> {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let (cmd, rest) = tokens.split_first().expect("test lines have a command");
        parse_args(find(cmd).expect("test lines use known commands"), rest)
    }

    #[test]
    fn find_resolves_names_and_aliases() {
        assert_eq!(find("run").map(|s| s.name), Some("run"));
        assert_eq!(find("recreate").map(|s| s.name), Some("rebuild"));
        assert_eq!(find("rebuild").map(|s| s.name), Some("rebuild"));
        assert!(find("frobnicate").is_none());
        assert!(find("").is_none());
    }

    #[test]
    fn parse_run_variants() {
        let args = parse("run web").unwrap();
        assert_eq!(args.positionals, vec!["web".to_string()]);
        assert_eq!(args.value("--name"), None);
        assert_eq!(args.value("--branch"), None);

        let args = parse("run web --name api").unwrap();
        assert_eq!(args.positionals, vec!["web".to_string()]);
        assert_eq!(args.value("--name"), Some("api"));

        let args = parse("run web --branch feat/x").unwrap();
        assert_eq!(args.value("--branch"), Some("feat/x"));

        let args = parse("run --name api web").unwrap();
        assert_eq!(args.positionals, vec!["web".to_string()]);
        assert_eq!(args.value("--name"), Some("api"));

        assert!(!parse("run web").unwrap().flag("--place"));
        assert!(parse("run --place web").unwrap().flag("--place"));

        assert_eq!(parse("run"), Err("usage: run <sandbox> [--name n] [--branch b] [--base ref] [--place]".into()));
        assert_eq!(parse("run web --name"), Err("`--name` needs a value".into()));
        assert_eq!(parse("run web --branch"), Err("`--branch` needs a value".into()));
        assert_eq!(parse("run web --bogus"), Err("unknown flag `--bogus`".into()));
        assert_eq!(parse("run a b"), Err("unexpected argument `b`".into()));
    }

    #[test]
    fn parse_run_repeated_flag_last_wins() {
        let args = parse("run web --name a --name b").unwrap();
        assert_eq!(args.value("--name"), Some("b"));
    }

    #[test]
    fn parse_exec_requires_command() {
        let args = parse("exec box ls -la").unwrap();
        assert_eq!(args.positionals, vec!["box".to_string()]);
        assert_eq!(args.trailing, vec!["ls".to_string(), "-la".to_string()]);

        assert_eq!(parse("exec box"), Err("usage: exec <instance> <cmd…>".into()));
        assert_eq!(parse("exec"), Err("usage: exec <instance> <cmd…>".into()));
    }

    #[test]
    fn parse_exec_trailing_keeps_flaglike_tokens() {
        let args = parse("exec box git log --oneline").unwrap();
        assert_eq!(
            args.trailing,
            vec!["git".to_string(), "log".to_string(), "--oneline".to_string()]
        );
    }

    #[test]
    fn parse_code_and_rm() {
        assert_eq!(parse("code box").unwrap().positionals, vec!["box".to_string()]);
        assert_eq!(parse("rm box").unwrap().positionals, vec!["box".to_string()]);
        assert_eq!(
            parse("code"),
            Err("usage: code <instance> [--goto path[:line[:col]]] [--allow-credential-leak]".into())
        );
        assert!(!parse("code box").unwrap().flag("--allow-credential-leak"));
        assert!(parse("code box --allow-credential-leak").unwrap().flag("--allow-credential-leak"));
        assert!(parse("code --allow-credential-leak box").unwrap().flag("--allow-credential-leak"));
        assert_eq!(parse("code a b"), Err("unexpected argument `b`".into()));
        assert_eq!(parse("rm"), Err("usage: rm [--force] <instance>".into()));
        assert!(!parse("rm box").unwrap().flag("--force"));
        assert!(parse("rm --force box").unwrap().flag("--force"));
        assert!(parse("rm box --force").unwrap().flag("--force"));
    }

    #[test]
    fn parse_rename() {
        let args = parse("rename old new").unwrap();
        assert_eq!(args.positionals, vec!["old".to_string(), "new".to_string()]);
        assert_eq!(parse("rename"), Err("usage: rename <instance> <new-name>".into()));
        assert_eq!(parse("rename old"), Err("usage: rename <instance> <new-name>".into()));
        assert_eq!(parse("rename old new extra"), Err("unexpected argument `extra`".into()));
    }

    #[test]
    fn parse_device_rename_keeps_a_multi_word_name() {
        let args = parse("device-rename D-1 my --old phone").unwrap();
        assert_eq!(args.positionals, vec!["D-1".to_string()]);
        assert_eq!(args.trailing, toks("my --old phone"));
        assert_eq!(parse("device-rename D-1"), Err("usage: device-rename <device> <name…>".into()));
    }

    fn toks(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn parse_profile() {
        let args = parse("profile web work").unwrap();
        assert_eq!(args.positionals, vec!["web".to_string(), "work".to_string()]);
        assert_eq!(parse("profile web"), Err("usage: profile <instance> <profile>".into()));
        assert_eq!(parse("profile web work x"), Err("unexpected argument `x`".into()));
    }

    #[test]
    fn parse_stop() {
        assert_eq!(parse("stop box").unwrap().positionals, vec!["box".to_string()]);
        assert_eq!(parse("stop"), Err("usage: stop <instance>".into()));
        assert!(parse("stop a b").is_err());
    }

    #[test]
    fn parse_start() {
        assert_eq!(parse("start box").unwrap().positionals, vec!["box".to_string()]);
        assert_eq!(parse("start"), Err("usage: start <instance>".into()));
        assert!(parse("start a b").is_err());
    }

    #[test]
    fn parse_rebuild_and_recreate_alias() {
        let args = parse("rebuild box").unwrap();
        assert_eq!(args.positionals, vec!["box".to_string()]);
        assert!(!args.flag("--force"));

        let args = parse("recreate box").unwrap();
        assert_eq!(args.positionals, vec!["box".to_string()]);

        assert!(parse("rebuild --force box").unwrap().flag("--force"));
        assert!(parse("rebuild box --force").unwrap().flag("--force"));

        assert_eq!(parse("rebuild"), Err("usage: rebuild [--force] <instance>".into()));
        assert_eq!(parse("rebuild --force"), Err("usage: rebuild [--force] <instance>".into()));
        assert_eq!(parse("rebuild --bogus box"), Err("unknown flag `--bogus`".into()));
        assert!(parse("rebuild a b").is_err());
        assert!(parse("recreate").is_err());
    }

    #[test]
    fn parse_empty_tokens_wants_usage() {
        let spec = find("rm").unwrap();
        assert_eq!(parse_args(spec, &[]), Err("usage: rm [--force] <instance>".into()));
    }

    #[test]
    fn specs_cover_all_commands_in_display_order() {
        let names: Vec<&str> = SPECS.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            ["run", "exec", "code", "rm", "rename", "profile", "stop", "start", "rebuild", "port", "access", "pair", "device-rename"]
        );
    }
}
