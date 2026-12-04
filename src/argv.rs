//! Classification of fossilize_replay's command line (mirrors its CLIParser table).

/// Options followed by one value.
const ONE_VALUE: &[&str] = &[
    "--device-index", "--on-disk-pipeline-cache", "--on-disk-validation-cache", "--on-disk-validation-blacklist",
    "--on-disk-validation-whitelist", "--on-disk-replay-whitelist", "--on-disk-replay-whitelist-mask",
    "--num-threads", "--loop", "--pipeline-hash", "--enable-pipeline-stats", "--on-disk-module-identifier",
    "--shm-name", "--shm-mutex-name", "--metadata-name", "--shmem-fd", "--control-fd", "--shader-cache-size",
    "--timeout-seconds", "--implicit-whitelist", "--replayer-cache",
];
const TWO_VALUES: &[&str] = &["--graphics-pipeline-range", "--compute-pipeline-range", "--raytracing-pipeline-range"];
const FLAGS: &[&str] = &[
    "--enable-validation", "--spirv-val", "--quiet-slave", "--master-process", "--progress",
    "--ignore-derived-pipelines", "--log-memory", "--null-device", "--fail-on-pipeline-compile-required",
    "--skip-pipelines-on-compile-required", "--disable-signal-handler", "--disable-rate-limiter",
];
/// Invocations we must not alter.
const PASS_THROUGH: &[&str] = &[
    "--help", "--slave-process", "--on-disk-replay-whitelist", "--on-disk-replay-whitelist-mask", "--pipeline-hash",
];

#[derive(Debug, PartialEq)]
pub struct Replay {
    pub databases: Vec<String>,
    pub implicit: Vec<usize>,
    pub replayer_cache: String,
    pub device_index: Option<String>,
}

/// `Ok(replay)` when the invocation is a plain replay we may plan for, otherwise
/// `Err(reason)` to pass it through untouched.
pub fn classify(args: &[String]) -> Result<Replay, String> {
    let mut r = Replay { databases: vec![], implicit: vec![], replayer_cache: String::new(), device_index: None };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if !a.starts_with('-') {
            r.databases.push(a.to_string());
        } else if PASS_THROUGH.contains(&a) || TWO_VALUES.contains(&a) {
            return Err(format!("{a} given"));
        } else if ONE_VALUE.contains(&a) {
            let v = it.next().ok_or_else(|| format!("{a} without value"))?;
            match a {
                "--implicit-whitelist" => r.implicit.push(v.parse().map_err(|_| format!("bad {a} {v}"))?),
                "--replayer-cache" => r.replayer_cache = v.clone(),
                "--device-index" => r.device_index = Some(v.clone()),
                _ => {}
            }
        } else if !FLAGS.contains(&a) {
            return Err(format!("unknown argument {a}"));
        }
    }
    if r.databases.is_empty() {
        return Err("no database".into());
    }
    if r.replayer_cache.is_empty() {
        // Without it there is no record of what was already compiled to plan against.
        return Err("no --replayer-cache".into());
    }
    if let Some(&i) = r.implicit.iter().find(|&&i| i >= r.databases.len()) {
        return Err(format!("--implicit-whitelist {i} out of range"));
    }
    Ok(r)
}

/// `args` without the implicit-whitelist databases and `--implicit-whitelist` options.
/// Fossilize only applies a replay whitelist correctly in master/slave mode with a single
/// database: with several, the metadata exported to slaves is unfiltered, so slaves index
/// a different pipeline list than the master counted.
pub fn without_implicit(args: &[String], implicit: &[usize]) -> Vec<String> {
    let mut out = vec![];
    let (mut db, mut it) = (0, args.iter());
    while let Some(a) = it.next() {
        if !a.starts_with('-') {
            if !implicit.contains(&db) {
                out.push(a.clone());
            }
            db += 1;
        } else if a == "--implicit-whitelist" {
            it.next();
        } else {
            out.push(a.clone());
            if ONE_VALUE.contains(&a.as_str()) {
                out.extend(it.next().cloned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    const STEAM: &str = "local.foz crowd.foz --master-process --quiet-slave --shmem-fd 5 --control-fd 6 --spirv-val \
        --num-threads 4 --on-disk-validation-whitelist wl.foz --replayer-cache /d/replay_cache --device-index 0 \
        --timeout-seconds 10 --implicit-whitelist 0";

    #[test]
    fn steam_invocation() {
        let r = classify(&args(STEAM)).unwrap();
        assert_eq!(r.databases, vec!["local.foz", "crowd.foz"]);
        assert_eq!(r.implicit, vec![0]);
        assert_eq!(r.replayer_cache, "/d/replay_cache");
        assert_eq!(r.device_index.as_deref(), Some("0"));
        let single = without_implicit(&args(STEAM), &r.implicit);
        assert_eq!(single.join(" "), STEAM.replacen("local.foz ", "", 1).replace(" --implicit-whitelist 0", "")
            .split_whitespace().collect::<Vec<_>>().join(" "));
        assert_eq!(classify(&single).unwrap().databases, vec!["crowd.foz"]);
    }

    #[test]
    fn pass_through_cases() {
        for extra in [
            "--slave-process",
            "--on-disk-replay-whitelist x.foz",
            "--on-disk-replay-whitelist-mask pipeline",
            "--pipeline-hash 1234",
            "--graphics-pipeline-range 0 10",
            "--compute-pipeline-range 0 10",
            "--raytracing-pipeline-range 0 10",
            "--help",
            "--some-future-option",
            "--implicit-whitelist x",
            "--implicit-whitelist 5",
            "--num-threads",
        ] {
            assert!(classify(&args(&format!("{STEAM} {extra}"))).is_err(), "{extra}");
        }
        assert!(classify(&args("--progress --replayer-cache /d/rc")).is_err(), "no database");
        assert!(classify(&args("a.foz --progress")).is_err(), "no replayer cache");
        assert!(classify(&args("a.foz --progress --replayer-cache /d/rc")).is_ok());
    }
}
