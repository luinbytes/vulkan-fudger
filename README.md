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

`VULKAN_FUDGER_BINARY` installs the local file you name as is, without checksum verification.

Log out and back in so Steam inherits the hook. Check the hook configuration, the current environment, and recent wrapper logs.

```sh
"$HOME/.local/bin/vulkan-fudger" status
```

To uninstall, run the following command and log out and back in.

```sh
"$HOME/.local/bin/vulkan-fudger" uninstall
```

The binary's `install`, `uninstall`, and `status` commands accept `--dry-run`. Status is always read-only. Install and uninstall refuse any destination that does not resolve inside `$HOME`. Install stops without changes in these cases:

- The environment.d file already exists with other content. Move it away, then rerun install.
- `~/.local/bin/vulkan-fudger` exists and is not exactly the binary the environment.d file records, even if it is a copy of the binary being installed. Move it away, then rerun.
- The binary path is not UTF-8, or contains a control character, backslash, `$` or quote.

Install records the size and hash of the binary in the environment.d file, and creates an absent binary without replacing a file that appears meanwhile. If it cannot write the environment.d file, it removes the binary it just created or puts back the one it replaced, so a rerun works. An install by 0.1.0 is upgraded in place while its binary is unchanged.

Uninstall changes nothing and exits with an error if the environment.d file differs from what install writes, or if the recorded binary is missing or fails the digest check. With a matching pair, uninstall removes the environment.d file first and then the binary. If removing the file fails, the binary stays. Uninstall retains the wrapper cache and log. After uninstall, `FOSSILIZE_REPLAY_WRAPPER` stays set in the current login session until the next login. Fossilize falls back to stock replay in the meantime.

### Flatpak Steam

Install and uninstall never change Flatpak Steam or run `flatpak`. When they find `~/.var/app/com.valvesoftware.Steam` or a Flatpak installation of it, they print the commands to run by hand. Use GNU `cp` to copy the binary into the app directory, which the sandbox sees at the same path, then set a per-user override.

```sh
mkdir -p ~/.var/app/com.valvesoftware.Steam/.local/bin
cp -nT ~/.local/bin/vulkan-fudger ~/.var/app/com.valvesoftware.Steam/.local/bin/vulkan-fudger
flatpak override --user --env=FOSSILIZE_REPLAY_WRAPPER="$HOME/.var/app/com.valvesoftware.Steam/.local/bin/vulkan-fudger" com.valvesoftware.Steam
```

If a file is already at `~/.var/app/com.valvesoftware.Steam/.local/bin/vulkan-fudger`, check it before replacing it. To upgrade, check the existing copy and move it away before rerunning the copy command. To undo it, list the overrides with `flatpak override --user --show com.valvesoftware.Steam`. If the `FOSSILIZE_REPLAY_WRAPPER` line is the only one, `flatpak override --user --reset com.valvesoftware.Steam` removes it. Otherwise delete just that line from `~/.local/share/flatpak/overrides/com.valvesoftware.Steam`. Do not use `--unset-env`, which keeps an entry that unsets the variable. Then delete the copy. Version 0.1.0 set this up automatically. Later versions leave that copy and override as they are, so update or remove them by hand.

Set `VULKAN_FUDGER_DISABLE=1` in Steam's environment to use stock replay. Set `VULKAN_FUDGER_MAX_TIER=1`, `2`, or `3` there to cap escalation. The default is `3`. With a cap of `1` or `2`, the wrapper keeps requesting that capped tier after it runs out of tracked work.

## How it works

Fossilize invokes the wrapper through its own `FOSSILIZE_REPLAY_WRAPPER` hook. The wrapper checks the replayer cache for the current driver UUID and supplies an `--on-disk-replay-whitelist` of pipelines plus the machine's own application-info record when it can prioritise the input. Fossilize creates its Vulkan device from the first application info it replays, so the device keeps this machine's settings. Without a local capture the whitelist lists pipelines only. Fossilize can only build a pipeline whose base pipeline and pipeline libraries are also whitelisted, so the wrapper adds those parents from the crowd database.

- **T0** includes pipelines from the machine's local capture.
- **T1** adds crowd pipelines linked to at least two application-info hashes, restricted to the local application's bucket when known.
- **T2** adds the rest of the local bucket. Without a known bucket, T1 uses all popular pipelines and T2 adds none.
- **T3** restores the original input and arguments, allowing stock replay of all remaining work.

Whitelists are cumulative and use the crowd database alone. Pipelines found only in the local capture wait for T3. Personal pipelines that are in the crowd database count as T1 work. On later invocations, the wrapper advances when at most 1% of the previously pending work for the issued tier remains, after three consecutive invocations show no progress, or after the same tier has been issued eight times. Replays that Steam interrupts count toward those eight. A new crowd database starts again at T1. So does a replayer cache whose base archive has lost at least 99% of its pipelines since stock replay was reached, because it was cleared. The numbered shards beside it do not count for this, and smaller drops never reset the escalation.

## Results

All measurements come from one 28-thread machine with an RTX 3060 and NVIDIA driver 615.78 on 2026-12-04. The replay comparison uses BeamNG.drive (app ID 284160) and a cold driver cache. A game and Steam's own background replay were also running, so the wall times are noisy and pessimistic.

