//! Codex's config dir for an instance on the host, `on-host/<id>/codex`, and
//! the login in it (docs/architecture/credentials/host.md, *Codex*). What
//! runs in the instance writes there, so the `auth.json` in it is ours only
//! while all it holds are phantoms: a login made inside is never replaced
//! nor deleted. Nothing here goes through a link put in the place of the dir
//! or of the file, to write, read or delete; that is an error instead.

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::credentials::host_logins::{CODEX_AUTH, CodexPhantoms, codex_phantoms};
use crate::nofollow;

pub(super) const DIR: &str = "codex";

const LOCK: &str = "codex.lock";

const MAX_AUTH: u64 = 1 << 20;

pub(super) struct CodexHome {
    own: PathBuf,
}

#[derive(Debug, PartialEq)]
pub(super) enum Holds {
    Nothing,
    Ours(CodexPhantoms),
    Theirs,
}

impl CodexHome {
    pub(super) fn of(data: &Path, instance_id: &str) -> CodexHome {
        CodexHome { own: super::os_sandbox::own_dir(data, instance_id) }
    }

    fn auth() -> String {
        format!("{DIR}/{CODEX_AUTH}")
    }

    pub(super) fn auth_path(&self) -> PathBuf {
        self.own.join(DIR).join(CODEX_AUTH)
    }

    pub(super) fn holds(&self) -> Result<Holds> {
        let bytes = match nofollow::read(&self.own, &CodexHome::auth(), MAX_AUTH) {
            Ok((bytes, _)) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Holds::Nothing),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", self.auth_path().display())),
        };
        Ok(std::str::from_utf8(&bytes).ok().and_then(codex_phantoms).map_or(Holds::Theirs, Holds::Ours))
    }

    pub(super) fn log_in(&self, auth: &str) -> Result<PathBuf> {
        let dir = self.own.join(DIR);
        make_private(&self.own, true)?;
        make_private(&dir, false)?;
        let _alone = self.lock()?;
        let wanted = codex_phantoms(auth).context("the login made for Codex isn't one of phantoms")?;
        match self.holds()? {
            Holds::Theirs => bail!("{} holds a login made there", self.auth_path().display()),
            Holds::Ours(held) if held == wanted => {}
            Holds::Ours(_) | Holds::Nothing => {
                let written = nofollow::place(&self.own, &CodexHome::auth(), auth.as_bytes(), 0o600);
                written.with_context(|| format!("cannot write {}", self.auth_path().display()))?;
            }
        }
        let own = self.own.canonicalize().with_context(|| format!("cannot resolve {}", self.own.display()))?;
        Ok(own.join(DIR))
    }

    pub(super) fn log_out(&self) -> Result<()> {
        if !matches!(self.holds()?, Holds::Ours(_)) {
            return Ok(());
        }
        let _alone = self.lock()?;
        if matches!(self.holds()?, Holds::Ours(_)) {
            let removed = nofollow::remove_file(&self.own, &CodexHome::auth());
            removed.with_context(|| format!("cannot remove {}", self.auth_path().display()))?;
        }
        Ok(())
    }

    fn lock(&self) -> Result<std::fs::File> {
        crate::serve::locked_file::lock_at(&self.own.join(LOCK))
    }
}

