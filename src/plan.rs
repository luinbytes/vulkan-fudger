//! Per-database summaries (cached), tier computation and tier escalation.

use crate::foz::{self, Key, TAG_APPINFO, TAG_COUNT, TAG_LINK, is_pipeline};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Instant;

/// What planning needs from one database.
#[derive(Default, Debug, PartialEq)]
pub struct Summary {
    pub counts: [u64; TAG_COUNT],
    pub apps: Vec<u64>,
    /// Sorted, deduplicated.
    pub pipelines: Vec<Key>,
    /// Offset of the entry Fossilize uses (the first) for each of `pipelines`.
    pub offsets: Vec<u64>,
    /// (pipeline, application) sorted, deduplicated.
    pub links: Vec<(Key, u64)>,
}

impl Summary {
    pub fn offset(&self, key: Key) -> Option<u64> {
        self.pipelines.binary_search(&key).ok().map(|i| self.offsets[i])
    }
}

pub fn summarize(file: &File) -> io::Result<Summary> {
    let mut s = Summary::default();
    let mut pipelines = vec![];
    foz::scan(file, |t| t == TAG_LINK, |tag, hash, offset, payload| {
        s.counts[tag as usize] += 1;
        if tag == TAG_APPINFO {
            s.apps.push(hash);
        } else if is_pipeline(tag) {
            pipelines.push(((tag, hash), offset));
        } else if let (TAG_LINK, Some(p)) = (tag, payload) {
            // Links to non-pipeline objects (modules, layouts) are irrelevant here; invalid
            // links are skipped.
            if let Some((app, t, h)) = foz::parse_link(p)
                && is_pipeline(t)
            {
                s.links.push(((t, h), app));
            }
        }
        Ok(())
    })?;
    s.apps.sort_unstable();
    s.apps.dedup();
    // Offsets grow through the file, so the first entry of each key survives the dedup.
    pipelines.sort_unstable();
    pipelines.dedup_by_key(|p| p.0);
    (s.pipelines, s.offsets) = pipelines.into_iter().unzip();
    s.links.sort_unstable();
    s.links.dedup();
    Ok(s)
}

const SUMMARY_MAGIC: &[u8; 8] = b"VFSUM03\n";
/// Far above any real summary (the 5.68 GB BeamNG archive summarises to about 65 MB).
const MAX_SUMMARY: u64 = 512 << 20;

/// Identity of a database file: (dev, inode, size, mtime ns).
type FileId = [u64; 4];

fn file_id(m: &std::fs::Metadata) -> FileId {
    [m.dev(), m.ino(), m.len(), (m.mtime() * 1_000_000_000 + m.mtime_nsec()) as u64]
}

pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// An open database with its summary.
pub struct Db {
    pub summary: Summary,
    pub file: File,
    pub id: FileId,
    /// Magic, identity and canonical path: the key of every cache derived from this file.
    header: Vec<u8>,
    canonical: Vec<u8>,
}

impl Db {
    /// Whether `path`, opened the way Fossilize opens it, is still the file that was summarised.
    pub fn is_at(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| file_id(&m) == self.id)
    }
}

/// Opens `path` and summarises it, served from `cache_dir` when the file's path, device,
/// inode, size and mtime match. Fails if the file changes while it is scanned.
pub fn open_db(path: &Path, cache_dir: &Path) -> io::Result<Db> {
    let path = std::fs::canonicalize(path)?;
    let file = File::open(&path)?;
    let pbytes = path.as_os_str().as_encoded_bytes();
    let cache = cache_dir.join(format!("db-{:016x}.bin", fnv(pbytes)));
    let id = file_id(&file.metadata()?);
    let mut header = SUMMARY_MAGIC.to_vec();
    id.iter().for_each(|x| header.extend(x.to_le_bytes()));
    header.extend((pbytes.len() as u64).to_le_bytes());
    header.extend(pbytes);
    let cached = crate::read_regular(&cache, MAX_SUMMARY)
        .ok()
        .and_then(|data| decode_summary(data.strip_prefix(header.as_slice())?));
    let summary = match cached {
        Some(s) => s,
        None => {
            let s = summarize(&file)?;
            if file_id(&file.metadata()?) != id {
                return Err(io::Error::other("database changed while it was read"));
            }
            crate::write_atomic(&cache, |w| {
                let mut w = io::BufWriter::with_capacity(1 << 20, w);
                w.write_all(&header)?;
                w.write_all(&encode_summary(&s))?;
                w.flush()
            })?;
            s
        }
    };
    Ok(Db { summary, file, id, header, canonical: pbytes.to_vec() })
}

