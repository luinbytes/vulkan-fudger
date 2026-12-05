# Design and measurements

All measurements are from one 28-thread machine with an RTX 3060 and NVIDIA driver 615.78, on 2026-12-04. The BeamNG.drive dataset is from app ID 284160. A game and Steam's own background replay were also running, so absolute times are noisy and pessimistic.

## Where the time goes

On a 12,043-pipeline database (app ID 895870), a cold driver cache and four replay threads produced the following accumulated timings.

| Work | Measured time |
| --- | --- |
| Archive parsing | 0.038 s |
| Creation of 4,608 shader modules | 0.068 s |
| Pipeline creation | 67.1 s (64.05 s graphics + 3.05 s compute) |

Driver pipeline creation accounts for over 99% of this measured replay work. Cache I/O, parsing, and serialisation account for little of it. The pipeline time sums work across threads, so use wall time for replay comparisons.

## What already exists and what we reuse

Fossilize already provides parallel master/slave replay, crash isolation, a replay whitelist, and a replayer cache that lets it skip pipelines already recorded as replayed. The wrapper uses Fossilize's own `FOSSILIZE_REPLAY_WRAPPER` hook and leaves pipeline creation to the replayer. Steam still selects the per-driver cache directories and Vulkan still populates its own on-disk driver cache. [ValveSoftware/Fossilize](https://github.com/ValveSoftware/Fossilize)

Application links are already in the archive format. Upstream `fossilize_replay` does not consult them when choosing what to replay. `fossilize-prune` uses them. The wrapper reads the links and gives the existing replayer a whitelist of pipelines plus the machine's own application-info record. [ValveSoftware/Fossilize](https://github.com/ValveSoftware/Fossilize)

## The idea

Prioritise pipelines that the machine has captured during play, then use crowd database links as a signal for which other pipelines may be used. An application bucket is the set of distinct crowd pipelines linked to an application-info hash found in the local capture. Popularity counts distinct linked application-info hashes.

### The BeamNG.drive database

The 5.68 GB crowd archive `steam_pipeline_cache.foz` contains 1,788,194 pipelines (1,783,323 graphics, 4,870 compute, and 1 raytracing), 149,246 SPIR-V modules (9.8 GB uncompressed), 144,166 distinct shader-stage sets, 26 application-info records, and 1,986,718 application links.

The machine captured 2,945 pipelines during play, about 0.16% of the crowd pipeline count. The crowd archive contains 2,936 of those pipelines. All 2,936 link to the machine's application-info hash, whose bucket contains 481,575 pipelines (27% of the crowd archive).

Across all buckets, 22,584 pipelines (1.27%) link to at least two application-info hashes. That set contains 57.6% of the locally used pipelines. This result is promising and comes from one game on one machine.

| Tier | Selection | Pipelines |
| --- | --- | --- |
| T0 | Personal capture | 2,945 |
| T1 | Popular in the local bucket, excluding T0 | 6,884 |
| T2 | Rest of the local bucket after T0 and T1 | 471,755 |
| T3 | Stock replay with the original inputs | 1,788,194 in the crowd archive |

If the local application hash is unknown, T1 uses popular pipelines from all buckets and T2 is empty. The measured first whitelist (T0 + T1) contains 9,829 entries, 0.55% of the crowd count, or 182× fewer entries by count.

### Applying the whitelist

In the tested Fossilize master/slave runs with two or more input databases, the master counted the replay whitelist but the slaves replayed from an unfiltered list. For T1 and T2 the wrapper therefore passes only the crowd database, removes the implicit-whitelist arguments for the local capture, and includes T0 hashes in its explicit whitelist. The nine pipelines found only in the local capture wait for T3, when the original argument list and both inputs return.

Fossilize creates its Vulkan device from the first application-info record it replays, in hash order. Dropping the local capture would leave that choice to the crowd archive's 26 records. The whitelist therefore also covers application info (mask `2c1`: tags 0, 6, 7 and 9) and lists only this machine's records. If none of them is in the crowd archive, the wrapper passes through. With the upstream replayer, mask `pipeline` replayed all 26 records and created the device from another user's (`BeamNG GFX2`, API 1.4). Mask `2c1` replayed only the local record (`BeamNG`, API 1.3). Without a local capture there is no local record, so the mask is `2c0` (tags 6, 7 and 9). The planner emits only these two masks, the wrapper accepts only these two, and the planner records state only after checking that the wrapper will run its decision. A whitelist must contain at least one pipeline of the crowd archive, because one with application info alone replays nothing and exits successfully.