fn make_private(dir: &Path, with_parents: bool) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(builder.recursive(with_parents), 0o700);
    match builder.create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e).with_context(|| format!("cannot create {}", dir.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;
    use crate::credentials::jwt;

    pub(in super::super) fn auth(marker: &str, account: &str, exp: u64) -> String {
        let jwt = |of: &str| jwt::tests::token(serde_json::json!({ "exp": exp }), &format!("dsbx_chatgpt_{marker}{of}"));
        let tokens = serde_json::json!({
            "id_token": jwt("id"),
            "access_token": jwt("access"),
            "refresh_token": format!("dsbx_chatgpt_{marker}refresh"),
            "account_id": account,
        });
        serde_json::json!({ "auth_mode": "chatgpt", "OPENAI_API_KEY": null, "tokens": tokens }).to_string()
    }

    const THEIRS: &str = "{\"OPENAI_API_KEY\":\"sk-proj-REAL\"}";

    struct Rig {
        root: PathBuf,
        home: CodexHome,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let root = std::env::temp_dir().join(format!("dsv-codex-home-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("outside")).unwrap();
            let root = root.canonicalize().unwrap();
            Rig { home: CodexHome::of(&root.join("data"), "web"), root }
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.home.auth_path()).unwrap()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_login_is_written_once_kept_when_refreshed_and_replaced_when_it_changed() {
        let rig = Rig::new("write");
        assert_eq!(rig.home.holds().unwrap(), Holds::Nothing);
        rig.home.log_out().unwrap();
        assert!(!rig.root.join("data").exists(), "nothing made for an instance with no login");

        let dir = rig.home.log_in(&auth("a", "acct-1", 5)).unwrap();
        assert_eq!(dir, rig.root.join("data/on-host/web/codex"));
        assert_eq!(rig.text(), auth("a", "acct-1", 5));
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&rig.home.auth_path())), (0o700, 0o600));

        rig.home.log_in(&auth("a", "acct-1", 9)).unwrap();
        assert_eq!(rig.text(), auth("a", "acct-1", 5), "the one there still works");
        std::fs::write(rig.home.auth_path(), auth("a", "acct-1", 7)).unwrap();
        rig.home.log_in(&auth("a", "acct-1", 9)).unwrap();
        assert_eq!(rig.text(), auth("a", "acct-1", 7), "Codex refreshed it");
        for changed in [auth("b", "acct-1", 9), auth("b", "acct-2", 9)] {
            rig.home.log_in(&changed).unwrap();
            assert_eq!(rig.text(), changed);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file left");

        rig.home.log_out().unwrap();
        assert!(!rig.home.auth_path().exists() && dir.is_dir());
    }

    #[test]
    fn a_login_made_inside_is_neither_replaced_nor_deleted() {
        let rig = Rig::new("theirs");
        rig.home.log_in(&auth("a", "acct-1", 5)).unwrap();
        for theirs in [THEIRS, "", "{"] {
            std::fs::write(rig.home.auth_path(), theirs).unwrap();
            assert_eq!(rig.home.holds().unwrap(), Holds::Theirs);
            assert!(rig.home.log_in(&auth("a", "acct-1", 5)).is_err());
            rig.home.log_out().unwrap();
            assert_eq!(rig.text(), theirs);
        }
    }

    #[test]
    fn a_link_in_the_place_of_the_file_is_not_followed() {
        let rig = Rig::new("file-link");
        let dir = rig.home.log_in(&auth("a", "acct-1", 5)).unwrap();
        for (name, text) in [("ours", auth("a", "acct-1", 5)), ("theirs", THEIRS.to_string())] {
            let target = rig.root.join("outside").join(name);
            std::fs::write(&target, &text).unwrap();
            std::fs::remove_file(rig.home.auth_path()).unwrap();
            symlink(&target, dir.join(CODEX_AUTH)).unwrap();
            assert!(rig.home.holds().is_err() && rig.home.log_in(&auth("b", "acct-1", 5)).is_err() && rig.home.log_out().is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
        }
        std::fs::remove_file(rig.home.auth_path()).unwrap();
        symlink(rig.root.join("outside/new"), dir.join(CODEX_AUTH)).unwrap();
        assert!(rig.home.log_in(&auth("b", "acct-1", 5)).is_err());
        assert!(!rig.root.join("outside/new").exists());
    }

    #[test]
    fn a_link_in_the_place_of_the_dir_is_not_followed() {
        let rig = Rig::new("dir-link");
        let dir = rig.home.log_in(&auth("a", "acct-1", 5)).unwrap();
        let outside = rig.root.join("outside");
        std::fs::remove_dir_all(&dir).unwrap();
        symlink(&outside, &dir).unwrap();
        assert!(rig.home.log_in(&auth("b", "acct-1", 5)).is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::write(outside.join(CODEX_AUTH), auth("a", "acct-1", 5)).unwrap();
        assert!(rig.home.holds().is_err() && rig.home.log_in(&auth("b", "acct-1", 5)).is_err() && rig.home.log_out().is_err());
        assert_eq!(std::fs::read_to_string(outside.join(CODEX_AUTH)).unwrap(), auth("a", "acct-1", 5));
    }
}