fn encode_summary(s: &Summary) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.links.len() * 17 + s.pipelines.len() * 17 + 256);
    let u = |v: &mut Vec<u8>, x: u64| v.extend(x.to_le_bytes());
    s.counts.iter().for_each(|&c| u(&mut v, c));
    u(&mut v, s.apps.len() as u64);
    s.apps.iter().for_each(|&a| u(&mut v, a));
    u(&mut v, s.pipelines.len() as u64);
    for (&(t, h), &o) in s.pipelines.iter().zip(&s.offsets) {
        v.push(t);
        u(&mut v, h);
        u(&mut v, o);
    }
    encode_keys(&mut v, s.links.iter().map(|&(k, a)| (k, Some(a))));
    v
}

/// Count, then tag, hash and optional extra value for each key.
fn encode_keys(v: &mut Vec<u8>, keys: impl ExactSizeIterator<Item = (Key, Option<u64>)>) {
    v.extend((keys.len() as u64).to_le_bytes());
    for ((t, h), x) in keys {
        v.push(t);
        v.extend(h.to_le_bytes());
        v.extend(x.map(u64::to_le_bytes).iter().flatten());
    }
}

/// Reader over the little-endian encodings above.
struct Dec<'a>(&'a [u8]);

impl Dec<'_> {
    fn u(&mut self) -> Option<u64> {
        let (x, rest) = self.0.split_first_chunk::<8>()?;
        self.0 = rest;
        Some(u64::from_le_bytes(*x))
    }

    fn key(&mut self) -> Option<Key> {
        let (&t, rest) = self.0.split_first()?;
        self.0 = rest;
        Some((t, self.u()?))
    }

    /// Element count, checked against the bytes left before anything is allocated for it.
    fn n(&mut self, size: usize) -> Option<usize> {
        let n = usize::try_from(self.u()?).ok()?;
        (n <= self.0.len() / size).then_some(n)
    }
}

fn decode_summary(d: &[u8]) -> Option<Summary> {
    let mut d = Dec(d);
    let mut s = Summary::default();
    for c in &mut s.counts {
        *c = d.u()?;
    }
    let k = d.n(8)?;
    s.apps = (0..k).map(|_| d.u()).collect::<Option<_>>()?;
    let k = d.n(17)?;
    (s.pipelines, s.offsets) = (0..k).map(|_| Some((d.key()?, d.u()?))).collect::<Option<Vec<_>>>()?.into_iter().unzip();
    let k = d.n(17)?;
    s.links = (0..k).map(|_| Some((d.key()?, d.u()?))).collect::<Option<_>>()?;
    d.0.is_empty().then_some(s)
}

/// Parent pipelines a whitelist must also list: Fossilize only sees whitelisted pipelines,
/// so a pipeline whose base pipeline or pipeline library is not listed cannot be built.
#[derive(Debug, Default, PartialEq)]
pub struct Deps {
    /// Pipelines of the database referenced by the selection, directly or transitively, and
    /// not in it.
    pub added: Vec<Key>,
    /// Payloads that could not be read or parsed (their own parents stay unknown), plus any
    /// left when the round limit was reached.
    pub unknown: u64,
}

/// Largest pipeline payload read for its references; real ones are a few KiB.
const MAX_PIPELINE_JSON: u32 = 1 << 20;
/// Library nesting followed; DXVK and vkd3d-proton use one level.
const MAX_ROUNDS: usize = 16;
const DEPS_MAGIC: &[u8; 8] = b"VFDEP01\n";