A filtered archive hides every pipeline outside the whitelist from Fossilize, including the base pipelines (`basePipelineHandle`) and pipeline libraries (`libraries` in a `VkPipelineLibraryCreateInfoKHR`) that a whitelisted pipeline needs, and Fossilize then cannot build it. The planner reads the selected pipelines' payloads from the crowd archive and adds every referenced pipeline found there, following up to 16 levels. Payloads over 1 MiB or that fail their checks are kept but their parents stay unknown, and the log reports how many. The result is cached per archive and tier. On BeamNG.drive the lookup read all 481,584 T0 to T2 payloads without errors and found no references. It took 0.13 s for T0 + T1 and 6.3 s for T0 + T2 when cold, and up to 15 ms cached.

The wrapper probes Fossilize with an empty archive to get the current Vulkan device's pipeline-cache UUID. The probe runs with the address-space limit Steam gave the wrapper. It reads replayed pipeline keys from the matching replayer cache and its numbered siblings. The summary cache reuses scans when the database path, device, inode, size, and modification time match. A database that changes while it is scanned is not used. Just before it records state and hands over a decision, the planner checks that the crowd database path still names the scanned file, and otherwise passes through. Fossilize opens the path after that check, so a replacement in that last moment is not detected.

The first invocation starts at the lowest tier with pending tracked work, subject to the tier cap. The wrapper checks pending keys across invocations. T0 keys that are in the crowd archive count as tier-1 work, because both whitelists list them. T0 keys found only in the local capture do not count, because only T3 can replay them. When the count for the issued tier falls to at most 1% of the previous invocation's pending count, the wrapper treats the tier as finished. Failed or skipped pipelines never enter the replayer cache, so it also advances after three consecutive no-progress invocations. The recorded state is keyed by the canonical replayer cache path and driver UUID and is updated under a file lock. The replayer cache is scanned under that lock, so concurrent planners decide in the order they record. The state also records the crowd database's identity and the number of pipelines in the replayer cache's base archive `<base>.<uuid>.foz`. A different database starts again at T1. Once T3 was reached, a base archive that has lost at least 99% of its pipelines was cleared and also starts again at T1. The numbered shards do not count here: they appear and are merged into the base archive, so their count can fall without anything being lost. Smaller drops never reset the escalation, the strikes or the issue count. A tier is issued at most eight times before the wrapper escalates regardless of progress. An issue counts when it is handed to Fossilize, so replays that Steam interrupts count too. Unreadable or invalid state makes that one invocation run stock and is deleted, so the next one starts again at T1. Coverage comes from Fossilize's replayer cache. Fossilize itself skips only the pipelines in `<base>.<uuid>.foz`. Pipelines recorded only in the numbered `<base>.<uuid>.N.foz` shards, which Steam merges later, can be submitted again and then hit the driver cache. The default cap permits escalation to T3.

### Replay times

- **Measured, stock.** With a cold driver cache, eight threads and nice 19, stock replay was stopped unfinished after 27,393 s (7 h 36 min), with 919,563 of 1,905,485 work items done (48%). It parsed 808,960 graphics pipelines and compiled 800,912, with zero crashes. The elapsed time is a lower bound on total stock time.
- **Extrapolated, stock.** Linear extrapolation gives roughly 56,800 s (15.8 hours) for the full crowd database. Later pipelines may reuse compiled shaders more often, which would lower the total.
- **Measured, first pass.** With a cold driver cache, four threads and nice 19, the T0 + T1 pass compiled 9,820 pipelines in 4 min 03 s with upstream Fossilize and zero crashes. With Steam's shipped `fossilize_replay` and `--spirv-val`, the same selection took 5 min 14 s for 10,049 work items.
- **Estimated time to readiness.** Compared with the 314 s Steam first pass, the measured stock time is an 87× lower bound and the extrapolated stock time is about 180×, with half the threads on the first pass. This compares time until the pipelines this machine uses are ready, not total work done. Nine personal pipelines are outside the crowd archive and wait for T3. Completing T0 through T2 covers 481,584 pipelines, about 27% of the stock count or 3.7× fewer by count. Full T2 replay was not timed.
- **Measured planning overhead.** In the planner process, a cold run on the 5.68 GB archive took 4.2 s. Cached runs took 0.8–1.0 s, and one cached run right after a full replay took 4.7 s. All include the Vulkan device probe. Peak resident memory was about 220 MiB, inside the planner's 2 GiB address-space limit.

