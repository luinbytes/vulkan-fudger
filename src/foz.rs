//! Reader and whitelist writer for Fossilize's StreamArchive (.foz) container.

use std::fs::File;
use std::collections::HashSet;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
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

/// Largest stored or decoded payload we read. A real application link is about 90 bytes;
/// anything bigger is skipped without being read or allocated.
pub const MAX_PAYLOAD: u32 = 4096;

/// Walks every entry of an archive. `want(tag)` selects entries whose decoded payload is
/// passed to `visit`; all other payloads are skipped without reading. A wanted payload is
/// `None` when it is empty, oversized, fails its CRC or size checks, or repeats an earlier
/// entry name (Fossilize keeps the first). A truncated final entry (archive still being
/// appended) ends the walk silently, like Fossilize does.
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
    let mut stored = [0u8; MAX_PAYLOAD as usize];
    let mut seen = HashSet::new();
    while offset + HEADER_LEN as u64 <= len {
        r.read_exact(&mut head)?;
        offset += HEADER_LEN as u64;
        let word = |i: usize| u32::from_le_bytes(head[NAME_LEN + 4 * i..NAME_LEN + 4 * i + 4].try_into().unwrap());
        let (size, format, crc, raw_size) = (word(0), word(1), word(2), word(3));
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
        if !want(tag) || !seen.insert((tag, hash)) || size == 0 || size > MAX_PAYLOAD || raw_size > MAX_PAYLOAD {
            r.seek_relative(size as i64)?;
            visit(tag, hash, None)?;
            continue;
        }
        let stored = &mut stored[..size as usize];
        r.read_exact(stored)?;
        let decoded = match format {
            _ if crc != 0 && crc32(stored) != crc => None,
            FORMAT_NONE if raw_size == size => Some(stored.to_vec()),
            FORMAT_DEFLATE => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(stored, raw_size as usize)
                .ok()
                .filter(|out| out.len() == raw_size as usize),
            _ => None,
        };
        visit(tag, hash, decoded.as_deref())?;
    }
    Ok(())
}

/// CRC-32 (IEEE), as Fossilize stores it for each payload.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    !data.iter().fold(!0u32, |c, &b| TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8))
}

pub fn scan_file(
    path: &Path,
    want: impl Fn(u8) -> bool,
    visit: impl FnMut(u8, u64, Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    scan(File::open(path)?, want, visit)
}

/// Extracts (application, tag, hash) from an application blob link payload as Fossilize
/// writes it: `{"version":6,"link":{"application":"<hex>","tag":N,"hash":"<hex>"}}`, keys in
/// any order, whitespace allowed. Unknown, repeated or missing keys, escapes and trailing
/// bytes are rejected.
pub fn parse_link(json: &[u8]) -> Option<(u64, u8, u64)> {
    let mut p = Json(json);
    let (mut version, mut link) = (false, None);
    p.object(|p, key| match key {
        b"version" if !version => {
            version = true;
            p.number().map(drop)
        }
        b"link" if link.is_none() => {
            let (mut app, mut tag, mut hash) = (None, None, None);
            p.object(|p, key| {
                match key {
                    b"application" if app.is_none() => app = Some(p.hex()?),
                    b"tag" if tag.is_none() => tag = Some(u8::try_from(p.number()?).ok()?),
                    b"hash" if hash.is_none() => hash = Some(p.hex()?),
                    _ => return None,
                }
                Some(())
            })?;
            link = Some((app?, tag?, hash?));
            Some(())
        }
        _ => None,
    })?;
    p.ws();
    p.0.is_empty().then_some(link)?
}

/// Cursor over the small JSON subset `parse_link` accepts.
struct Json<'a>(&'a [u8]);

impl<'a> Json<'a> {
    fn ws(&mut self) {
        while let [b' ' | b'\t' | b'\n' | b'\r', rest @ ..] = self.0 {
            self.0 = rest;
        }
    }

    fn eat(&mut self, c: u8) -> Option<()> {
        self.ws();
        let (&first, rest) = self.0.split_first()?;
        (first == c).then(|| self.0 = rest)
    }

    /// A string without escapes.
    fn string(&mut self) -> Option<&'a [u8]> {
        self.eat(b'"')?;
        let end = self.0.iter().position(|&c| c == b'"' || c == b'\\')?;
        let s = &self.0[..end];
        (self.0[end] == b'"').then(|| self.0 = &self.0[end + 1..])?;
        Some(s)
    }

    fn number(&mut self) -> Option<u64> {
        self.ws();
        let n = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
        let v = std::str::from_utf8(&self.0[..n]).ok()?.parse().ok()?;
        self.0 = &self.0[n..];
        Some(v)
    }

    fn hex(&mut self) -> Option<u64> {
        let s = self.string()?;
        (!s.is_empty() && s.len() <= 16 && s.iter().all(u8::is_ascii_hexdigit)).then_some(())?;
        u64::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok()
    }

    /// `{ "key": value, ... }`, each value consumed by `field`.
    fn object(&mut self, mut field: impl FnMut(&mut Self, &'a [u8]) -> Option<()>) -> Option<()> {
        self.eat(b'{')?;
        if self.eat(b'}').is_some() {
            return Some(());
        }
        loop {
            let key = self.string()?;
            self.eat(b':')?;
            field(self, key)?;
            if self.eat(b'}').is_some() {
                return Some(());
            }
            self.eat(b',')?;
        }
    }
}

