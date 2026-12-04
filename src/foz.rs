//! Reader and whitelist writer for Fossilize's StreamArchive (.foz) container.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const TAG_APPINFO: u8 = 0;
pub const TAG_LINK: u8 = 8;
pub const TAG_COUNT: usize = 10;

const MAGIC: &[u8; 15] = b"\x81FOSSILIZEDB\0\0\0";
const VERSION: u8 = 6;
const MIN_VERSION: u8 = 5;
const NAME_LEN: usize = 40;
const HEADER_LEN: usize = NAME_LEN + 16;
const FORMAT_NONE: u32 = 1;
const FORMAT_DEFLATE: u32 = 2;

/// Pipeline identity: (resource tag, hash).
pub type Key = (u8, u64);

pub fn is_pipeline(tag: u8) -> bool {
    matches!(tag, 6 | 7 | 9)
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Walks every entry of an archive. `want(tag)` selects entries whose decoded payload is
/// passed to `visit`; all other payloads are skipped without reading. A truncated final
/// entry (archive still being appended) ends the walk silently, like Fossilize does.
pub fn scan<R: Read + Seek>(
    mut r: R,
    want: impl Fn(u8) -> bool,
    mut visit: impl FnMut(u8, u64, Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    let len = r.seek(SeekFrom::End(0))?;
    r.seek(SeekFrom::Start(0))?;
    let mut r = BufReader::with_capacity(1 << 20, r);
    if len == 0 {
        return Ok(());
    }
    let mut magic = [0u8; 16];
    r.read_exact(&mut magic).map_err(|_| bad("short magic"))?;
    if &magic[..15] != MAGIC || !(MIN_VERSION..=VERSION).contains(&magic[15]) {
        return Err(bad("not a Fossilize archive"));
    }
    let mut offset = 16u64;
    let mut head = [0u8; HEADER_LEN];
    let mut payload = Vec::new();
    while offset + HEADER_LEN as u64 <= len {
        r.read_exact(&mut head)?;
        offset += HEADER_LEN as u64;
        let word = |i: usize| u32::from_le_bytes(head[NAME_LEN + 4 * i..NAME_LEN + 4 * i + 4].try_into().unwrap());
        let (size, format, raw_size) = (word(0), word(1), word(3));
        if offset + size as u64 > len {
            break;
        }
        offset += size as u64;
        // Same field split as Fossilize: tag = chars 8..24, hash = chars 24..40.
        let hex = |s: &[u8]| std::str::from_utf8(s).ok().and_then(|s| u64::from_str_radix(s, 16).ok());
        let (Some(tag), Some(hash)) = (hex(&head[8..24]), hex(&head[24..40])) else {
            return Err(bad("corrupt entry name"));
        };
        if tag >= TAG_COUNT as u64 {
            r.seek_relative(size as i64)?;
            continue;
        }
        let tag = tag as u8;
        if !want(tag) || size == 0 {
            r.seek_relative(size as i64)?;
            visit(tag, hash, None)?;
            continue;
        }
        payload.resize(size as usize, 0);
        r.read_exact(&mut payload)?;
        match format {
            FORMAT_NONE => visit(tag, hash, Some(&payload))?,
            FORMAT_DEFLATE => {
                let out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&payload, raw_size as usize)
                    .map_err(|_| bad("bad deflate payload"))?;
                visit(tag, hash, Some(&out))?
            }
            _ => return Err(bad("unknown payload format")),
        }
    }
    Ok(())
}

pub fn scan_file(
    path: &Path,
    want: impl Fn(u8) -> bool,
    visit: impl FnMut(u8, u64, Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    scan(File::open(path)?, want, visit)
}

/// Extracts (application, tag, hash) from an application blob link payload:
/// `{"version":6,"link":{"application":"<hex>","tag":N,"hash":"<hex>"}}`.
pub fn parse_link(json: &[u8]) -> Option<(u64, u8, u64)> {
    let s = std::str::from_utf8(json).ok()?;
    let field = |key: &str| -> Option<&str> {
        let rest = &s[s.find(&format!("\"{key}\""))? + key.len() + 2..];
        let rest = rest.trim_start().strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        Some(&rest[..rest.find(['"', ',', '}'])?])
    };
    let app = u64::from_str_radix(field("application")?, 16).ok()?;
    let tag = field("tag")?.trim().parse().ok()?;
    let hash = u64::from_str_radix(field("hash")?, 16).ok()?;
    Some((app, tag, hash))
}

/// Writes an archive of zero-size entries (the format Fossilize uses for whitelists and
/// replayer caches) atomically.
pub fn write_whitelist(path: &Path, keys: impl IntoIterator<Item = Key>) -> io::Result<()> {
    crate::write_atomic(path, |w| {
        let mut w = BufWriter::with_capacity(1 << 20, w);
        w.write_all(MAGIC)?;
        w.write_all(&[VERSION])?;
        for (tag, hash) in keys {
            write!(w, "{tag:024x}{hash:016x}")?;
            for v in [0u32, FORMAT_NONE, 0, 0] {
                w.write_all(&v.to_le_bytes())?;
            }
        }
        w.flush()
    })
}

/// An archive with no entries.
pub fn empty_archive() -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.push(VERSION);
    v
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Cursor;

    pub fn entry(out: &mut Vec<u8>, tag: u8, hash: u64, payload: &[u8], deflate: bool) {
        out.extend(format!("{tag:024x}{hash:016x}").bytes());
        let stored = if deflate { miniz_oxide::deflate::compress_to_vec_zlib(payload, 6) } else { payload.to_vec() };
        let format = if deflate { FORMAT_DEFLATE } else { FORMAT_NONE };
        for v in [stored.len() as u32, format, 0, payload.len() as u32] {
            out.extend(v.to_le_bytes());
        }
        out.extend(stored);
    }

    pub fn link_json(app: u64, tag: u8, hash: u64) -> Vec<u8> {
        format!(r#"{{"version":6,"link":{{"application":"{app:x}","tag":{tag},"hash":"{hash:x}"}}}}"#).into_bytes()
    }

    fn collect(data: Vec<u8>) -> io::Result<Vec<(u8, u64, Option<Vec<u8>>)>> {
        let mut seen = Vec::new();
        scan(Cursor::new(data), |t| t == TAG_LINK, |t, h, p| {
            seen.push((t, h, p.map(|p| p.to_vec())));
            Ok(())
        })?;
        Ok(seen)
    }

    #[test]
    fn parses_plain_deflate_and_truncated_tail() {
        let mut db = empty_archive();
        entry(&mut db, 6, 0xabc, b"{\"big\":\"pipeline json\"}", false);
        entry(&mut db, TAG_LINK, 1, &link_json(0xfdff79ed289fe4e7, 6, 0xabc), true);
        entry(&mut db, 12, 7, b"future tag", false);
        let full = db.len();
        entry(&mut db, 7, 0xdef, b"cut off", false);
        db.truncate(db.len() - 3);
        let seen = collect(db.clone()).unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!((seen[0].0, seen[0].1, seen[0].2.is_none()), (6, 0xabc, true));
        assert_eq!(parse_link(seen[1].2.as_deref().unwrap()), Some((0xfdff79ed289fe4e7, 6, 0xabc)));
        // Truncated inside the header of the last entry, too.
        db.truncate(full + 10);
        assert_eq!(collect(db).unwrap().len(), 2);
    }

    #[test]
    fn rejects_bad_magic_and_accepts_empty() {
        assert!(collect(b"not a fossilize db at all".to_vec()).is_err());
        assert!(collect(Vec::new()).unwrap().is_empty());
        assert!(collect(empty_archive()).unwrap().is_empty());
    }

    #[test]
    fn link_json_variants() {
        assert_eq!(parse_link(br#"{"link": {"application": "1f", "tag": 7, "hash": "02"}, "version": 6}"#), Some((0x1f, 7, 2)));
        assert_eq!(parse_link(b"{}"), None);
    }

    #[test]
    fn whitelist_round_trip() {
        let dir = std::env::temp_dir().join(format!("vf-test-wl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wl.foz");
        let keys = vec![(6u8, 1u64), (7, u64::MAX), (9, 0x1234)];
        write_whitelist(&path, keys.clone()).unwrap();
        let mut back = Vec::new();
        scan_file(&path, |_| true, |t, h, p| {
            assert!(p.is_none());
            back.push((t, h));
            Ok(())
        })
        .unwrap();
        assert_eq!(back, keys);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