| Result | Value | Basis |
| --- | --- | --- |
| Stock replay, 8 threads, nice 19 | Stopped unfinished after 27,393 s (7 h 36 min), with 919,563 of 1,905,485 work items done (48%). Parsed 808,960 graphics pipelines and compiled 800,912, with zero crashes. This is a lower bound on total stock time. | Measured |
| Stock replay through the whole database | ~56,800 s (15.8 hours). Later pipelines could reuse compiled shaders more often and finish sooner. | Extrapolated |
| First pass whitelist (T0 + T1) | 9,829 pipelines, 0.55% of the crowd database, or 182× fewer by count. | Measured by count |
| First pass, upstream Fossilize, 4 threads, nice 19 | 9,820 pipelines in 4 min 03 s, zero crashes. | Measured |
| First pass, Steam's shipped binary with `--spirv-val`, 4 threads, nice 19 | 10,049 work items in 5 min 14 s. | Measured |
| Work through T2 | 481,584 pipelines, 27% of stock, or about 3.7× fewer by count. | Measured by count |
| Planning overhead per invocation | 4.2 s for a cold scan of the 5.68 GB database and 0.8–1.0 s with a cached summary, including the driver UUID probe. Peak planner memory was about 220 MiB. | Measured |
| Parent pipeline lookup (base pipelines and pipeline libraries) | 0.13 s for T0 + T1 and 6.3 s for T0 + T2 on a cold run, 0–15 ms cached. BeamNG.drive uses no pipeline libraries, so no parents were added. | Measured |

Pipeline counts and Fossilize work-item counts use different units. See [design and reproduction notes](docs/DESIGN.md) for the dataset, the timing comparison, and the whitelist caveats.

## Safety

The wrapper treats Steam and driver cache files as read-only. Steam's Fossilize replayer runs pipeline creation and the driver writes its own cache. The wrapper stores its summaries, state, whitelists, temporary UUID probe files, and log under `~/.cache/vulkan-fudger` or `$XDG_CACHE_HOME/vulkan-fudger`. It uses only absolute paths there, creates the directory private to your user, makes an existing one private, and refuses one that is a symlink or owned by someone else. It deletes its own whitelists, temporary files, and probe directories there after seven days without use. Planning runs in a separate process limited to 2 GiB of address space and 60 seconds. The process Steam starts does no cache or log I/O of its own and always continues into Fossilize.

Install writes only `~/.local/bin/vulkan-fudger` and `~/.config/environment.d/50-vulkan-fudger.conf`, using `$XDG_CONFIG_HOME` for the hook when set. It confines its writes to your home directory and never changes Flatpak files. The standalone `plan -o` command writes to the output path you specify.

The wrapper passes the original arguments through to Fossilize in these cases:

- The kill switch is enabled, Steam left `SIGCHLD` ignored, or the arguments are unknown, malformed, have a non-numeric value for a numeric option, or contain non-UTF-8 text.
- The invocation asks for help, runs a replayer worker, uses `--null-device`, supplies an existing replay whitelist or mask, or requests a specific pipeline or range.
- The replayer cache argument is missing, the input has no application links, the whitelist would need zero or multiple crowd databases, the crowd database is not a `.foz` archive, none of the machine's application-info records is in it, or no pipeline of the issued tier is in it.
- Planning fails or is stopped: an invalid tier cap, file or archive errors, a database that changes while it is read or is replaced before the decision, an unsuccessful driver UUID probe, a kernel without `close_range`, a crash, the memory limit, or the time limit. If Fossilize cannot start with the planned arguments, the wrapper retries with the original ones.
- The escalation state is unreadable. That invocation runs stock and the record is deleted, so the next one starts again at T1. Coverage is recomputed from Fossilize's replayer cache.

A pipeline marked “skipped for now” can be replayed in a later pass. If it still needs compiling when the game first uses it, the driver compiles it as it would without pre-caching. This is normal behaviour and leaves the caches valid.

## Limits and unverified

- Not yet run inside a real Steam session. That requires the environment variable in Steam's environment, which means a re-login. Verification used Steam's shipped `fossilize_replay` binary by hand with Steam's argument shape.
- Whether Steam re-invokes the replayer after an early finish, and how its progress dialog reacts, is unverified.
- Release checks for aarch64 run only in CI on a GitHub Arm runner. Local verification covered x86_64 glibc and musl builds.
- Adding parent pipelines was tested on synthetic archives only. No captured database on the test machine uses pipeline libraries or base pipelines.
- Only NVIDIA proprietary was measured. Mesa (RADV/ANV) and Flatpak Steam are unverified. The selection approach is driver-agnostic by construction because it only changes which pipelines Fossilize is asked to replay. Gains depend on application links in each game's database. Databases without links pass through to stock behaviour unchanged.
- Games whose crowd database is small gain little. The gain scales with how much of the database is other people's content.
- The measured 87× lower bound and extrapolated 180× figure compare first-pass time to readiness, not total work done. Driver compile speed is unchanged.
- While a whitelist is active, the local capture is not passed to Fossilize, so its shader modules are validated by `--spirv-val` like any other module. Pipelines present only in the local capture wait for the stock tier (T3). With `VULKAN_FUDGER_MAX_TIER=1` or `2`, those pipelines are never pre-compiled.