/// An archive of zero-size entries, the format Fossilize uses for whitelists and replayer caches.
pub fn whitelist_bytes(keys: impl IntoIterator<Item = Key>) -> Vec<u8> {
    let mut v = empty_archive();
    for (tag, hash) in keys {
        v.extend(format!("{tag:024x}{hash:016x}").bytes());
        for w in [0u32, FORMAT_NONE, 0, 0] {
            v.extend(w.to_le_bytes());
        }
    }
    v
}

/// Writes `whitelist_bytes(keys)` to `path` atomically.
pub fn write_whitelist(path: &Path, keys: impl IntoIterator<Item = Key>) -> io::Result<()> {
    crate::write_atomic(path, |w| w.write_all(&whitelist_bytes(keys)))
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
        for v in [stored.len() as u32, format, crc32(&stored), payload.len() as u32] {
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
        assert_eq!(parse_link(&link_json(0xfdff79ed289fe4e7, 6, 0xabc)), Some((0xfdff79ed289fe4e7, 6, 0xabc)));
        for decoy in [
            &b"{}"[..],
            br#"{"x":{"application":"1","tag":6,"hash":"2"},"link":{"application":"1","tag":6,"hash":"2"}}"#,
            br#"{"version":"\"link\":{\"application\":\"1\",\"tag\":6,\"hash\":\"2\"}"}"#,
            br#"{"link":{"application":"\"tag\":6","tag":6,"hash":"2"}}"#,
            br#"{"link":{"application":"1","tag":6,"hash":"2","hash":"3"}}"#,
            br#"{"link":{"application":"1","tag":6}}"#,
            br#"{"link":{"application":"1","tag":6,"hash":"2"},"link":{"application":"1","tag":7,"hash":"2"}}"#,
            br#"{"link":{"application":"1","tag":256,"hash":"2"}}"#,
            br#"{"link":{"application":"+1","tag":6,"hash":"2"}}"#,
            br#"{"link":{"application":"11112222333344445","tag":6,"hash":"2"}}"#,
            br#"{"link":{"application":"1","tag":6.5,"hash":"2"}}"#,
            br#"{"link":{"application":"1","tag":6,"hash":"2"}} trailing"#,
            br#"{"link":{"application":"1","tag":6,"hash":"2"}"#,
        ] {
            assert_eq!(parse_link(decoy), None, "{}", String::from_utf8_lossy(decoy));
        }
    }

    #[test]
    fn rejects_oversized_corrupt_and_duplicate_payloads() {
        let link = |h| link_json(1, 6, h);
        let mut db = empty_archive();
        // Oversized stored payload: skipped without being read.
        entry(&mut db, TAG_LINK, 1, &vec![b' '; MAX_PAYLOAD as usize + 1], false);
        // Small stored payload that claims a huge decoded size: never inflated.
        entry(&mut db, TAG_LINK, 2, &link(2), true);
        let n = db.len() - miniz_oxide::deflate::compress_to_vec_zlib(&link(2), 6).len() - 4;
        db[n..n + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        // CRC mismatch.
        entry(&mut db, TAG_LINK, 3, &link(3), false);
        let last = db.len() - 1;
        db[last] ^= 1;
        // Declared raw size differs from the stored size of an uncompressed payload.
        entry(&mut db, TAG_LINK, 4, &link(4), false);
        let n = db.len() - link(4).len() - 4;
        db[n..n + 4].copy_from_slice(&(link(4).len() as u32 + 1).to_le_bytes());
        // Duplicate names: the first wins, even when it is unusable.
        entry(&mut db, TAG_LINK, 5, &link(5), true);
        entry(&mut db, TAG_LINK, 5, &link(55), true);
        entry(&mut db, TAG_LINK, 3, &link(33), false);
        entry(&mut db, TAG_LINK, 6, &link(6), false);
        let seen = collect(db).unwrap();
        let payloads: Vec<_> = seen.iter().map(|(_, h, p)| (*h, p.as_deref().and_then(parse_link).map(|l| l.2))).collect();
        assert_eq!(payloads, vec![(1, None), (2, None), (3, None), (4, None), (5, Some(5)), (5, None), (3, None), (6, Some(6))]);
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