/// `Deps` of `selected` (the content of the `slot` whitelist) in `db`, cached in `cache_dir`
/// per database path and slot. Gives up with an error at `deadline`.
pub fn dependencies(db: &Db, selected: &[Key], slot: u8, cache_dir: &Path, deadline: Instant) -> io::Result<Deps> {
    let mut key = db.header.clone();
    encode_keys(&mut key, selected.iter().map(|&k| (k, None)));
    let mut header = DEPS_MAGIC.to_vec();
    header.extend(fnv(&key).to_le_bytes());
    header.extend(&db.header);
    let cache = cache_dir.join(format!("deps-{:016x}-{slot}.bin", fnv(&db.canonical)));
    if let Ok(data) = crate::read_regular(&cache, MAX_SUMMARY)
        && let Some(rest) = data.strip_prefix(header.as_slice())
        && let Some(deps) = decode_deps(rest)
    {
        return Ok(deps);
    }
    let s = &db.summary;
    let mut deps = Deps::default();
    let mut seen: HashSet<Key> = selected.iter().copied().collect();
    let mut frontier: Vec<(u64, Key)> = selected.iter().filter_map(|&k| Some((s.offset(k)?, k))).collect();
    for _ in 0..MAX_ROUNDS {
        // In file order, so the reads run forward through the archive.
        frontier.sort_unstable();
        let mut next = vec![];
        for (i, &(offset, key)) in frontier.iter().enumerate() {
            if i % 1024 == 0 && Instant::now() > deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "pipeline dependencies took too long"));
            }
            let Some(parents) = foz::read_payload(&db.file, offset, key, MAX_PIPELINE_JSON).and_then(|j| foz::pipeline_parents(&j))
            else {
                deps.unknown += 1;
                continue;
            };
            for h in parents {
                let p = (key.0, h);
                if let Some(o) = s.offset(p)
                    && seen.insert(p)
                {
                    deps.added.push(p);
                    next.push((o, p));
                }
            }
        }
        frontier = next;
    }
    deps.unknown += frontier.len() as u64;
    deps.added.sort_unstable();
    crate::write_atomic(&cache, |w| {
        let mut v = header;
        v.extend(deps.unknown.to_le_bytes());
        encode_keys(&mut v, deps.added.iter().map(|&k| (k, None)));
        w.write_all(&v)
    })?;
    Ok(deps)
}

fn decode_deps(d: &[u8]) -> Option<Deps> {
    let mut d = Dec(d);
    let unknown = d.u()?;
    let k = d.n(9)?;
    let added = (0..k).map(|_| d.key()).collect::<Option<_>>()?;
    d.0.is_empty().then_some(Deps { added, unknown })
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
/// `<base>.<uuid>.foz` plus the per-process `<base>.<uuid>.<n>.foz` siblings, and how many
/// of them the base archive holds. Only the base archive's count is stable: Steam merges the
/// numbered shards into it, so they come and go.
pub fn replayed(base: &str, uuid: &str) -> io::Result<(HashSet<Key>, u64)> {
    let mut done = HashSet::new();
    let mut in_base = 0;
    let names = std::iter::once(format!("{base}.{uuid}.foz")).chain((1..256).map(|n| format!("{base}.{uuid}.{n}.foz")));
    for (i, name) in names.enumerate() {
        if i == 1 {
            in_base = done.len() as u64;
        }
        match foz::scan_file(Path::new(&name), |_| false, |t, h, _, _| {
            if is_pipeline(t) {
                done.insert((t, h));
            }
            Ok(())
        }) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => r?,
        }
    }
    Ok((done, in_base))
}

/// The application infos a whitelist lists: this machine's (`t.mine`) found in the replayed
/// databases, since fossilize_replay creates its device from the first one it replays. An
/// error when there are local ones but none of them is there.
pub fn whitelist_apps(t: &Tiers, dbs: &[&Summary]) -> Result<Vec<u64>, String> {
    let apps: Vec<u64> = t.mine.iter().copied().filter(|a| dbs.iter().any(|s| s.apps.binary_search(a).is_ok())).collect();
    if !t.mine.is_empty() && apps.is_empty() {
        return Err("no local application info in the crowd database".into());
    }
    Ok(apps)
}

