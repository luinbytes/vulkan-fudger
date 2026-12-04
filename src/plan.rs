//! Per-database summaries (cached), tier computation and tier escalation.

use crate::foz::{self, Key, TAG_APPINFO, TAG_COUNT, TAG_LINK, is_pipeline};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// What planning needs from one database.
#[derive(Default, Debug, PartialEq)]
pub struct Summary {
    pub counts: [u64; TAG_COUNT],
    pub apps: Vec<u64>,
    /// Sorted, deduplicated.
    pub pipelines: Vec<Key>,
    /// (pipeline, application) sorted, deduplicated.
    pub links: Vec<(Key, u64)>,
}

pub fn summarize(path: &Path) -> io::Result<Summary> {
    let mut s = Summary::default();
    foz::scan_file(path, |t| t == TAG_LINK, |tag, hash, payload| {
        s.counts[tag as usize] += 1;
        if tag == TAG_APPINFO {
            s.apps.push(hash);
        } else if is_pipeline(tag) {
            s.pipelines.push((tag, hash));
        } else if let (TAG_LINK, Some(p)) = (tag, payload) {
            // Links to non-pipeline objects (modules, layouts) are irrelevant here.
            match foz::parse_link(p) {
                Some((app, t, h)) if is_pipeline(t) => s.links.push(((t, h), app)),
                Some(_) => {}
                None => return Err(io::Error::new(io::ErrorKind::InvalidData, "unparseable blob link")),
            }
        }
        Ok(())
    })?;
    s.apps.sort_unstable();
    s.apps.dedup();
    s.pipelines.sort_unstable();
    s.pipelines.dedup();
    s.links.sort_unstable();
    s.links.dedup();
    Ok(s)
}

const SUMMARY_MAGIC: &[u8; 8] = b"VFSUM01\n";

/// Identity of a database file for cache validation: (size, mtime ns).
fn file_id(path: &Path) -> io::Result<(u64, i64)> {
    let m = std::fs::metadata(path)?;
    Ok((m.len(), m.mtime() * 1_000_000_000 + m.mtime_nsec()))
}

pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// Summary of `path`, served from `cache_dir` when the file's path, size and mtime match.
pub fn cached_summary(path: &Path, cache_dir: &Path) -> io::Result<Summary> {
    let path = std::fs::canonicalize(path)?;
    let pbytes = path.as_os_str().as_encoded_bytes();
    let cache = cache_dir.join(format!("db-{:016x}.bin", fnv(pbytes)));
    let id = file_id(&path)?;
    let mut header = SUMMARY_MAGIC.to_vec();
    header.extend(id.0.to_le_bytes());
    header.extend(id.1.to_le_bytes());
    header.extend((pbytes.len() as u64).to_le_bytes());
    header.extend(pbytes);
    if let Ok(data) = std::fs::read(&cache)
        && data.starts_with(&header)
        && let Some(s) = decode_summary(&data[header.len()..])
    {
        return Ok(s);
    }
    let s = summarize(&path)?;
    // Only cache if the file did not change while we read it.
    if file_id(&path)? == id {
        std::fs::create_dir_all(cache_dir)?;
        crate::write_atomic(&cache, |w| {
            let mut w = io::BufWriter::with_capacity(1 << 20, w);
            w.write_all(&header)?;
            w.write_all(&encode_summary(&s))?;
            w.flush()
        })?;
    }
    Ok(s)
}

fn encode_summary(s: &Summary) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.links.len() * 17 + s.pipelines.len() * 9 + 256);
    let u = |v: &mut Vec<u8>, x: u64| v.extend(x.to_le_bytes());
    s.counts.iter().for_each(|&c| u(&mut v, c));
    u(&mut v, s.apps.len() as u64);
    s.apps.iter().for_each(|&a| u(&mut v, a));
    u(&mut v, s.pipelines.len() as u64);
    for &(t, h) in &s.pipelines {
        v.push(t);
        u(&mut v, h);
    }
    u(&mut v, s.links.len() as u64);
    for &((t, h), a) in &s.links {
        v.push(t);
        u(&mut v, h);
        u(&mut v, a);
    }
    v
}

