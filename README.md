# vulkan-fudger

vulkan-fudger prioritises Steam's Vulkan shader pre-caching on Linux. A large shared pipeline database can contain far more pipelines than your machine uses. The wrapper asks Steam's existing Fossilize replayer to work through your recorded pipelines and a popular subset first, so that useful pre-caching can finish sooner.

## Install

On x86_64 or aarch64 Linux, download and verify the latest release as your regular user.

```sh
curl -fsSL https://raw.githubusercontent.com/luinbytes/vulkan-fudger/main/install.sh | sh
```

Build and install from a source checkout with a current stable Rust toolchain.

```sh
cargo build --release
VULKAN_FUDGER_BINARY=target/release/vulkan-fudger sh install.sh
```

Log out and back in so Steam inherits the hook. Check the hook configuration, the current environment, and recent wrapper logs.

```sh
"$HOME/.local/bin/vulkan-fudger" status
```

To uninstall, run the following command and log out and back in.

```sh
"$HOME/.local/bin/vulkan-fudger" uninstall
```

The binary's `install`, `uninstall`, and `status` commands accept `--dry-run`. Status is always read-only. Uninstall removes the installed binary and hook while retaining the wrapper cache and log.

Set `VULKAN_FUDGER_DISABLE=1` in Steam's environment to use stock replay. Set `VULKAN_FUDGER_MAX_TIER=1`, `2`, or `3` there to cap escalation. The default is `3`. With a cap of `1` or `2`, the wrapper keeps requesting that capped tier after it runs out of tracked work.

## How it works

Fossilize invokes the wrapper through its own `FOSSILIZE_REPLAY_WRAPPER` hook. The wrapper checks the replayer cache for the current driver UUID and supplies a pipeline-only `--on-disk-replay-whitelist` when it can prioritise the input.

- **T0** includes pipelines from the machine's local capture.
- **T1** adds crowd pipelines linked to at least two application-info hashes, restricted to the local application's bucket when known.
- **T2** adds the rest of the local bucket. Without a known bucket, T1 uses all popular pipelines and T2 adds none.
- **T3** restores the original input and arguments, allowing stock replay of all remaining work.

Whitelists are cumulative and use the crowd database alone. Pipelines found only in the local capture wait for T3. On later invocations, the wrapper advances when at most 1% of the previously pending T1 and T2 work for the issued tier remains, or after three consecutive invocations show no progress.

## Results

All measurements come from one 28-thread machine with an RTX 3060 and NVIDIA driver 615.78 on 2026-12-04. The replay comparison uses BeamNG.drive (app ID 284160) and a cold driver cache. A game and Steam's own background replay were also running, so the wall times are noisy and pessimistic.

| Result | Value | Basis |
| --- | --- | --- |
| Stock replay, 8 threads, nice 19 | 82,366 of 1,800,249 work items in 3,323 s. Driver cache reached 2.9 GB at 4.6%. | Measured |
| Stock replay through the whole database | ~20 hours. Later pipelines could reuse compiled shaders more often and finish sooner. | Extrapolated |
| First pass whitelist (T0 + T1) | 9,829 pipelines, 0.55% of the crowd database, or 182× fewer by count. | Measured by count |
| First pass, upstream Fossilize, 4 threads, nice 19 | 9,820 pipelines in 4 min 03 s, zero crashes. | Measured |
| First pass, Steam's shipped binary with `--spirv-val`, 4 threads, nice 19 | 10,049 work items in 5 min 14 s. | Measured |
| Work through T2 | 481,584 pipelines, 27% of stock, or about 3.7× fewer by count. | Measured by count |
| Planning overhead per invocation | 6.8 s for a cold scan of the 5.68 GB database and ~1.5 s with a cached summary. Includes a ~0.7 s driver UUID probe. | Measured |

Pipeline counts and Fossilize work-item counts use different units. See [design and reproduction notes](docs/DESIGN.md) for the dataset, the timing comparison, and the whitelist caveats.

## Safety

The wrapper treats Steam and driver cache files as read-only. Steam's Fossilize replayer runs pipeline creation and the driver writes its own cache. The wrapper stores its summaries, state, whitelists, temporary UUID probe files, and log under `~/.cache/vulkan-fudger` or `$XDG_CACHE_HOME/vulkan-fudger`.

A native install writes `~/.local/bin/vulkan-fudger` and `~/.config/environment.d/50-vulkan-fudger.conf`, using `$XDG_CONFIG_HOME` for the hook when set. If Flatpak Steam is detected, installation also places a copy under `~/.var/app/com.valvesoftware.Steam/.local/bin/` and sets a per-user Flatpak override. The installer confines its writes to your home directory. The standalone `plan -o` command writes to the output path you specify.

The wrapper passes the original arguments through to Fossilize in these cases:

- The kill switch is enabled, or the arguments are unknown, malformed, or contain non-UTF-8 text.
- The invocation asks for help, runs a replayer worker, supplies an existing replay whitelist or mask, or requests a specific pipeline or range.
- The replayer cache argument is missing, the input has no application links, or the whitelist would need zero or multiple crowd databases.
- Planning fails because of an invalid tier cap, file or archive errors, an unsuccessful driver UUID probe, a panic, or a timeout.

A pipeline marked “skipped for now” can be replayed in a later pass. If it still needs compiling when the game first uses it, the driver compiles it as it would without pre-caching. This is normal behaviour and leaves the caches valid.

## Limits and unverified

- Not yet run inside a real Steam session. That requires the environment variable in Steam's environment, which means a re-login. Verification used Steam's shipped `fossilize_replay` binary by hand with Steam's argument shape.
- Whether Steam re-invokes the replayer after an early finish, and how its progress dialog reacts, is unverified.
- Only NVIDIA proprietary was measured. Mesa (RADV/ANV) and Flatpak Steam are unverified. The selection approach is driver-agnostic by construction because it only changes which pipelines Fossilize is asked to replay. Gains depend on application links in each game's database. Databases without links pass through to stock behaviour unchanged.
- Games whose crowd database is small gain little. The gain scales with how much of the database is other people's content.
- The 100× figure describes first-pass time to readiness. Driver compile speed is unchanged.