/// Whether a whitelist of `selected` replays anything from `dbs`: one listing only
/// application infos and pipelines they lack replays nothing and reports success.
pub fn any_replayable(selected: &[Key], dbs: &[&Summary]) -> bool {
    selected.iter().any(|&k| dbs.iter().any(|s| s.offset(k).is_some()))
}

/// Work not yet replayed in tiers 1 and 2. Tier 1 includes the personal pipelines a
/// whitelist can replay (those in the crowd database), since both whitelists list them.
pub fn pending(t: &Tiers, crowd: &Summary, done: &HashSet<Key>) -> (u64, u64) {
    let left = |k: &&Key| !done.contains(*k);
    let t0 = t.t0.iter().filter(|&&k| crowd.offset(k).is_some());
    (t0.chain(&t.t1).filter(left).count() as u64, t.t2.iter().filter(left).count() as u64)
}

/// Escalation state for one replayer cache and driver: the tier last issued, how much work
/// in tiers <= that tier was pending when it was issued, how many invocations in a row it
/// made no progress, how many times in total that tier has been issued, and how many
/// pipelines the replayer cache's base archive held then.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Issued {
    pub tier: u8,
    pub pending: u64,
    pub strikes: u8,
    pub count: u32,
    pub replayed: u64,
}

/// Consecutive no-progress invocations before escalating. Steam often kills a replay as
/// soon as a game starts, so a single run without progress proves nothing.
const STRIKES: u8 = 3;
/// Most times one tier is issued before escalating regardless of progress, so pending
/// counts that move back and forth cannot hold a tier forever.
pub const ISSUE_CAP: u32 = 8;