fn decode_summary(mut d: &[u8]) -> Option<Summary> {
    fn u(d: &mut &[u8]) -> Option<u64> {
        let (x, rest) = d.split_first_chunk::<8>()?;
        *d = rest;
        Some(u64::from_le_bytes(*x))
    }
    fn b(d: &mut &[u8]) -> Option<u8> {
        let (x, rest) = d.split_first()?;
        *d = rest;
        Some(*x)
    }
    let mut s = Summary::default();
    for c in &mut s.counts {
        *c = u(&mut d)?;
    }
    let n = u(&mut d)? as usize;
    s.apps = (0..n).map(|_| u(&mut d)).collect::<Option<_>>()?;
    let n = u(&mut d)? as usize;
    s.pipelines = (0..n).map(|_| Some((b(&mut d)?, u(&mut d)?))).collect::<Option<_>>()?;
    let n = u(&mut d)? as usize;
    s.links = (0..n).map(|_| Some(((b(&mut d)?, u(&mut d)?), u(&mut d)?))).collect::<Option<_>>()?;
    d.is_empty().then_some(s)
}

#[derive(Debug, Default)]
pub struct Tiers {
    /// Personal: pipelines of the implicit-whitelist (local capture) databases.
    pub t0: Vec<Key>,
    /// Popular: linked to >= 2 applications (and to one of mine, when mine is known).
    pub t1: Vec<Key>,
    /// Bucket: linked to one of my applications.
    pub t2: Vec<Key>,
    /// Popular before the bucket filter (for stats).
    pub popular_any: usize,
    /// Distinct pipelines in the replayed (non-local) databases.
    pub total: usize,
    pub mine: Vec<u64>,
    pub has_links: bool,
    /// Existing pipelines linked to each application.
    pub buckets: Vec<(u64, usize)>,
}

impl Tiers {
    /// Tiers 0..=k, the content of a tier-k whitelist.
    pub fn upto(&self, k: u8) -> impl Iterator<Item = Key> + '_ {
        let t2: &[Key] = if k >= 2 { &self.t2 } else { &[] };
        self.t0.iter().chain(&self.t1).chain(t2).copied()
    }
}

/// `locals` are the implicit-whitelist databases (personal pipelines and my applications);
/// T1/T2 are drawn from the pipelines and links of `dbs`, the databases Fossilize replays.
pub fn compute_tiers(locals: &[&Summary], dbs: &[&Summary]) -> Tiers {
    let mut t = Tiers::default();
    let t0: HashSet<Key> = locals.iter().flat_map(|s| s.pipelines.iter().copied()).collect();
    t.t0 = t0.iter().copied().collect();
    t.t0.sort_unstable();
    t.mine = locals.iter().flat_map(|s| s.apps.iter().copied()).collect();
    t.mine.sort_unstable();
    t.mine.dedup();

    let mut exist: Vec<Key> = dbs.iter().flat_map(|s| s.pipelines.iter().copied()).collect();
    exist.sort_unstable();
    exist.dedup();
    t.total = exist.len();

    let mut links: Vec<(Key, u64)> = dbs.iter().flat_map(|s| s.links.iter().copied()).collect();
    links.sort_unstable();
    links.dedup();
    t.has_links = !links.is_empty();

    let mut buckets: HashMap<u64, usize> = HashMap::new();
    for group in links.chunk_by(|a, b| a.0 == b.0) {
        let key = group[0].0;
        if exist.binary_search(&key).is_err() {
            continue;
        }
        for &(_, app) in group {
            *buckets.entry(app).or_default() += 1;
        }
        let popular = group.len() >= 2;
        let mine = group.iter().any(|(_, a)| t.mine.binary_search(a).is_ok());
        t.popular_any += popular as usize;
        if t0.contains(&key) {
            continue;
        }
        if popular && (t.mine.is_empty() || mine) {
            t.t1.push(key);
        } else if mine {
            t.t2.push(key);
        }
    }
    t.buckets = buckets.into_iter().collect();
    t.buckets.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    t
}

