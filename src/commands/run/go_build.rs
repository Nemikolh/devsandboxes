//! Which Go a program was built with, read from the program itself with no
//! `go` installed (docs/architecture/credentials/host.md, *gh*): on macOS a
//! Go program trusts the CA file `exec` names only from [`READS_CA_FILE`]
//! on. The build info is a blob at a multiple of 16 bytes, with the version
//! spelled out in it since Go 1.18; an older one counts as unreadable.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

pub(super) const READS_CA_FILE: (u32, u32) = (1, 27);

const MAGIC: &[u8] = b"\xff Go buildinf:";
const ALIGN: usize = 16;
const FLAGS: usize = 15;
const SPELLED_OUT: u8 = 2;
const VERSION: usize = 32;
const MAX_VERSION: usize = 128;
const MAX_READ: u64 = 512 << 20;
const CHUNK: usize = 1 << 20;

pub(super) fn go_version(program: &Path) -> Option<(u32, u32)> {
    version_in(&mut std::fs::File::open(program).ok()?).ok()?
}

fn version_in(program: &mut (impl Read + Seek)) -> io::Result<Option<(u32, u32)>> {
    let mut chunk = Vec::with_capacity(CHUNK);
    let mut at = 0;
    while at < MAX_READ {
        program.seek(SeekFrom::Start(at))?;
        chunk.clear();
        program.by_ref().take(CHUNK as u64).read_to_end(&mut chunk)?;
        for (n, _) in chunk.chunks_exact(ALIGN).enumerate().filter(|(_, c)| c.starts_with(MAGIC)) {
            let mut blob = Vec::new();
            program.seek(SeekFrom::Start(at + (n * ALIGN) as u64))?;
            program.by_ref().take((VERSION + 1 + MAX_VERSION) as u64).read_to_end(&mut blob)?;
            if let Some(version) = version_of(&blob) {
                return Ok(Some(version));
            }
        }
        if chunk.len() < CHUNK {
            break;
        }
        at += CHUNK as u64;
    }
    Ok(None)
}

fn version_of(blob: &[u8]) -> Option<(u32, u32)> {
    if blob.get(FLAGS)? & SPELLED_OUT == 0 {
        return None;
    }
    let len = usize::from(*blob.get(VERSION)?);
    if len >= MAX_VERSION {
        return None;
    }
    parse(std::str::from_utf8(blob.get(VERSION + 1..VERSION + 1 + len)?).ok()?)
}

fn parse(version: &str) -> Option<(u32, u32)> {
    let numbers = version.split(' ').find_map(|word| word.strip_prefix("go"))?;
    let (major, rest) = numbers.split_once('.')?;
    let minor = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
    Some((major.parse().ok()?, minor.parse().ok()?))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn program(version: &str) -> Vec<u8> {
        let mut out = b"\xcf\xfa\xed\xfe".to_vec();
        out.resize(3 * ALIGN, 0);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&[8, SPELLED_OUT]);
        out.resize(3 * ALIGN + VERSION, 0);
        out.push(version.len() as u8);
        out.extend_from_slice(version.as_bytes());
        out.extend_from_slice(b"\x05path\t and the modules");
        out
    }

    fn read(bytes: &[u8]) -> Option<(u32, u32)> {
        version_in(&mut io::Cursor::new(bytes)).unwrap()
    }

    #[test]
    fn the_version_is_read_however_go_spells_it() {
        for (said, want) in [
            ("go1.27", (1, 27)),
            ("go1.27.3", (1, 27)),
            ("go1.27rc1", (1, 27)),
            ("go1.26.5 X:nosynchashtriemap", (1, 26)),
            ("devel go1.28-abcdef0123 Mon Jan 1", (1, 28)),
            ("go2.0", (2, 0)),
        ] {
            assert_eq!(read(&program(said)), Some(want), "{said}");
        }
        assert!((1, 26) < READS_CA_FILE && (1, 27) >= READS_CA_FILE && (2, 0) > READS_CA_FILE);
    }

    #[test]
    fn a_script_a_cut_file_and_a_build_info_from_before_go_1_18_say_nothing() {
        assert_eq!(read(b"#!/bin/sh\nexec /opt/gh \"$@\"\n"), None);
        assert_eq!(read(b""), None);
        let whole = program("go1.27.3");
        for len in 0..3 * ALIGN + VERSION + 1 + "go1.27.3".len() {
            assert_eq!(read(&whole[..len]), None, "{len}");
        }
        let mut pointers = whole.clone();
        pointers[3 * ALIGN + FLAGS] = 0;
        assert_eq!(read(&pointers), None);
        for odd in ["", "go", "go1", "gox.y", "1.27", "go1.x"] {
            assert_eq!(read(&program(odd)), None, "{odd}");
        }
    }

    #[test]
    fn it_is_found_past_the_first_chunk_across_two_and_after_a_lookalike() {
        let blob = program("go1.27.3");
        for before in [CHUNK, CHUNK - 4 * ALIGN, 2 * CHUNK + ALIGN] {
            let mut file = vec![0; before];
            file[..MAGIC.len()].copy_from_slice(MAGIC);
            file.extend_from_slice(&blob);
            assert_eq!(read(&file), Some((1, 27)), "{before}");
        }
        assert_eq!(go_version(Path::new("/nowhere/gh")), None);
    }
}