/// Picks the tier to issue (1, 2, or 3 = no whitelist). Never drops below the last issued
/// tier. Escalates when at most 1% of the issued tier is left (pipelines that fail or are
/// skipped are never recorded as replayed, so a finished tier keeps a few leftovers), after
/// `STRIKES` invocations without progress, or after `ISSUE_CAP` issues of the same tier, so
/// nothing can pin us below `max`. Only after stock replay was reached does a replayer cache
/// whose base archive lost at least 99% of its pipelines (`replayed`) count as cleared and
/// start afresh: smaller drops never reset the escalation.
pub fn choose_tier(p1: u64, p2: u64, replayed: u64, prev: Option<Issued>, max: u8) -> Issued {
    let prev = prev.filter(|s| s.tier < 3 || s.replayed == 0 || replayed * 100 > s.replayed);
    let upto = |k: u8| if k <= 1 { p1 } else { p1 + p2 };
    let lowest = if p1 > 0 { 1 } else if p2 > 0 { 2 } else { 3 };
    let (mut tier, mut strikes) = match prev {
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
    let mut count = match prev {
        Some(s) if s.tier == tier => s.count.saturating_add(1),
        _ => 1,
    };
    if count > ISSUE_CAP && tier < 3 {
        (tier, strikes, count) = (tier + 1, 0, 1);
    }
    let tier = tier.min(max);
    Issued { tier, pending: upto(tier), strikes, count, replayed }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foz::tests::{entry, link_json};

    fn summary(apps: &[u64], pipelines: &[Key], links: &[(Key, u64)]) -> Summary {
        let mut s = Summary { apps: apps.to_vec(), pipelines: pipelines.to_vec(), links: links.to_vec(), ..Default::default() };
        s.pipelines.sort_unstable();
        s.offsets = vec![0; s.pipelines.len()];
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
    fn pending_includes_replayable_personal_pipelines() {
        let (me, a) = (100, 200);
        // (6, 1) is personal and in the crowd database, (6, 9) is personal only.
        let local = summary(&[me], &[(6, 1), (6, 9)], &[]);
        let crowd = summary(&[me, a], &[(6, 1), (6, 2), (6, 3)], &[((6, 1), me), ((6, 2), me), ((6, 2), a), ((6, 3), me)]);
        let t = compute_tiers(&[&local], &[&crowd]);
        assert_eq!((t.t1.as_slice(), t.t2.as_slice()), (&[(6, 2)][..], &[(6, 3)][..]));
        // Whitelisted application infos: mine that the crowd has; none without a local capture.
        assert_eq!(whitelist_apps(&t, &[&crowd]), Ok(vec![me]));
        assert_eq!(whitelist_apps(&compute_tiers(&[], &[&crowd]), &[&crowd]), Ok(vec![]));
        let stranger = summary(&[a], &[(6, 2)], &[((6, 2), a)]);
        assert!(whitelist_apps(&t, &[&stranger]).is_err());
        // Tier 1 replayed but a personal pipeline is not: still tier 1, not the whole bucket.
        let done = HashSet::from([(6, 2)]);
        assert_eq!(pending(&t, &crowd, &done), (1, 1));
        assert_eq!(choose_tier(1, 1, 0, None, 3).tier, 1);
        // A pipeline only the local capture has waits for tier 3 and never holds tier 1.
        let done = HashSet::from([(6, 1), (6, 2)]);
        assert_eq!(pending(&t, &crowd, &done), (0, 1));
        // A selection of local-only pipelines replays nothing.
        assert!(!any_replayable(&[(6, 9)], &[&crowd]));
        assert!(any_replayable(&[(6, 9), (6, 3)], &[&stranger, &crowd]));
    }

    #[test]
    fn escalation() {
        let i = |tier, pending, strikes| Some(Issued { tier, pending, strikes, count: 1, replayed: 0 });
        // Fresh: lowest tier with work.
        assert_eq!(choose_tier(10, 5, 0, None, 3), Issued { tier: 1, pending: 10, strikes: 0, count: 1, replayed: 0 });
        assert_eq!(choose_tier(0, 5, 0, None, 3).tier, 2);
        assert_eq!(choose_tier(0, 0, 0, None, 3).tier, 3);
        // Progress on the issued tier: stay.
        assert_eq!(choose_tier(4, 5, 0, i(1, 10, 2), 3), Issued { tier: 1, pending: 4, strikes: 0, count: 2, replayed: 0 });
        // No progress (interrupted run, or pipelines that never get recorded): strike, then escalate.
        assert_eq!(choose_tier(4, 5, 0, i(1, 4, 0), 3), Issued { tier: 1, pending: 4, strikes: 1, count: 2, replayed: 0 });
        assert_eq!(choose_tier(4, 5, 0, i(1, 4, 1), 3).strikes, 2);
        assert_eq!(choose_tier(4, 5, 0, i(1, 4, 2), 3), Issued { tier: 2, pending: 9, strikes: 0, count: 1, replayed: 0 });
        assert_eq!(choose_tier(4, 5, 0, i(2, 9, 2), 3).tier, 3);
        // Essentially finished (<= 1% left, e.g. skipped pipelines): escalate at once.
        assert_eq!(choose_tier(20, 5, 0, i(1, 6884, 0), 3).tier, 2);
        assert_eq!(choose_tier(69, 5, 0, i(1, 6884, 0), 3).tier, 1);
        // Never drop below an escalated tier while a lower tier is stuck.
        assert_eq!(choose_tier(4, 1, 0, i(2, 9, 0), 3).tier, 2);
        // Lower tiers finished: move up even without state.
        assert_eq!(choose_tier(0, 5, 0, i(1, 10, 0), 3).tier, 2);
        // Passthrough is sticky.
        assert_eq!(choose_tier(3, 0, 0, i(3, 3, 0), 3).tier, 3);
        // Capped: everything done still issues the tier-2 whitelist.
        assert_eq!(choose_tier(0, 0, 0, i(2, 9, 0), 2).tier, 2);
        assert_eq!(choose_tier(0, 0, 0, None, 2).tier, 2);
        // A replayer cache that shrank was cleared: start again at the lowest tier with work.
        let done = Some(Issued { tier: 3, pending: 0, strikes: 0, count: 1, replayed: 5000 });
        assert_eq!(choose_tier(10, 5, 5000, done, 3).tier, 3);
        assert_eq!(choose_tier(10, 5, 0, done, 3), Issued { tier: 1, pending: 10, strikes: 0, count: 1, replayed: 0 });
    }

    #[test]
    fn issue_cap_ends_alternating_progress() {
        // Pending work that goes down and back up (e.g. a replayer cache that is reset) never
        // collects three strikes; the issue cap still moves on.
        let mut prev = None;
        let mut tiers = vec![];
        for n in 0..12 {
            let p1 = if n % 2 == 0 { 20 } else { 10 };
            let s = choose_tier(p1, 5, 0, prev, 3);
            tiers.push(s.tier);
            prev = Some(s);
        }
        assert_eq!(tiers, [1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2]);
        // At the cap tier it stays.
        let s = choose_tier(20, 5, 0, Some(Issued { tier: 1, pending: 10, strikes: 0, count: ISSUE_CAP, replayed: 0 }), 1);
        assert_eq!(s.tier, 1);
    }

    #[test]
    fn replayed_count_drops_keep_the_budget() {
        // A numbered replayer-cache shard gaining and losing one unrelated key: the count drops
        // every other run, with pending work flat or moving back and forth.
        let flat: fn(u64) -> u64 = |_| 10;
        let wobbly: fn(u64) -> u64 = |n| if n % 2 == 0 { 20 } else { 10 };
        for pending in [flat, wobbly] {
            let mut prev = None;
            let mut tiers = vec![];
            for n in 0..40 {
                let s = choose_tier(pending(n), 5, 5000 - n % 2, prev, 3);
                tiers.push(s.tier);
                prev = Some(s);
            }
            let issued = tiers.iter().filter(|&&t| t < 3).count();
            assert!(issued <= 2 * ISSUE_CAP as usize, "{tiers:?}");
            assert!(tiers[issued..].iter().all(|&t| t == 3), "stock from then on: {tiers:?}");
        }
        // Before stock replay was reached, even a drop to nothing keeps the budget.
        let capped = Some(Issued { tier: 1, pending: 10, strikes: 0, count: ISSUE_CAP, replayed: 5000 });
        assert_eq!(choose_tier(20, 5, 0, capped, 3).tier, 2);
        // Cleared after stock replay: tier 1 again, then on from there.
        let done = Some(Issued { tier: 3, pending: 0, strikes: 0, count: 1, replayed: 5000 });
        assert_eq!(choose_tier(600, 300, 4999, done, 3).tier, 3);
        let s = choose_tier(600, 300, 0, done, 3);
        assert_eq!((s.tier, s.count), (1, 1));
        assert_eq!(choose_tier(500, 300, 100, Some(s), 3).count, 2);
        // A replayer cache that never records anything does not restart.
        let empty = Some(Issued { tier: 3, pending: 15, strikes: 0, count: 1, replayed: 0 });
        assert_eq!(choose_tier(10, 5, 0, empty, 3).tier, 3);
    }

    #[test]
    fn summary_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("vf-test-sum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = foz::empty_archive();
        entry(&mut db, 0, 0xaa, b"{}", false);
        entry(&mut db, TAG_LINK, 11, b"{\"link\":{}}", false);
        entry(&mut db, 6, 2, b"{}", true);
        entry(&mut db, 6, 1, b"{}", false);
        entry(&mut db, TAG_LINK, 9, &link_json(0xaa, 6, 1), true);
        entry(&mut db, TAG_LINK, 10, &link_json(0xaa, 4, 77), false);
        let path = dir.join("db.foz");
        std::fs::write(&path, &db).unwrap();
        let cache = dir.join("cache");
        std::fs::create_dir(&cache).unwrap();
        let db = open_db(&path, &cache).unwrap();
        let s = &db.summary;
        assert_eq!(s.pipelines, vec![(6, 1), (6, 2)]);
        assert_eq!(s.links, vec![((6, 1), 0xaa)]);
        assert_eq!(s.counts[TAG_LINK as usize], 3);
        let first = |key| foz::read_payload(&db.file, s.offset(key).unwrap(), key, 64);
        assert_eq!((first((6, 1)), first((6, 2))), (Some(b"{}".to_vec()), Some(b"{}".to_vec())));
        assert_eq!(&open_db(&path, &cache).unwrap().summary, s);
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        // Corrupted cache is ignored and rebuilt, including one claiming huge element counts.
        let c = std::fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path();
        std::fs::write(&c, b"VFSUM03\ngarbage").unwrap();
        assert_eq!(&open_db(&path, &cache).unwrap().summary, s);
        // Replacing the file at the path (rename, as Steam's updates do) is noticed.
        assert!(db.is_at(&path));
        std::fs::write(dir.join("new.foz"), foz::empty_archive()).unwrap();
        std::fs::rename(dir.join("new.foz"), &path).unwrap();
        assert!(!db.is_at(&path));
        let mut huge = vec![0u8; 8 * TAG_COUNT];
        huge.extend(u64::MAX.to_le_bytes());
        assert!(decode_summary(&huge).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dependency_closure() {
        let dir = std::env::temp_dir().join(format!("vf-test-deps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        let gfx = |parents: &[u64]| {
            let libs: Vec<String> = parents.iter().map(|p| format!("\"{p:016x}\"")).collect();
            format!(r#"{{"version":6,"graphicsPipelines":{{"x":{{"basePipelineHandle":"0000000000000000","pNext":[{{"libraries":[{}],"sType":1000290000}}]}}}}}}"#, libs.join(",")).into_bytes()
        };
        let mut a = foz::empty_archive();
        entry(&mut a, 6, 1, &gfx(&[2]), true); // 1 -> 2 -> 3: chain of two
        entry(&mut a, 6, 2, &gfx(&[3]), false);
        entry(&mut a, 6, 3, &gfx(&[]), true);
        entry(&mut a, 6, 4, &gfx(&[5]), true); // 4 <-> 5: cycle
        entry(&mut a, 6, 5, &gfx(&[4, 99]), true); // 99 is not in the archive
        entry(&mut a, 7, 6, br#"{"version":6,"computePipelines":{"x":{"basePipelineHandle":"0000000000000002"}}}"#, true);
        entry(&mut a, 6, 7, &[vec![b' '; MAX_PIPELINE_JSON as usize], gfx(&[3])].concat(), true); // oversized
        entry(&mut a, 7, 2, br#"{"version":6,"computePipelines":{}}"#, false);
        let path = dir.join("db.foz");
        std::fs::write(&path, &a).unwrap();
        let cache = dir.join("cache");
        let db = open_db(&path, &cache).unwrap();
        let later = Instant::now() + std::time::Duration::from_secs(60);
        let deps = |sel: &[Key]| dependencies(&db, sel, 1, &cache, later).unwrap();
        // Selected child, parent not selected: parent and grandparent added.
        assert_eq!(deps(&[(6, 1)]), Deps { added: vec![(6, 2), (6, 3)], unknown: 0 });
        assert_eq!(deps(&[(6, 2), (6, 1)]), Deps { added: vec![(6, 3)], unknown: 0 });
        // Cycle terminates; references outside the archive are dropped.
        assert_eq!(deps(&[(6, 4)]), Deps { added: vec![(6, 5)], unknown: 0 });
        // Parents have the child's tag: compute 6 depends on compute 2 only.
        assert_eq!(deps(&[(7, 6)]), Deps { added: vec![(7, 2)], unknown: 0 });
        // Oversized payload: kept, dependencies unknown; the rest of the plan stands.
        assert_eq!(deps(&[(6, 7), (6, 4), (6, 50)]), Deps { added: vec![(6, 5)], unknown: 1 });
        // Served from the cache: a corrupted cache file is recomputed.
        let c = cache.join(format!("deps-{:016x}-1.bin", fnv(&db.canonical)));
        assert_eq!(decode_deps(&std::fs::read(&c).unwrap()[8 + 8 + db.header.len()..]).unwrap().unknown, 1);
        std::fs::write(&c, b"VFDEP01\n").unwrap();
        assert_eq!(deps(&[(6, 7), (6, 4), (6, 50)]).unknown, 1);
        // Past the deadline: an error, nothing cached.
        let _ = std::fs::remove_file(&c);
        assert!(dependencies(&db, &[(6, 1)], 1, &cache, Instant::now() - std::time::Duration::from_secs(1)).is_err());
        assert!(!c.exists());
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
        assert_eq!(done, (HashSet::from([(6, 1), (7, 2)]), 1));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