/// Pipelines recorded as replayed in Fossilize's replayer cache for one driver UUID:
/// `<base>.<uuid>.foz` plus the per-process `<base>.<uuid>.<n>.foz` siblings.
pub fn replayed(base: &str, uuid: &str) -> io::Result<HashSet<Key>> {
    let mut done = HashSet::new();
    let names = std::iter::once(format!("{base}.{uuid}.foz")).chain((1..256).map(|n| format!("{base}.{uuid}.{n}.foz")));
    for name in names {
        match foz::scan_file(Path::new(&name), |_| false, |t, h, _| {
            if is_pipeline(t) {
                done.insert((t, h));
            }
            Ok(())
        }) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => r?,
        }
    }
    Ok(done)
}

/// Escalation state for one replayer cache: the tier last issued, how much work in tiers
/// <= that tier was pending when it was issued, and how many invocations in a row it made
/// no progress.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Issued {
    pub tier: u8,
    pub pending: u64,
    pub strikes: u8,
}

/// Consecutive no-progress invocations before escalating. Steam often kills a replay as
/// soon as a game starts, so a single run without progress proves nothing.
const STRIKES: u8 = 3;

/// Picks the tier to issue (1, 2, or 3 = no whitelist). Never drops below the last issued
/// tier. Escalates when at most 1% of the issued tier is left (pipelines that fail or are
/// skipped are never recorded as replayed, so a finished tier keeps a few leftovers), or
/// after `STRIKES` invocations without progress, so nothing can pin us below `max`.
pub fn choose_tier(p1: u64, p2: u64, prev: Option<Issued>, max: u8) -> Issued {
    let upto = |k: u8| if k <= 1 { p1 } else { p1 + p2 };
    let lowest = if p1 > 0 { 1 } else if p2 > 0 { 2 } else { 3 };
    let (tier, strikes) = match prev {
        Some(s) if s.tier >= lowest => {
            let left = upto(s.tier);
            if s.tier >= 3 || (left < s.pending && left * 100 > s.pending) {
                (s.tier, 0)
            } else if left * 100 <= s.pending || s.strikes + 1 >= STRIKES {
                (s.tier + 1, 0)
            } else {
                (s.tier, s.strikes + 1)
            }
        }
        _ => (lowest, 0),
    };
    let tier = tier.min(max);
    Issued { tier, pending: upto(tier), strikes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foz::tests::{entry, link_json};

    fn summary(apps: &[u64], pipelines: &[Key], links: &[(Key, u64)]) -> Summary {
        let mut s = Summary { apps: apps.to_vec(), pipelines: pipelines.to_vec(), links: links.to_vec(), ..Default::default() };
        s.pipelines.sort_unstable();
        s.links.sort_unstable();
        s
    }

    #[test]
    fn tiers() {
        let (me, a, b) = (100, 200, 300);
        let local = summary(&[me], &[(6, 1)], &[]);
        let crowd = summary(
            &[me, a, b],
            &[(6, 1), (6, 2), (7, 3), (6, 4), (9, 5), (6, 6)],
            &[
                ((6, 1), me), ((6, 1), a), // personal: T0 only
                ((6, 2), me), ((6, 2), a), // popular and mine: T1
                ((7, 3), a), ((7, 3), b),  // popular, not mine: none
                ((6, 4), me),              // mine only: T2
                ((9, 5), me), ((9, 5), b), // popular raytracing, mine: T1
                ((6, 99), me), ((6, 99), a), // not in any DB: ignored
            ],
        );
        let t = compute_tiers(&[&local], &[&crowd]);
        assert_eq!(t.t0, vec![(6, 1)]);
        assert_eq!(t.t1, vec![(6, 2), (9, 5)]);
        assert_eq!(t.t2, vec![(6, 4)]);
        assert_eq!((t.popular_any, t.total, t.has_links), (4, 6, true));
        assert_eq!(t.upto(1).count(), 3);
        assert_eq!(t.upto(2).count(), 4);
        assert_eq!(t.buckets[0], (me, 4));

        // Without a local capture: popular from every bucket, no bucket tier.
        let t = compute_tiers(&[], &[&crowd]);
        assert_eq!(t.t1, vec![(6, 1), (6, 2), (7, 3), (9, 5)]);
        assert!(t.t2.is_empty());
    }

    #[test]
    fn escalation() {
        let i = |tier, pending, strikes| Some(Issued { tier, pending, strikes });
        // Fresh: lowest tier with work.
        assert_eq!(choose_tier(10, 5, None, 3), Issued { tier: 1, pending: 10, strikes: 0 });
        assert_eq!(choose_tier(0, 5, None, 3).tier, 2);
        assert_eq!(choose_tier(0, 0, None, 3).tier, 3);
        // Progress on the issued tier: stay.
        assert_eq!(choose_tier(4, 5, i(1, 10, 2), 3), Issued { tier: 1, pending: 4, strikes: 0 });
        // No progress (interrupted run, or pipelines that never get recorded): strike, then escalate.
        assert_eq!(choose_tier(4, 5, i(1, 4, 0), 3), Issued { tier: 1, pending: 4, strikes: 1 });
        assert_eq!(choose_tier(4, 5, i(1, 4, 1), 3).strikes, 2);
        assert_eq!(choose_tier(4, 5, i(1, 4, 2), 3), Issued { tier: 2, pending: 9, strikes: 0 });
        assert_eq!(choose_tier(4, 5, i(2, 9, 2), 3).tier, 3);
        // Essentially finished (<= 1% left, e.g. skipped pipelines): escalate at once.
        assert_eq!(choose_tier(20, 5, i(1, 6884, 0), 3).tier, 2);
        assert_eq!(choose_tier(69, 5, i(1, 6884, 0), 3).tier, 1);
        // Never drop below an escalated tier while a lower tier is stuck.
        assert_eq!(choose_tier(4, 1, i(2, 9, 0), 3).tier, 2);
        // Lower tiers finished: move up even without state.
        assert_eq!(choose_tier(0, 5, i(1, 10, 0), 3).tier, 2);
        // Passthrough is sticky.
        assert_eq!(choose_tier(3, 0, i(3, 3, 0), 3).tier, 3);
        // Capped: everything done still issues the tier-2 whitelist.
        assert_eq!(choose_tier(0, 0, i(2, 9, 0), 2).tier, 2);
        assert_eq!(choose_tier(0, 0, None, 2).tier, 2);
    }

    #[test]
    fn summary_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("vf-test-sum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = foz::empty_archive();
        entry(&mut db, 0, 0xaa, b"{}", false);
        entry(&mut db, 6, 2, b"{}", true);
        entry(&mut db, 6, 1, b"{}", false);
        entry(&mut db, TAG_LINK, 9, &link_json(0xaa, 6, 1), true);
        entry(&mut db, TAG_LINK, 10, &link_json(0xaa, 4, 77), false);
        let path = dir.join("db.foz");
        std::fs::write(&path, &db).unwrap();
        let cache = dir.join("cache");
        let s = cached_summary(&path, &cache).unwrap();
        assert_eq!(s.pipelines, vec![(6, 1), (6, 2)]);
        assert_eq!(s.links, vec![((6, 1), 0xaa)]);
        assert_eq!(s.counts[TAG_LINK as usize], 2);
        assert_eq!(cached_summary(&path, &cache).unwrap(), s);
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        // Corrupted cache is ignored and rebuilt.
        let c = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
        std::fs::write(&c, b"VFSUM01\ngarbage").unwrap();
        assert_eq!(cached_summary(&path, &cache).unwrap(), s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replayed_reads_base_and_siblings() {
        let dir = std::env::temp_dir().join(format!("vf-test-rc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("replay_cache").to_str().unwrap().to_string();
        foz::write_whitelist(Path::new(&format!("{base}.cafe.foz")), [(6, 1)]).unwrap();
        foz::write_whitelist(Path::new(&format!("{base}.cafe.3.foz")), [(7, 2), (4, 5)]).unwrap();
        foz::write_whitelist(Path::new(&format!("{base}.beef.foz")), [(6, 9)]).unwrap();
        let done = replayed(&base, "cafe").unwrap();
        assert_eq!(done, HashSet::from([(6, 1), (7, 2)]));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