## Ideas tested and rejected

- **Deduplicate by shader-stage set.** Grouping 4,474 timed graphics pipelines in the smaller database by identical shader-stage sets produced 2,190 groups. Summing the slowest member of every group gives 54.1 s. All other members total 9.9 s, and the median cost for a member after the first is 0.01 ms. This is consistent with the NVIDIA driver already reusing compiled shaders across pipelines that differ only in fixed-function state. Taking only one member per set could save at most about 15% of the measured graphics time there. Mesa was not measured.
- **Prioritise by archive position.** Local pipelines were distributed uniformly across crowd archive deciles. Position gave no useful signal for this game.

## Speculative ideas (not built)

| Idea | What to measure |
| --- | --- |
| Tune the popularity threshold across games and machines. | Compare coverage against held-out local captures, first-pass wall time, and replay work for several thresholds across games, GPUs, and driver versions. |
| Share compiled driver caches between identical GPU and driver machines. | Measure cache acceptance, correctness, and startup savings on matching machines, and rejection or failure on near matches. Evaluate the security of importing untrusted driver blobs and compatibility across driver versions. |
| Precompile at shader-stage level on Mesa with `VK_EXT_graphics_pipeline_library` or shader objects. | Measure driver support and cache reuse between precompile and actual game pipeline creation. Compare cold compile time and first-use stalls on RADV and ANV. |
| Infer the application bucket before first launch. | Compare the predicted bucket with the eventual local application-info hashes. Measure selection coverage, time saved, and the work cost of a wrong prediction. |

## How to reproduce the measurements

The original analysis scripts live outside this repository. Use a copy of the local capture and the matching `steam_pipeline_cache.foz` for the following procedure.

1. Run `vulkan-fudger stats --local <local.foz> <crowd.foz>` for object counts, application bucket sizes, the distinct popularity count, and tier sizes. For capture coverage, intersect local and crowd pipeline keys by resource tag and hash. Intersect the local keys with the keys linked to at least two distinct application-info hashes. For the archive-position test, tally the matching local keys by crowd archive decile.
2. Use four threads and a cold driver cache on the smaller app ID 895870 archive. Record Fossilize's archive parse, shader module creation, and pipeline creation timings. Run `fossilize-replay --enable-pipeline-stats <output.csv> --num-threads 4 <db.foz>` for per-pipeline data on a driver that supports pipeline stats. Join timings to the recorded pipelines by hash, group by identical shader-stage sets, and sum the slowest member of each group and the remaining members separately.
3. For the BeamNG.drive comparison, start each run with a cold driver cache and a fresh replayer cache using separate test paths. Record elapsed wall time, progress counters, and driver cache size. Run stock replay at nice 19 with eight threads, with the same two database inputs and implicit whitelist shape Steam uses. To extrapolate the observed slope, multiply elapsed time by the ratio of total to completed work items.
4. Run the wrapper with the same Steam argument shape at nice 19 with four threads, using a fresh wrapper state directory so it issues T1. Set `FOSSILIZE_REPLAY_WRAPPER` to the built wrapper when running Fossilize by hand. Compare an upstream build and Steam's shipped binary with `--spirv-val`. Use distinct replayer cache paths across runs so Fossilize records progress independently. For a manual whitelist, generate it with `vulkan-fudger plan --local <local.foz> --tier 1 -o <whitelist.foz> <crowd.foz>`, which lists the same application info as the wrapper, and pass the crowd database alone with `--on-disk-replay-whitelist <whitelist.foz>` and the `--on-disk-replay-whitelist-mask` it prints (`2c1` with a local capture).
5. Compare `plan_ms` in the wrapper log with a fresh summary cache and a reused summary cache. Keep the input archives and driver fixed. Record wall time alongside work counts and report whether a game or another replayer was running, since this affects the comparison.
